use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::{extract::State, http::StatusCode, response::IntoResponse, routing::post, Json, Router};
use serde_json::{json, Value};
use tokio::sync::RwLock;

use crate::model::*;
use crate::pairing::PairingManager;
use crate::precheck::run_precheck;
use sha2::{Digest, Sha256};

pub struct AppState {
    pub data_dir: PathBuf,
    pub port: u16,
    pub cluster: RwLock<ClusterStatus>,
    pub plan: RwLock<BackupPlan>,
    pub files: RwLock<Vec<BackupFile>>,
    pub pairing: tokio::sync::Mutex<PairingManager>,
    pub logs: RwLock<Vec<String>>,
    /// 最近一次 precheck 报告（本机执行 deploySelf/屏障时刷新，供排障回看）
    pub last_precheck: RwLock<Option<PrecheckReport>>,
    /// 正在安装的节点（防重复点击；key 固定 "self"，本机一次只装一个实例）
    pub installing: tokio::sync::Mutex<std::collections::HashSet<String>>,
    /// 自更新进度（控制台轮询 app.update.status 看）
    pub update_prog: tokio::sync::Mutex<crate::update::UpdateProgress>,
}

impl AppState {
    pub fn new(data_dir: PathBuf, port: u16) -> Arc<Self> {
        let hostname = std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .unwrap_or("db-node".into());
        // 磁盘恢复集群配置（建集群/被加入同步后落盘），全新节点走 ha-default 无密码
        let meta: ClusterMeta = std::fs::read_to_string(data_dir.join("cluster.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let (cluster_id, cluster_name, has_password) = if meta.cluster_id.is_empty() {
            ("ha-default".to_string(), String::new(), false)
        } else {
            (meta.cluster_id.clone(), meta.cluster_name.clone(), !meta.password_hash.is_empty())
        };
        let cluster = ClusterStatus {
            cluster_id,
            cluster_name,
            has_password,
            phase: Phase::Paired,
            term: 1,
            leader_id: None,
            vip_rw: "192.168.1.100".into(),
            vip_ro: "192.168.1.101".into(),
            nodes: vec![HaNode {
                id: "n1".into(),
                hostname,
                ip: local_ip(),
                os: std::env::consts::OS.into(),
                agent_version: env!("CARGO_PKG_VERSION").into(),
                // 骨架：新节点默认未装 MSSQL，控制台“部署”按钮触发 deployNode 后置 true
                mssql_version: String::new(),
                mssql_deployed: false,
                phase: Phase::Paired,
                role: Role::Primary,
                lag_sec: 0,
                online: true,
                is_leader: true,
            }],
        };
        // 尝试从磁盘恢复 plan，否则默认
        let plan = std::fs::read_to_string(data_dir.join("plan.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let pairing = PairingManager::new(&data_dir);
        Arc::new(Self {
            data_dir,
            port,
            cluster: RwLock::new(cluster),
            plan: RwLock::new(plan),
            files: RwLock::new(vec![]),
            pairing: tokio::sync::Mutex::new(pairing),
            logs: RwLock::new(vec!["ha-agent ready".into()]),
            last_precheck: RwLock::new(None),
            installing: tokio::sync::Mutex::new(std::collections::HashSet::new()),
            update_prog: tokio::sync::Mutex::new(crate::update::UpdateProgress::default()),
        })
    }

    pub(crate) async fn push_log(&self, msg: String) {
        let mut l = self.logs.write().await;
        l.push(format!("{} {}", chrono::Local::now().format("%H:%M:%S"), msg));
        let len = l.len();
        if len > 1000 {
            l.drain(0..len - 1000);
        }
    }
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new().route("/rpc", post(rpc_handler)).with_state(state)
}

async fn rpc_handler(
    State(st): State<Arc<AppState>>,
    axum::extract::ConnectInfo(addr): axum::extract::ConnectInfo<SocketAddr>,
    Json(req): Json<RpcRequest>,
) -> impl IntoResponse {
    let loopback = addr.ip().is_loopback();
    let peer_ip = addr.ip().to_string();
    match dispatch(&st, &req, loopback, &peer_ip).await {
        Ok(v) => (StatusCode::OK, Json(v)).into_response(),
        Err(e) => (StatusCode::OK, Json(json!({"error": e}))).into_response(),
    }
}

async fn dispatch(st: &Arc<AppState>, req: &RpcRequest, loopback: bool, peer_ip: &str) -> Result<Value, String> {
    match req.method.as_str() {
        "app.info" => Ok(json!({
            "version": env!("CARGO_PKG_VERSION"),
            "os": std::env::consts::OS,
            "maximized": false,
        })),
        "cluster.status" => Ok(json!(st.cluster.read().await.clone())),
        "cluster.discover" => {
            // V0.1: 返回已配对节点 + 预留 UDP 广播发现位（见 discovery.rs 注释）。
            // 同网段自动发现下一版接 mDNS；手动 IP 直连已可用。
            Ok(json!(st.cluster.read().await.nodes.clone()))
        }
        "cluster.scanLan" => {
            // 控制台入口自发现：本机 agent 扫描所在 /24 网段的 :18630，返回在线集群摘要（含本机）。
            // 仅允许本机发起；mDNS 接入后本方法保留为兜底。
            if !loopback {
                return Err("局域网扫描仅允许本机发起".into());
            }
            let self_ip = local_ip();
            let self_c = st.cluster.read().await.clone();
            let self_meta = load_meta(st);
            let mut out = vec![json!({
                "ip": peer_addr_of("127.0.0.1", st.port),
                "clusterName": self_c.cluster_name, "hasPassword": !self_meta.password_hash.is_empty(),
                "phase": self_c.phase, "nodeCount": self_c.nodes.len(), "isSelf": true,
            })];
            if let Some((prefix, _)) = self_ip.rsplit_once('.') {
                let prefix = prefix.to_string();
                let client = reqwest::Client::builder()
                    .timeout(std::time::Duration::from_millis(600))
                    .build()
                    .map_err(|e| e.to_string())?;
                let sem = Arc::new(tokio::sync::Semaphore::new(64));
                let mut tasks = Vec::new();
                for i in 1u8..=254u8 {
                    let ip = format!("{}.{}", prefix, i);
                    if ip == self_ip {
                        continue;
                    }
                    let c = client.clone();
                    let s = sem.clone();
                    tasks.push(tokio::spawn(async move {
                        let _permit = s.acquire_owned().await;
                        let v: Value = c
                            .post(format!("http://{}:18630/rpc", ip))
                            .json(&json!({ "method": "cluster.status", "params": {} }))
                            .send()
                            .await
                            .ok()?
                            .json()
                            .await
                            .ok()?;
                        if v.get("error").is_some() {
                            return None;
                        }
                        Some(json!({
                            "ip": ip,
                            "clusterName": v.get("clusterName").and_then(|x| x.as_str()).unwrap_or(""),
                            "hasPassword": v.get("hasPassword").and_then(|x| x.as_bool()).unwrap_or(false),
                            "phase": v.get("phase").and_then(|x| x.as_str()).unwrap_or(""),
                            "nodeCount": v.get("nodes").and_then(|x| x.as_array()).map(|a| a.len()).unwrap_or(0),
                        }))
                    }));
                }
                for t in tasks {
                    if let Ok(Some(b)) = t.await {
                        out.push(b);
                    }
                }
                st.push_log(format!("lan scan done: {} cluster(s)", out.len())).await;
            }
            Ok(json!(out))
        }
        "cluster.probe" => {
            // 入口手动添加：按用户输入的 host[:port] 抓一次对端 cluster.status，返回集群摘要
            if !loopback {
                return Err("探测仅允许本机发起".into());
            }
            let raw = req.params.get("ip").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            if raw.is_empty() {
                return Err("请输入集群地址".into());
            }
            let (host, port) = parse_host_port(&raw);
            let client = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(5))
                .build()
                .map_err(|e| e.to_string())?;
            let v: Value = client
                .post(format!("http://{}:{}/rpc", host, port))
                .json(&json!({ "method": "cluster.status", "params": {} }))
                .send()
                .await
                .map_err(|_| format!("无法连接 {}，请确认对方 ha-agent 已启动且端口放行", peer_addr_of(&host, port)))?
                .json()
                .await
                .map_err(|e| e.to_string())?;
            if let Some(err) = v.get("error").and_then(|e| e.as_str()) {
                return Err(err.to_string());
            }
            Ok(json!({
                "ip": peer_addr_of(&host, port),
                "clusterName": v.get("clusterName").and_then(|x| x.as_str()).unwrap_or(""),
                "hasPassword": v.get("hasPassword").and_then(|x| x.as_bool()).unwrap_or(false),
                "phase": v.get("phase").and_then(|x| x.as_str()).unwrap_or(""),
                "nodeCount": v.get("nodes").and_then(|x| x.as_array()).map(|a| a.len()).unwrap_or(0),
            }))
        }
        "cluster.pairCode" => {
            if !loopback {
                return Err("配对码仅允许本机获取".into());
            }
            let (code, expires_in) = st.pairing.lock().await.issue_code();
            st.push_log("pair-code issued (5min)".into()).await;
            Ok(json!({ "code": code, "expiresIn": expires_in }))
        }
        "cluster.join" => {
            let code = req.params.get("code").and_then(|v| v.as_str()).unwrap_or("");
            let raw = req.params.get("ip").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            if raw.is_empty() {
                return Err("请输入节点IP".into());
            }
            // ip 栏可写 host 或 host:port（后者用于单机多开联调），缺省 18630
            let (host, port) = parse_host_port(&raw);
            let self_ips = self_ip_list().await;
            let loop_host = host == "127.0.0.1" || host == "localhost" || host == "::1";
            let is_local = (loop_host && port == st.port) || (!loop_host && self_ips.iter().any(|s| s == &host));
            if is_local {
                // 单机联调：被控与操作同机，验本机 PairingManager（一次一废/5分钟/错3锁1分钟）
                st.pairing.lock().await.verify(code)?;
                let mut c = st.cluster.write().await;
                register_node(&mut c, host.clone(), None);
                st.push_log(format!("node joined: {}", host)).await;
                return Ok(json!(c.clone()));
            }
            // 多节点组网：把 code 转发到被控端校验，被控端验码成功后回告自家节点信息
            let self_node = self_node(st).await;
            let self_c = st.cluster.read().await.clone();
            let self_plan = st.plan.read().await.clone();
            let self_meta = load_meta(st);
            let url = format!("http://{}:{}/rpc", host, port);
            let client = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(10))
                .build()
                .map_err(|e| e.to_string())?;
            let resp = client
                .post(&url)
                .json(&json!({ "method": "cluster.accept", "params": { "code": code, "clusterId": self_c.cluster_id, "clusterName": self_c.cluster_name, "passwordHash": self_meta.password_hash, "plan": self_plan, "node": self_node } }))
                .send()
                .await
                .map_err(|_| format!("无法连接被控端 {}，请确认对方 ha-agent 已启动且同网段放行 {}", url, port))?;
            let v: Value = resp.json().await.map_err(|e| e.to_string())?;
            if let Some(err) = v.get("error").and_then(|e| e.as_str()) {
                return Err(err.to_string());
            }
            let remote_node: HaNode = serde_json::from_value(
                v.get("node").cloned().unwrap_or(Value::Null),
            )
            .unwrap_or(HaNode {
                id: String::new(),
                hostname: host.clone(),
                ip: peer_addr_of(&host, port),
                os: "unknown".into(),
                agent_version: env!("CARGO_PKG_VERSION").into(),
                mssql_version: String::new(),
                mssql_deployed: false,
                phase: Phase::Paired,
                role: Role::Secondary,
                lag_sec: 0,
                online: true,
                is_leader: false,
            });
            let mut c = st.cluster.write().await;
            register_node(&mut c, peer_addr_of(&host, port), Some(remote_node));
            // 加入成功后同步集群配置（集群名/密码/备份计划，高 version 为准）
            if let Some(remote_cid) = v.get("clusterId").and_then(|x| x.as_str()) {
                if !remote_cid.is_empty() && remote_cid != "ha-default" {
                    c.cluster_id = remote_cid.to_string();
                    c.cluster_name = v.get("clusterName").and_then(|x| x.as_str()).unwrap_or("").to_string();
                    let ph = v.get("passwordHash").and_then(|x| x.as_str()).unwrap_or("").to_string();
                    c.has_password = !ph.is_empty();
                    persist_meta(st, &c, &ph).await;
                }
            }
            if let Some(rplan) = v.get("plan") {
                if let Ok(rp) = serde_json::from_value::<BackupPlan>(rplan.clone()) {
                    let mut cur = st.plan.write().await;
                    if rp.version > cur.version {
                        *cur = rp.clone();
                        let _ = std::fs::write(st.data_dir.join("plan.json"), serde_json::to_string_pretty(&rp).unwrap());
                    }
                }
            }
            st.push_log(format!("node joined: {} (remote verified)", peer_addr_of(&host, port))).await;
            Ok(json!(c.clone()))
        }
        "cluster.accept" => {
            // 被控端入口：可被局域网调用，验本地 PairingManager（限流：错3锁1分钟）
            let code = req.params.get("code").and_then(|v| v.as_str()).unwrap_or("");
            st.pairing.lock().await.verify(code)?;
            // 操作端地址以 TCP 对端为准（局域网真实 IP）；仅回环测试时用其上报的 node.ip（含端口）
            let claimed = req
                .params
                .get("node")
                .and_then(|n| n.get("ip"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let from_ip = if peer_ip.starts_with("127.") || peer_ip == "::1" {
                if claimed.is_empty() { peer_ip.to_string() } else { claimed.to_string() }
            } else {
                peer_ip.to_string()
            };
            let mut c = st.cluster.write().await;
            register_node(&mut c, from_ip.clone(), req.params.get("node").and_then(|n| serde_json::from_value(n.clone()).ok()));
            // 被加入方同步操作端带来的集群配置：仅本机还是出厂默认时采纳（防双集群误合并）
            let op_cid = req.params.get("clusterId").and_then(|x| x.as_str()).unwrap_or("");
            if (c.cluster_id == "ha-default" || c.cluster_id.is_empty()) && !op_cid.is_empty() && op_cid != "ha-default" {
                c.cluster_id = op_cid.to_string();
                c.cluster_name = req.params.get("clusterName").and_then(|x| x.as_str()).unwrap_or("").to_string();
                let ph = req.params.get("passwordHash").and_then(|x| x.as_str()).unwrap_or("").to_string();
                c.has_password = !ph.is_empty();
                persist_meta(st, &c, &ph).await;
            }
            if let Some(op_plan) = req.params.get("plan") {
                if let Ok(rp) = serde_json::from_value::<BackupPlan>(op_plan.clone()) {
                    let mut cur = st.plan.write().await;
                    if rp.version > cur.version {
                        *cur = rp.clone();
                        let _ = std::fs::write(st.data_dir.join("plan.json"), serde_json::to_string_pretty(&rp).unwrap());
                    }
                }
            }
            let me = c.nodes.first().cloned().unwrap_or(HaNode {
                id: "n1".into(),
                hostname: "db-1".into(),
                ip: local_ip(),
                os: std::env::consts::OS.into(),
                agent_version: env!("CARGO_PKG_VERSION").into(),
                mssql_version: String::new(),
                mssql_deployed: false,
                phase: Phase::Paired,
                role: Role::Secondary,
                lag_sec: 0,
                online: true,
                is_leader: false,
            });
            let cid = c.cluster_id.clone();
            let cname = c.cluster_name.clone();
            let meta = load_meta(st);
            let plan = st.plan.read().await.clone();
            st.push_log(format!("node accepted: {}", from_ip)).await;
            // 回告自家节点 + 集群配置 + 备份计划，操作端 join 后同步
            Ok(json!({ "node": me, "clusterId": cid, "clusterName": cname, "passwordHash": meta.password_hash, "plan": plan }))
        }
        "cluster.create" => {
            // 操作端建集群：仅本机可调，集群名+密码落盘，后续 join 的节点自动同步
            if !loopback {
                return Err("创建集群仅允许本机操作".into());
            }
            let name = req.params.get("name").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            let password = req.params.get("password").and_then(|v| v.as_str()).unwrap_or("");
            if name.is_empty() {
                return Err("请输入集群名称".into());
            }
            if password.len() < 4 {
                return Err("密码至少4位".into());
            }
            let mut c = st.cluster.write().await;
            c.cluster_id = name.clone();
            c.cluster_name = name.clone();
            c.has_password = true;
            persist_meta(st, &c, &sha256_hex(password)).await;
            st.push_log(format!("cluster created: {}", name)).await;
            Ok(json!(c.clone()))
        }
        "cluster.auth" => {
            // 控制台入口密码门禁：选定集群后验证，未设密码直接过。
            // 仅允许本机发起；带 ip 时转发给目标集群 agent 校验（入口选集群流程用）。
            if !loopback {
                return Err("鉴权仅允许本机".into());
            }
            let password = req.params.get("password").and_then(|v| v.as_str()).unwrap_or("");
            let fwd = req.params.get("ip").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            if !fwd.is_empty() {
                let (h, p) = parse_host_port(&fwd);
                let self_hit = (h == "127.0.0.1" || h == "localhost" || h == "::1") && p == st.port;
                if !self_hit {
                    let url = format!("http://{}:{}/rpc", h, p);
                    let client = reqwest::Client::builder()
                        .timeout(std::time::Duration::from_secs(10))
                        .build()
                        .map_err(|e| e.to_string())?;
                    let v: Value = client
                        .post(&url)
                        .json(&json!({ "method": "cluster.auth", "params": { "password": password } }))
                        .send()
                        .await
                        .map_err(|_| format!("无法连接集群 {}，请确认对方在线", peer_addr_of(&h, p)))?
                        .json()
                        .await
                        .map_err(|e| e.to_string())?;
                    if let Some(err) = v.get("error").and_then(|e| e.as_str()) {
                        return Err(err.to_string());
                    }
                    return Ok(json!({ "ok": true }));
                }
            }
            let meta = load_meta(st);
            if meta.password_hash.is_empty() {
                return Ok(json!({ "ok": true }));
            }
            if sha256_hex(password) == meta.password_hash {
                Ok(json!({ "ok": true }))
            } else {
                Err("集群密码错误".into())
            }
        }
        "cluster.deploy" => {
            let mut c = st.cluster.write().await;
            if c.nodes.len() < 3 {
                return Err(format!("联合部署需要3节点，当前 {} 台，请先配对", c.nodes.len()));
            }
            if c.phase == Phase::Deploying {
                return Err("部署进行中，请勿重复触发".into());
            }
            c.phase = Phase::Deploying;
            c.term += 1;
            drop(c);
            st.push_log("deploy barrier triggered (epoch+1)".into()).await;
            let st2 = st.clone();
            tokio::spawn(async move {
                // 首步 precheck 为真实检测：硬失败则回滚 paired 并中止屏障；其余步骤仍为骨架
                let rep = do_precheck(&st2).await;
                if !rep.ok {
                    let mut c = st2.cluster.write().await;
                    c.phase = Phase::Paired;
                    st2.push_log("deploy barrier aborted: precheck 未通过".into()).await;
                    return;
                }
                for step in ["mssql", "repl", "vip", "backup", "elect"] {
                    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                    st2.push_log(format!("deploy step {} ok", step)).await;
                }
                let mut c = st2.cluster.write().await;
                c.phase = Phase::Operational;
                st2.push_log("deploy done → operational".into()).await;
            });
            Ok(json!({ "ok": true }))
        }
        "cluster.precheck" => {
            // 本机直查；带 id 且命中远端节点时转发到该节点 agent 查完回传（控制台看任意节点用）
            let id = req.params.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if !id.is_empty() {
                let node = st.cluster.read().await.nodes.iter().find(|n| n.id == id).cloned();
                let node = node.ok_or("节点不存在，请刷新后重试")?;
                if !is_self_node(st, &node).await {
                    let (h, p) = parse_host_port(&node.ip);
                    let url = format!("http://{}:{}/rpc", h, p);
                    let client = reqwest::Client::builder()
                        .timeout(std::time::Duration::from_secs(30))
                        .build()
                        .map_err(|e| e.to_string())?;
                    let v: Value = client
                        .post(&url)
                        .json(&json!({ "method": "cluster.precheck", "params": {} }))
                        .send()
                        .await
                        .map_err(|_| format!("无法连接节点 {}，请确认对方 agent 在线", node.ip))?
                        .json()
                        .await
                        .map_err(|e| e.to_string())?;
                    if let Some(err) = v.get("error").and_then(|e| e.as_str()) {
                        return Err(err.to_string());
                    }
                    return Ok(v);
                }
            }
            Ok(json!(do_precheck(st).await))
        }
        "cluster.deployNode" => {
            // 控制台节点列表“部署”按钮：本机执行 deploySelf，远端转发给目标 agent 执行
            let id = req.params.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let target = st.cluster.read().await.nodes.iter().find(|n| n.id == id).cloned();
            let node = target.ok_or("节点不存在，请刷新后重试")?;
            if is_self_node(st, &node).await {
                deploy_self_flow(st, &req.params).await?;
            } else {
                let (h, p) = parse_host_port(&node.ip);
                let url = format!("http://{}:{}/rpc", h, p);
                let client = reqwest::Client::builder()
                    .timeout(std::time::Duration::from_secs(30))
                    .build()
                    .map_err(|e| e.to_string())?;
                // 安装参数透传远端（saPassword/mediaDir/installMode/dryRun），远端免重启生效
                let mut fwd = serde_json::Map::new();
                for k in ["saPassword", "mediaDir", "installMode", "dryRun"] {
                    if let Some(v) = req.params.get(k) {
                        fwd.insert(k.to_string(), v.clone());
                    }
                }
                let resp = client
                    .post(&url)
                    .json(&json!({ "method": "cluster.deploySelf", "params": Value::Object(fwd) }))
                    .send()
                    .await
                    .map_err(|_| format!("无法连接节点 {}，请确认对方 agent 在线", node.ip))?;
                let v: Value = resp.json().await.map_err(|e| e.to_string())?;
                if let Some(err) = v.get("error").and_then(|e| e.as_str()) {
                    return Err(err.to_string());
                }
                // 转发成功：从远端拉回该节点真实标记（真装要几十分钟，不再本地预标记）
                let rc: Value = client
                    .post(&url)
                    .json(&json!({ "method": "cluster.status", "params": {} }))
                    .send()
                    .await
                    .map_err(|_| format!("已转发节点 {}，但回读状态失败，稍后刷新查看", node.ip))?
                    .json()
                    .await
                    .map_err(|e| e.to_string())?;
                if let Some(rn) = rc.get("nodes").and_then(|ns| ns.as_array())
                    .and_then(|ns| ns.iter().find(|n| n.get("id").and_then(|v| v.as_str()) == Some("n1"))) {
                    let mut c = st.cluster.write().await;
                    if let Some(n) = c.nodes.iter_mut().find(|n| n.id == id) {
                        n.mssql_deployed = rn.get("mssqlDeployed").and_then(|v| v.as_bool()).unwrap_or(false);
                        if let Some(v) = rn.get("mssqlVersion").and_then(|v| v.as_str()) {
                            if !v.is_empty() {
                                n.mssql_version = v.to_string();
                            }
                        }
                    }
                }
            }
            st.push_log(format!("deploy node {}", id)).await;
            Ok(json!(st.cluster.read().await.clone()))
        }
        "cluster.deploySelf" => {
            // 局域网可调：操作端转发而来，先过 precheck 门禁再执行 MSSQL 安装
            let (rep, dry) = deploy_self_flow(st, &req.params).await?;
            Ok(json!({ "ok": true, "dryRun": dry, "precheck": rep }))
        }
        "cluster.failover" => {
            let to = req.params.get("toId").and_then(|v| v.as_str()).unwrap_or("");
            let mut c = st.cluster.write().await;
            if c.phase != Phase::Operational {
                return Err("非运维阶段不允许切换".into());
            }
            for n in c.nodes.iter_mut() {
                let primary = n.id == to;
                n.role = if primary { Role::Primary } else { Role::Secondary };
                n.is_leader = primary;
            }
            c.leader_id = Some(to.to_string());
            c.term += 1;
            st.push_log(format!("failover → {}", to)).await;
            Ok(json!(c.clone()))
        }
        "backup.plan" => Ok(json!(st.plan.read().await.clone())),
        "backup.savePlan" => {
            let mut p: BackupPlan = serde_json::from_value(req.params.clone()).map_err(|e| e.to_string())?;
            let mut cur = st.plan.write().await;
            p.version = cur.version + 1; // version+1 广播，全网以 version 为准
            *cur = p.clone();
            let _ = std::fs::write(st.data_dir.join("plan.json"), serde_json::to_string_pretty(&p).unwrap());
            st.push_log(format!("backup plan → v{}", p.version)).await;
            Ok(json!(p))
        }
        "backup.files" => Ok(json!(st.files.read().await.clone())),
        "backup.download" => {
            // 控制台备份文件表格下载：读 data/backups/<name>，没有则给骨架占位内容
            let name = req.params.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
                return Err("文件名非法".into());
            }
            let bytes = std::fs::read(st.data_dir.join("backups").join(&name)).unwrap_or_else(|_| {
                format!("MSSQLHA skeleton backup file: {}\ncluster={} term=skeleton\n", name, st.cluster.try_read().map(|c| c.cluster_id.clone()).unwrap_or_default()).into_bytes()
            });
            let mut h = Sha256::new();
            h.update(&bytes);
            let sha = hex_encode(h.finalize());
            Ok(json!({ "name": name, "size": bytes.len(), "sha256": sha, "base64": b64_encode(&bytes) }))
        }
        "logs.read" => {
            let tail = req.params.get("tail").and_then(|v| v.as_u64()).unwrap_or(300) as usize;
            let l = st.logs.read().await;
            let start = l.len().saturating_sub(tail);
            let lines: Vec<Value> = l[start..]
                .iter()
                .map(|m| json!({"time": "", "level": "I", "message": m}))
                .collect();
            Ok(json!({ "lines": lines }))
        }
         // ---- 自更新（局域网信任，与 deployNode/failover 同级；包校验靠 SHA256）----
        "app.update.check" => crate::update::check_update().await,
        "app.update.status" => {
            let p = st.update_prog.lock().await.clone();
            drop(p);
            // updater 写完 result.json 后本进程已是新版本（内存进度复位），此时回读上次结果
            let p = st.update_prog.lock().await;
            if p.phase == "idle" {
                if let Ok(s) = std::fs::read_to_string(st.data_dir.join("updates").join("result.json")) {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&s) {
                        let ok = v.get("ok").and_then(|x| x.as_bool()).unwrap_or(false);
                        return Ok(json!({
                            "current": env!("CARGO_PKG_VERSION"),
                            "phase": if ok { "done" } else { "error" },
                            "received": 0, "total": 0, "file": "",
                            "error": if ok { "" } else { v.get("message").and_then(|x| x.as_str()).unwrap_or("") },
                            "version": v.get("version").and_then(|x| x.as_str()).unwrap_or(""),
                        }));
                    }
                }
            }
            Ok(json!({ "current": env!("CARGO_PKG_VERSION"), "phase": p.phase, "received": p.received, "total": p.total, "file": p.file, "error": p.error }))
        }
        "app.update.download" => {
            let url = req.params.get("url").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let name = req.params.get("name").and_then(|v| v.as_str()).unwrap_or("ha-agent.exe").to_string();
            let sha = req.params.get("sha256").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let size = req.params.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
            if !(url.starts_with("https://") || url.starts_with("http://")) || name.contains('/') || name.contains('\\') || name.contains("..") {
                return Err("更新地址或文件名非法".into());
            }
            crate::update::download_pkg(st, &url, &name, &sha, size).await
        }
        "app.update.push" => {            let id = req.params.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let index = req.params.get("index").and_then(|v| v.as_u64()).unwrap_or(0);
            let total = req.params.get("total").and_then(|v| v.as_u64()).unwrap_or(0);
            let b64 = req.params.get("base64").and_then(|v| v.as_str()).unwrap_or("").to_string();
            crate::update::push_chunk(st, &id, index, total, &b64).await
        }
        "app.update.apply" => {
            let file = req.params.get("file").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let sha = req.params.get("sha256").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let version = req.params.get("version").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let updater_file = req.params.get("updaterFile").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let updater_sha = req.params.get("updaterSha").and_then(|v| v.as_str()).unwrap_or("").to_string();
            crate::update::apply_pkg(st, &file, &sha, &version, &updater_file, &updater_sha).await
        }
        "app.update.read" => {
            // 控制台内网分发中转：从已下载节点按偏移取分片（base64，上限1MB/次）
            let file = req.params.get("file").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let offset = req.params.get("offset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            let len = req.params.get("len").and_then(|v| v.as_u64()).unwrap_or(1 << 20).min(1 << 20) as usize;
            let p = std::path::PathBuf::from(&file);
            if !p.is_file() {
                return Err("更新包不存在".into());
            }
            let bytes = std::fs::read(&p).map_err(|e| format!("读取更新包失败：{}", e))?;
            if offset >= bytes.len() {
                return Ok(json!({ "base64": "", "eof": true, "size": bytes.len() }));
            }
            let end = (offset + len).min(bytes.len());
            Ok(json!({ "base64": b64_encode(&bytes[offset..end]), "eof": end >= bytes.len(), "size": bytes.len() }))
        }
        _ => Err(format!("未知方法：{}", req.method)),
    }
}

fn local_ip() -> String {
    // HA_SELF_IP 优先（多网卡指定 / 单机多开联调），否则取本机出站网卡 IP
    if let Ok(v) = std::env::var("HA_SELF_IP") {
        let v = v.trim().to_string();
        if !v.is_empty() {
            return v;
        }
    }
    // 取本机出站网卡 IP（UDP connect 不发包，离线可用），失败回退占位
    if let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0") {
        if sock.connect("8.8.8.8:80").is_ok() {
            if let Ok(addr) = sock.local_addr() {
                let ip = addr.ip().to_string();
                if !ip.starts_with("127.") && ip != "::1" {
                    return ip;
                }
            }
        }
    }
    "192.168.1.11".into()
}

/// 解析用户输入的 host / host:port，缺省 18630（precheck 对端连通性复用）
pub(crate) fn parse_host_port(raw: &str) -> (String, u16) {
    let s = raw.trim();
    // IPv6 [::1]:port 极简处理
    if let Some(rest) = s.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            let host = rest[..end].to_string();
            let port = rest[end + 1..].trim_start_matches(':').parse().unwrap_or(18630);
            return (host, port);
        }
    }
    // host:port（仅当冒号后为纯数字端口时才拆分，避免误伤）
    if let Some(idx) = s.rfind(':') {
        let (h, p) = s.split_at(idx);
        if let Ok(port) = p[1..].parse::<u16>() {
            if !h.is_empty() && !h.contains(':') {
                return (h.to_string(), port);
            }
        }
    }
    (s.to_string(), 18630)
}

fn peer_addr_of(host: &str, port: u16) -> String {
    if port == 18630 {
        host.to_string()
    } else {
        format!("{}:{}", host, port)
    }
}

async fn self_ip_list() -> Vec<String> {
    vec![local_ip(), "192.168.1.11".into()]
}

async fn self_node(st: &Arc<AppState>) -> HaNode {
    st.cluster.read().await.nodes.first().cloned().unwrap_or(HaNode {
        id: "n1".into(),
        hostname: "db-1".into(),
        ip: local_ip(),
        os: std::env::consts::OS.into(),
        agent_version: env!("CARGO_PKG_VERSION").into(),
        mssql_version: String::new(),
        mssql_deployed: false,
        phase: Phase::Paired,
        role: Role::Primary,
        lag_sec: 0,
        online: true,
        is_leader: true,
    })
}

/// 按 ip 去重登记节点；远端回告带完整信息时复用其主机信息，id 按本机序号重排
fn register_node(c: &mut ClusterStatus, ip: String, info: Option<HaNode>) {
    if c.nodes.iter().any(|n| n.ip == ip) {
        return;
    }
    let idx = c.nodes.len() + 1;
    if let Some(mut n) = info {
        n.id = format!("n{}", idx);
        n.ip = ip;
        n.online = true;
        c.nodes.push(n);
        return;
    }
    let idx = c.nodes.len() + 1;
    c.nodes.push(HaNode {
        id: format!("n{}", idx),
        hostname: format!("db-{}", idx),
        ip,
        os: "unknown".into(),
        agent_version: env!("CARGO_PKG_VERSION").into(),
        mssql_version: String::new(),
        mssql_deployed: false,
        phase: Phase::Paired,
        role: Role::Secondary,
        lag_sec: 0,
        online: true,
        is_leader: false,
    });
}

#[allow(dead_code)]
fn _peer_presence() -> HashMap<String, bool> {
    HashMap::new()
}

/// 首节点即本机（join/accept 保证顺序），id 对上就是本机
async fn is_self_node(st: &Arc<AppState>, node: &HaNode) -> bool {
    st.cluster.read().await.nodes.first().map(|n| n.id == node.id).unwrap_or(false)
}

/// 本机跑一遍真实 precheck：记日志 + 缓存报告 + 返回
async fn do_precheck(st: &Arc<AppState>) -> PrecheckReport {
    let (self_ip, peers) = {
        let c = st.cluster.read().await;
        let self_ip = c.nodes.first().map(|n| n.ip.clone()).unwrap_or_else(local_ip);
        let peers = c.nodes.iter().skip(1).map(|n| (n.id.clone(), n.ip.clone())).collect();
        (self_ip, peers)
    };
    let rep = run_precheck(&st.data_dir, &self_ip, peers).await;
    for it in rep.items.iter().filter(|i| !i.ok) {
        st.push_log(format!("precheck [{}] {}", it.id, it.detail)).await;
    }
    st.push_log(format!("precheck {}（{}项，{}）",
        if rep.ok { "通过" } else { "未通过，已阻断" }, rep.items.len(), rep.checked_at)).await;
    *st.last_precheck.write().await = Some(rep.clone());
    rep
}

/// 单节点部署流：防重入 → precheck 门禁 → 起后台真实安装；硬失败直接 Err 中止。
/// 安装参数可随 RPC 直传（saPassword/mediaDir/installMode/dryRun），免去远端设环境变量再重启。
async fn deploy_self_flow(st: &Arc<AppState>, params: &Value) -> Result<(PrecheckReport, bool), String> {
    if !st.installing.lock().await.insert("self".to_string()) {
        return Err("该节点正在安装中，请看运行日志等它装完，不要重复点击".into());
    }
    let rep = do_precheck(st).await;
    if !rep.ok {
        st.installing.lock().await.remove("self");
        return Err("precheck 存在硬失败，已中止安装（详见运行日志）".into());
    }
    let mut cfg = match crate::mssql::InstallConfig::from_env(&st.data_dir) {
        Ok(c) => c,
        Err(e) => {
            st.installing.lock().await.remove("self");
            return Err(e);
        }
    };
    if let Err(e) = cfg.apply_params(params) {
        st.installing.lock().await.remove("self");
        return Err(e);
    }
    let dry = cfg.dry_run;
    let st2 = st.clone();
    tokio::spawn(async move {
        crate::mssql::run_install(st2, cfg).await;
    });
    Ok((rep, dry))
}

fn sha256_hex(s: &str) -> String {
    crate::util::sha256_hex(s)
}

fn hex_encode(bytes: impl AsRef<[u8]>) -> String {
    crate::util::hex_encode(bytes)
}

/// 集群配置落盘 / 读取（data/cluster.json）
fn load_meta(st: &Arc<AppState>) -> ClusterMeta {
    std::fs::read_to_string(st.data_dir.join("cluster.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

async fn persist_meta(st: &Arc<AppState>, c: &ClusterStatus, password_hash: &str) {
    let meta = ClusterMeta {
        cluster_id: c.cluster_id.clone(),
        cluster_name: c.cluster_name.clone(),
        password_hash: password_hash.to_string(),
    };
    let _ = std::fs::create_dir_all(&st.data_dir);
    let _ = std::fs::write(st.data_dir.join("cluster.json"), serde_json::to_string_pretty(&meta).unwrap());
}

/// 最小 base64 编码（备份下载用，避免新增依赖）
fn b64_encode(data: &[u8]) -> String {
    crate::util::b64_encode(data)
}
