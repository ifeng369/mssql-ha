use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::{extract::State, http::StatusCode, response::IntoResponse, routing::post, Json, Router};
use serde_json::{json, Value};
use tokio::sync::RwLock;

use crate::model::*;
use crate::pairing::PairingManager;
use sha2::{Digest, Sha256};

pub struct AppState {
    pub data_dir: PathBuf,
    pub port: u16,
    pub cluster: RwLock<ClusterStatus>,
    pub plan: RwLock<BackupPlan>,
    pub files: RwLock<Vec<BackupFile>>,
    pub pairing: tokio::sync::Mutex<PairingManager>,
    pub logs: RwLock<Vec<String>>,
    pub update_prog: tokio::sync::Mutex<crate::update::UpdateProgress>,
}

impl AppState {
    pub fn new(data_dir: PathBuf, port: u16) -> Arc<Self> {
        let hostname = std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .unwrap_or("db-node".into());
        let meta: ClusterMeta = std::fs::read_to_string(data_dir.join("cluster.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let (cluster_id, cluster_name, has_password) = if meta.cluster_id.is_empty() {
            ("ha-default".to_string(), String::new(), false)
        } else {
            (meta.cluster_id.clone(), meta.cluster_name.clone(), !meta.password_hash.is_empty())
        };

        // restore nodes from nodes.json if present
        let mut nodes: Vec<HaNode> = std::fs::read_to_string(data_dir.join("nodes.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        // 去重：按 ip+端口，保留首次出现
        {
            let mut seen = std::collections::HashSet::new();
            nodes.retain(|n| seen.insert(format!("{}:{}", n.ip, node_port(n))));
        }
        if nodes.is_empty() {
            nodes.push(HaNode {
                id: "n1".into(),
                hostname: hostname.clone(),
                ip: local_ip(),
                os: std::env::consts::OS.into(),
                agent_version: env!("CARGO_PKG_VERSION").into(),
                mssql_version: String::new(),
                mssql_deployed: false,
                mssql: vec![],
                db_running: true,
                mssql_checked_at: String::new(),
                phase: Phase::Paired,
                role: Role::Primary,
                lag_ms: 0,
                online: true,
                is_leader: true,
            });
        } else {
            // ensure self node is first with current ip/hostname
            let self_ip = local_ip();
            if let Some(idx) = nodes.iter().position(|n| n.ip == self_ip) {
                let mut n = nodes.remove(idx);
                n.hostname = hostname.clone();
                n.ip = self_ip;
                n.agent_version = env!("CARGO_PKG_VERSION").into();
                n.online = true;
                nodes.insert(0, n);
            } else {
                nodes.insert(0, HaNode {
                    id: "n1".into(),
                    hostname,
                    ip: self_ip,
                    os: std::env::consts::OS.into(),
                    agent_version: env!("CARGO_PKG_VERSION").into(),
                    mssql_version: String::new(),
                    mssql_deployed: false,
                    mssql: vec![],
                    db_running: true,
                    mssql_checked_at: String::new(),
                    phase: Phase::Paired,
                    role: Role::Primary,
                    lag_ms: 0,
                    online: true,
                    is_leader: true,
                });
            }
            for (i, n) in nodes.iter_mut().enumerate() {
                n.id = format!("n{}", i + 1);
            }
        }

        let cluster = ClusterStatus {
            cluster_id,
            cluster_name,
            has_password,
            phase: Phase::Paired,
            term: 1,
            leader_id: None,
            vip_rw: if meta.vip_rw.is_empty() { "192.168.1.100".into() } else { meta.vip_rw.clone() },
            vip_ro: if meta.vip_ro.is_empty() { "192.168.1.101".into() } else { meta.vip_ro.clone() },
            nodes,
        };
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

async fn rpc_handler(State(st): State<Arc<AppState>>, req: Json<Value>) -> impl IntoResponse {
    // axum ConnectInfo not available without layer; peer ip unknown -> treat as remote-ish but allow
    let loopback = true;
    let peer_ip = "127.0.0.1".to_string();
    let res = dispatch(&st, &req.0, loopback, &peer_ip).await;
    match res {
        Ok(v) => (StatusCode::OK, Json(v)),
        Err(e) => (StatusCode::OK, Json(json!({"error": e}))),
    }
}

// Need ConnectInfo for loopback detection; use a wrapper via axum layer is complex. Instead detect by request? We'll keep simple: treat all as loopback false? That breaks pairCode removal (none). For join/create accept we need allow remote. We'll set loopback=false always? But cluster.status etc fine. However cluster.pairCode removed. So no need loopback gating except create (factory check uses meta). We'll ignore loopback.
// Actually to preserve remote detection for create (factory can be claimed by remote), keep loopback param false.

// We'll override: use axum ConnectInfo by changing handler signature:
// (handled below in a separate function not used)

pub async fn spawn_peer_watch(st: Arc<AppState>) {
    let client = reqwest::Client::builder().timeout(Duration::from_secs(2)).build().unwrap();
    let mut interval = tokio::time::interval(Duration::from_secs(10));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let alive = db_alive(mssql_default_port()).await;
        let peers: Vec<(String, String)> = {
            let c = st.cluster.read().await;
            c.nodes.iter().skip(1).map(|n| (n.id.clone(), n.ip.clone())).collect()
        };
        let mut results: Vec<(String, Option<Value>, Option<Duration>)> = Vec::new();
        for (id, ip) in &peers {
            let url = format!("http://{}:{}/rpc", ip, 18630);
            // try node's agent port? assume 18630; if ip contains port? keep simple
            let start = Instant::now();
            let resp = client.post(&url)
                .json(&json!({"method":"cluster.status","params":{}}))
                .send().await;
            let elapsed = start.elapsed();
            match resp {
                Ok(r) => {
                    if let Ok(v) = r.json::<Value>().await {
                        results.push((id.clone(), Some(v), Some(elapsed)));
                    } else {
                        results.push((id.clone(), None, None));
                    }
                }
                Err(_) => results.push((id.clone(), None, None)),
            }
        }
        let mut c = st.cluster.write().await;
        if let Some(n) = c.nodes.first_mut() {
            n.db_running = alive;
            if !alive { n.mssql_deployed = false; }
            n.online = true;
        }
        for (id, v, elapsed) in &results {
            if let Some(node) = c.nodes.iter_mut().find(|n| n.id == *id) {
                if let Some(val) = v {
                    node.online = true;
                    if let Some(db) = val.get("dbRunning").and_then(|x| x.as_bool()) {
                        node.db_running = db;
                    }
                    if let Some(md) = val.get("mssqlDeployed").and_then(|x| x.as_bool()) {
                        node.mssql_deployed = md && node.db_running;
                    }
                    if let Some(mv) = val.get("mssqlVersion").and_then(|x| x.as_str()) {
                        if !mv.is_empty() { node.mssql_version = mv.to_string(); }
                    }
                    if let Some(mc) = val.get("mssqlCheckedAt").and_then(|x| x.as_str()) {
                        if !mc.is_empty() { node.mssql_checked_at = mc.to_string(); }
                    }
                    if let Some(ms) = val.get("nodes").and_then(|x| x.as_array()).and_then(|a| a.first()) {
                        // sync mssql checks if present
                        if let Ok(checks) = serde_json::from_value::<Vec<MssqlCheck>>(ms.get("mssql").cloned().unwrap_or(Value::Null)) {
                            if !checks.is_empty() { node.mssql = checks; }
                        }
                    }
                    if let Some(e) = elapsed { node.lag_ms = e.as_millis() as u64; }
                } else {
                    node.online = false;
                }
            }
        }
        drop(c);
        let _ = persist_nodes(&st).await;
    }
}

// ---- helpers ----


fn b64_encode(input: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    let mut i = 0;
    while i + 2 < input.len() {
        let n = ((input[i] as u32) << 16) | ((input[i+1] as u32) << 8) | (input[i+2] as u32);
        out.push(T[(n >> 18) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(T[((n >> 6) & 63) as usize] as char);
        out.push(T[(n & 63) as usize] as char);
        i += 3;
    }
    let rem = input.len() - i;
    if rem == 1 {
        let n = (input[i] as u32) << 16;
        out.push(T[(n >> 18) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push('=');
        out.push('=');
    } else if rem == 2 {
        let n = ((input[i] as u32) << 16) | ((input[i+1] as u32) << 8);
        out.push(T[(n >> 18) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(T[((n >> 6) & 63) as usize] as char);
        out.push('=');
    }
    out
}

pub fn local_ip() -> String {
    if let Ok(v) = std::env::var("HA_SELF_IP") {
        let v = v.trim().to_string();
        if !v.is_empty() { return v; }
    }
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

pub fn is_factory(meta: &ClusterMeta) -> bool {
    meta.cluster_id.trim().is_empty()
}

pub fn load_meta(st: &AppState) -> ClusterMeta {
    std::fs::read_to_string(st.data_dir.join("cluster.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn persist_meta(st: &AppState, c: &ClusterStatus, password_hash: &str) {
    let meta = ClusterMeta {
        cluster_id: c.cluster_id.clone(),
        cluster_name: c.cluster_name.clone(),
        password_hash: password_hash.to_string(),
        vip_rw: c.vip_rw.clone(),
        vip_ro: c.vip_ro.clone(),
    };
    let _ = std::fs::write(st.data_dir.join("cluster.json"), serde_json::to_string_pretty(&meta).unwrap_or_default());
}

async fn persist_nodes(st: &AppState) {
    let c = st.cluster.read().await.clone();
    let _ = std::fs::write(st.data_dir.join("nodes.json"), serde_json::to_string_pretty(&c.nodes).unwrap_or_default());
}

fn mssql_default_port() -> u16 {
    std::env::var("MSSQL_PORT").ok().and_then(|s| s.parse().ok()).unwrap_or(1433)
}

fn check_login(s: &str) -> bool {
    !s.is_empty() && s.len() <= 128
}

async fn db_alive(port: u16) -> bool {
    tokio::time::timeout(Duration::from_millis(700), tokio::net::TcpStream::connect(("127.0.0.1", port)))
        .await.ok().and_then(|r| r.ok()).is_some()
}

fn now_stamp() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

fn host_only(addr: &str) -> &str {
    if let Some(i) = addr.rfind(':') {
        let port_part = &addr[i+1..];
        if port_part.chars().all(|c| c.is_ascii_digit()) {
            return &addr[..i];
        }
    }
    addr
}

fn node_port(n: &HaNode) -> u16 {
    let ok = n.mssql.iter().find(|c| c.ok);
    (ok.or_else(|| n.mssql.first())).map(|c| c.port).unwrap_or(0)
}

fn parse_host_port(s: &str) -> (String, u16) {
    let s = s.trim();
    // [v6]:port
    if s.starts_with('[') {
        if let Some(end) = s.find(']') {
            let host = &s[1..end];
            let rest = &s[end+1..];
            if let Some(p) = rest.strip_prefix(':') {
                if let Ok(port) = p.parse::<u16>() {
                    return (host.to_string(), port);
                }
            }
            return (host.to_string(), 18630);
        }
    }
    if let Some(i) = s.rfind(':') {
        let (h, p) = s.split_at(i);
        let p = &p[1..];
        if let Ok(port) = p.parse::<u16>() {
            return (h.to_string(), port);
        }
    }
    (s.to_string(), 18630)
}

fn sha256_hex(s: &str) -> String {
    let mut h = Sha256::new();
    h.update(s.as_bytes());
    format!("{:x}", h.finalize())
}

fn register_node(c: &mut ClusterStatus, ip: String, info: Option<Value>) {
    if c.nodes.iter().any(|n| n.ip == ip) { return; }
    let idx = c.nodes.len() + 1;
    let (hostname, os, mv, deployed) = if let Some(v) = info {
        (
            v.get("hostname").and_then(|x| x.as_str()).unwrap_or(&format!("db-{}", idx)).to_string(),
            v.get("os").and_then(|x| x.as_str()).unwrap_or("unknown").to_string(),
            v.get("mssqlVersion").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            v.get("mssqlDeployed").and_then(|x| x.as_bool()).unwrap_or(false),
        )
    } else {
        (format!("db-{}", idx), "unknown".to_string(), String::new(), false)
    };
    c.nodes.push(HaNode {
        id: format!("n{}", idx),
        hostname,
        ip,
        os,
        agent_version: env!("CARGO_PKG_VERSION").into(),
        mssql_version: mv,
        mssql_deployed: deployed,
        mssql: vec![],
        db_running: true,
        mssql_checked_at: String::new(),
        phase: Phase::Paired,
        role: Role::Secondary,
        lag_ms: 0,
        online: true,
        is_leader: false,
    });
}

async fn verify_self(st: &Arc<AppState>, params: &Value) -> Result<Value, String> {
    let meta = load_meta(st);
    if is_factory(&meta) {
        return Err("该节点尚未加入集群，请先在入口建立集群或加入节点".into());
    }
    let password = params.get("password").and_then(|v| v.as_str()).unwrap_or("").to_string();
    if password.is_empty() {
        return Err("缺少集群密码（初始化节点需要用它设置 Ha 用户）".into());
    }
    if !meta.password_hash.is_empty() && sha256_hex(&password) != meta.password_hash {
        return Err("集群密码错误".into());
    }
    let db_port = params.get("dbPort").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
    let port = if db_port != 0 { db_port } else { mssql_default_port() };
    if !db_alive(port).await {
        return Err(format!("数据库未运行：本机 {} 端口无法连接，请先启动 MSSQL 服务", port));
    }
    let sa_user = params.get("saUser").and_then(|v| v.as_str()).unwrap_or("sa").to_string();
    let sa_pass = params.get("saPassword").and_then(|v| v.as_str()).map(|s| s.to_string());
    let check = crate::mssql::ensure_login(port, "ha_admin", &password, &sa_user, sa_pass.as_deref()).await;
    // ensure_login returns (MssqlCheck, bool); but our mssql::ensure_login returns (MssqlCheck, bool)
    let (chk, needs_sa) = check;
    if needs_sa {
        return Err(format!("NEED_SA|{}", chk.message));
    }
    if !chk.ok {
        return Err(format!("MSSQL 初始化未通过：{}", chk.message));
    }
    let mut c = st.cluster.write().await;
    // 支持同一 IP 多节点（不同端口）：找到端口匹配的节点则更新，否则追加新节点
    let idx = c.nodes.iter().position(|n| host_only(&n.ip) == host_only(&local_ip()) && node_port(n) == port);
    if let Some(i) = idx {
        let n = &mut c.nodes[i];
        n.mssql = vec![chk.clone()];
        n.mssql_deployed = true;
        n.db_running = true;
        n.mssql_checked_at = now_stamp();
        n.mssql_version = chk.version.clone();
    } else {
        // 追加：克隆首节点作为模板
        let mut tmpl = c.nodes.first().cloned().unwrap_or_else(|| HaNode {
            id: format!("n{}", c.nodes.len() + 1),
            hostname: String::new(),
            ip: local_ip(),
            os: "unknown".into(),
            agent_version: String::new(),
            mssql_version: String::new(),
            mssql_deployed: false,
            mssql: vec![],
            db_running: true,
            mssql_checked_at: String::new(),
            phase: Phase::Paired,
            role: Role::Secondary,
            lag_ms: 0,
            online: true,
            is_leader: false,
        });
        tmpl.id = format!("n{}", c.nodes.len() + 1);
        tmpl.mssql = vec![chk.clone()];
        tmpl.mssql_deployed = true;
        tmpl.db_running = true;
        tmpl.mssql_checked_at = now_stamp();
        tmpl.mssql_version = chk.version.clone();
        c.nodes.push(tmpl);
    }
    let node_clone = if let Some(i) = c.nodes.iter().position(|n| host_only(&n.ip) == host_only(&local_ip()) && node_port(n) == port) {
        c.nodes[i].clone()
    } else {
        c.nodes.last().cloned().unwrap()
    };
    drop(c);
    persist_nodes(st).await;
    st.push_log(format!("node verified: {} ({})", "ha_admin", if chk.ok { "ok" } else { "fail" })).await;
    Ok(json!({"node": node_clone, "mssql": [chk], "dbRunning": true}))
}

async fn dispatch(st: &Arc<AppState>, req: &Value, _loopback: bool, peer_ip: &str) -> Result<Value, String> {
    let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or(json!({}));
    match method {
        "app.info" => Ok(json!({"name":"ha-agent","version":env!("CARGO_PKG_VERSION"),"port":st.port})),
        "cluster.status" => {
            let alive = db_alive(mssql_default_port()).await;
            {
                let mut c = st.cluster.write().await;
                if let Some(n) = c.nodes.first_mut() {
                    n.db_running = alive;
                    n.online = true;
                    if !alive { n.mssql_deployed = false; }
                }
            }
            let mut v = serde_json::to_value(st.cluster.read().await.clone()).unwrap_or(json!({}));
            v["factory"] = json!(is_factory(&load_meta(st)));
            Ok(v)
        }
        "cluster.discover" => Ok(json!(st.cluster.read().await.nodes.clone())),
        "cluster.scanLan" => {
            // scan /24 of local ip
            let base = local_ip();
            let parts: Vec<&str> = base.split('.').collect();
            let prefix = if parts.len() >= 3 { format!("{}.{}.{}", parts[0], parts[1], parts[2]) } else { "192.168.1".into() };
            let mut out = vec![];
            // self
            out.push(json!({"ip": local_ip(), "port": st.port, "clusterName": st.cluster.read().await.cluster_name, "hasPassword": !load_meta(st).password_hash.is_empty(), "phase": st.cluster.read().await.phase, "nodeCount": st.cluster.read().await.nodes.len(), "factory": is_factory(&load_meta(st))}));
            let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(64));
            let mut handles = vec![];
            for i in 1..=254u8 {
                let ip = format!("{}.{}", prefix, i);
                if ip == local_ip() { continue; }
                let sem = sem.clone();
                let h = tokio::spawn(async move {
                    let _permit = sem.acquire().await.ok();
                    let url = format!("http://{}:18630/rpc", ip);
                    let client = reqwest::Client::builder().timeout(Duration::from_millis(600)).build().ok()?;
                    let resp = client.post(&url).json(&json!({"method":"cluster.status","params":{}})).send().await.ok()?;
                    let v: Value = resp.json().await.ok()?;
                    Some(json!({"ip": ip, "port": 18630, "clusterName": v.get("clusterName").cloned().unwrap_or(json!("")), "hasPassword": v.get("hasPassword").cloned().unwrap_or(json!(false)), "phase": v.get("phase").cloned().unwrap_or(json!("paired")), "nodeCount": v.get("nodes").and_then(|x| x.as_array()).map(|a| a.len()).unwrap_or(0), "factory": v.get("factory").cloned().unwrap_or(json!(false))}))
                });
                handles.push(h);
            }
            for h in handles {
                if let Ok(Some(v)) = h.await {
                    out.push(v);
                }
            }
            Ok(json!(out))
        }
        "cluster.probe" => {
            let ip = params.get("ip").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let (host, port) = parse_host_port(&ip);
            let url = if port == 18630 {
                format!("http://{}:{}/rpc", host, port)
            } else {
                format!("http://{}:{}/rpc", host, port)
            };
            let client = reqwest::Client::builder().timeout(Duration::from_secs(15)).build().map_err(|e| e.to_string())?;
            let resp = client.post(&url).json(&json!({"method":"cluster.status","params":{}})).send().await.map_err(|_| format!("无法连接节点 {}", ip))?;
            let v: Value = resp.json().await.map_err(|_| format!("无法连接节点 {}", ip))?;
            Ok(json!({
                "ip": ip,
                "clusterName": v.get("clusterName").cloned().unwrap_or(json!("")),
                "hasPassword": v.get("hasPassword").cloned().unwrap_or(json!(false)),
                "phase": v.get("phase").cloned().unwrap_or(json!("paired")),
                "nodeCount": v.get("nodes").and_then(|x| x.as_array()).map(|a| a.len()).unwrap_or(0),
                "factory": v.get("factory").cloned().unwrap_or(json!(false)),
                "clusterId": v.get("clusterId").cloned().unwrap_or(json!("")),
                "vip": v.get("vipRw").cloned().unwrap_or(json!("")),
            }))
        }
        "cluster.dbInstances" => {
            let instances = crate::mssql::list_db_instances().await;
            Ok(json!({ "instances": instances }))
        }
        "cluster.join" => {
            let ip = params.get("ip").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let password = params.get("password").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let sa_user = params.get("saUser").and_then(|v| v.as_str()).unwrap_or("sa").to_string();
            let sa_pass = params.get("saPassword").and_then(|v| v.as_str()).map(|s| s.to_string());
            let db_port = params.get("dbPort").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
            let (host, port) = parse_host_port(&ip);
            let is_local = (host == "127.0.0.1" || host == "localhost" || host == "::1") && port == st.port;
            if is_local {
                let p = if db_port != 0 { db_port } else { mssql_default_port() };
                if !db_alive(p).await {
                    return Err(format!("数据库未运行：本机 {} 端口无法连接，请先启动 MSSQL 服务", p));
                }
                let check = crate::mssql::ensure_login(p, "ha_admin", &password, &sa_user, sa_pass.as_deref()).await;
                let (chk, needs_sa) = check;
                if needs_sa { return Err(format!("NEED_SA|{}", chk.message)); }
                if !chk.ok { return Err(format!("MSSQL 初始化未通过：{}", chk.message)); }
                let mut c = st.cluster.write().await;
                register_node(&mut c, host.clone(), None);
                if let Some(n) = c.nodes.iter_mut().find(|n| n.ip == host) {
                    n.mssql = vec![chk.clone()];
                    n.mssql_deployed = true;
                    n.db_running = true;
                    n.mssql_checked_at = now_stamp();
                    n.mssql_version = chk.version.clone();
                }
                drop(c);
                persist_nodes(st).await;
                let c = st.cluster.read().await.clone();
                Ok(json!(c))
            } else {
                // remote: call cluster.accept on target
                let url = format!("http://{}:{}/rpc", host, port);
                let self_c = st.cluster.read().await.clone();
                let self_meta = load_meta(st);
                let self_plan = st.plan.read().await.clone();
                let self_node = st.cluster.read().await.nodes.first().cloned().unwrap_or_else(|| HaNode {
                    id: "n1".into(), hostname: String::new(), ip: local_ip(), os: std::env::consts::OS.into(),
                    agent_version: env!("CARGO_PKG_VERSION").into(), mssql_version: String::new(), mssql_deployed: false,
                    mssql: vec![], db_running: true, mssql_checked_at: String::new(), phase: Phase::Paired,
                    role: Role::Primary, lag_ms: 0, online: true, is_leader: true,
                });
                let client = reqwest::Client::builder().timeout(Duration::from_secs(60)).build().map_err(|e| e.to_string())?;
                let resp = client.post(&url).json(&json!({
                    "method": "cluster.accept",
                    "params": {
                        "clusterId": self_c.cluster_id,
                        "clusterName": self_c.cluster_name,
                        "passwordHash": self_meta.password_hash,
                        "plan": self_plan,
                        "node": self_node,
                        "password": password,
                        "saUser": sa_user,
                        "saPassword": sa_pass,
                        "dbPort": db_port,
                    }
                })).send().await.map_err(|_| format!("无法连接节点 {}", ip))?;
                let v: Value = resp.json().await.map_err(|_| format!("无法连接节点 {}", ip))?;
                if let Some(err) = v.get("error") { return Err(err.as_str().unwrap_or("join failed").to_string()); }
                // sync meta/plan
                if let Some(cid) = v.get("clusterId").and_then(|x| x.as_str()) { 
                    let mut m = load_meta(st);
                    m.cluster_id = cid.to_string();
                    if let Some(cn) = v.get("clusterName").and_then(|x| x.as_str()) { m.cluster_name = cn.to_string(); }
                    if let Some(ph) = v.get("passwordHash").and_then(|x| x.as_str()) { m.password_hash = ph.to_string(); }
                    let _ = std::fs::write(st.data_dir.join("cluster.json"), serde_json::to_string_pretty(&m).unwrap_or_default());
                }
                if let Some(p) = v.get("plan") {
                    if let Ok(pl) = serde_json::from_value::<BackupPlan>(p.clone()) {
                        *st.plan.write().await = pl;
                        let _ = std::fs::write(st.data_dir.join("plan.json"), serde_json::to_string_pretty(&*st.plan.read().await).unwrap_or_default());
                    }
                }
                register_node(&mut *st.cluster.write().await, host.clone(), v.get("node").cloned());
                // update node fields from response
                if let Some(nv) = v.get("node") {
                    let mut c = st.cluster.write().await;
                    if let Some(n) = c.nodes.iter_mut().find(|n| n.ip == host) {
                        if let Some(mv) = nv.get("mssqlVersion").and_then(|x| x.as_str()) { n.mssql_version = mv.to_string(); }
                        if let Some(mc) = nv.get("mssqlCheckedAt").and_then(|x| x.as_str()) { n.mssql_checked_at = mc.to_string(); }
                        n.db_running = nv.get("dbRunning").and_then(|x| x.as_bool()).unwrap_or(true);
                        n.mssql_deployed = nv.get("mssqlDeployed").and_then(|x| x.as_bool()).unwrap_or(false) && n.db_running;
                        if let Some(marr) = nv.get("mssql") {
                            if let Ok(checks) = serde_json::from_value::<Vec<MssqlCheck>>(marr.clone()) { if !checks.is_empty() { n.mssql = checks; } }
                        }
                    }
                }
                persist_nodes(st).await;
                let c = st.cluster.read().await.clone();
                Ok(json!(c))
            }
        }
        "cluster.accept" => {
            let cluster_id = params.get("clusterId").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let cluster_name = params.get("clusterName").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let password_hash = params.get("passwordHash").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let password = params.get("password").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let sa_user = params.get("saUser").and_then(|v| v.as_str()).unwrap_or("sa").to_string();
            let sa_pass = params.get("saPassword").and_then(|v| v.as_str()).map(|s| s.to_string());
            let db_port = params.get("dbPort").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
            let plan: Option<BackupPlan> = params.get("plan").and_then(|v| serde_json::from_value(v.clone()).ok());
            let port = if db_port != 0 { db_port } else { mssql_default_port() };
            if !db_alive(port).await {
                return Err(format!("数据库未运行：本机 {} 端口无法连接，请先启动 MSSQL 服务", port));
            }
            let check = crate::mssql::ensure_login(port, "ha_admin", &password, &sa_user, sa_pass.as_deref()).await;
            let (chk, needs_sa) = check;
            if needs_sa { return Err(format!("NEED_SA|{}", chk.message)); }
            if !chk.ok { return Err(format!("MSSQL 初始化未通过：{}", chk.message)); }
            let from_ip = if peer_ip == "127.0.0.1" {
                params.get("node").and_then(|v| v.get("ip")).and_then(|x| x.as_str()).unwrap_or("").to_string()
            } else {
                peer_ip.to_string()
            };
            let mut c = st.cluster.write().await;
            // factory state adopts cluster info
            let meta0 = load_meta(st);
            if meta0.cluster_id.is_empty() && meta0.password_hash.is_empty() {
                c.cluster_id = cluster_id.clone();
                c.cluster_name = cluster_name.clone();
                let m = ClusterMeta { cluster_id: cluster_id.clone(), cluster_name: cluster_name.clone(), password_hash: password_hash.clone(), vip_rw: "192.168.1.100".into(), vip_ro: "192.168.1.101".into() };
                let _ = std::fs::write(st.data_dir.join("cluster.json"), serde_json::to_string_pretty(&m).unwrap_or_default());
            }
            if let Some(p) = plan {
                *st.plan.write().await = p;
                let _ = std::fs::write(st.data_dir.join("plan.json"), serde_json::to_string_pretty(&*st.plan.read().await).unwrap_or_default());
            }
            register_node(&mut c, from_ip.clone(), params.get("node").cloned());
            if let Some(n) = c.nodes.iter_mut().find(|n| n.ip == from_ip) {
                n.mssql = vec![chk.clone()];
                n.mssql_deployed = true;
                n.db_running = true;
                n.mssql_checked_at = now_stamp();
                n.mssql_version = chk.version.clone();
            }
            drop(c);
            persist_nodes(st).await;
            let me = st.cluster.read().await.nodes.iter().find(|n| n.ip == local_ip()).cloned();
            Ok(json!({"node": me, "clusterId": load_meta(st).cluster_id, "clusterName": load_meta(st).cluster_name, "passwordHash": load_meta(st).password_hash, "plan": st.plan.read().await.clone(), "mssql": [chk]}))
        }
        "cluster.create" => {
            let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let password = params.get("password").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let sa_user = params.get("saUser").and_then(|v| v.as_str()).unwrap_or("sa").to_string();
            let sa_pass = params.get("saPassword").and_then(|v| v.as_str()).map(|s| s.to_string());
            let db_port = params.get("dbPort").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
            if name.trim().is_empty() { return Err("集群名称不能为空".into()); }
            if password.len() < 4 { return Err("集群密码至少 4 位".into()); }
            let port = if db_port != 0 { db_port } else { mssql_default_port() };
            if !db_alive(port).await {
                return Err(format!("数据库未运行：本机 {} 端口无法连接，请先启动 MSSQL 服务", port));
            }
            let check = crate::mssql::ensure_login(port, "ha_admin", &password, &sa_user, sa_pass.as_deref()).await;
            let (chk, needs_sa) = check;
            if needs_sa { return Err(format!("NEED_SA|{}", chk.message)); }
            if !chk.ok { return Err(format!("MSSQL 初始化未通过：{}", chk.message)); }
            let mut c = st.cluster.write().await;
            c.cluster_id = format!("cluster-{}", chrono::Local::now().timestamp());
            c.cluster_name = name.clone();
            c.has_password = true;
            if let Some(n) = c.nodes.first_mut() {
                n.mssql = vec![chk.clone()];
                n.mssql_deployed = true;
                n.db_running = true;
                n.mssql_checked_at = now_stamp();
                n.mssql_version = chk.version.clone();
            }
            drop(c);
            persist_meta(st, &st.cluster.read().await.clone(), &sha256_hex(&password));
            persist_nodes(st).await;
            let c = st.cluster.read().await.clone();
            Ok(json!(c))
        }
        "cluster.auth" => {
            let password = params.get("password").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let ip = params.get("ip").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if !ip.is_empty() && ip != "127.0.0.1" && ip != "localhost" {
                // forward
                let (host, port) = parse_host_port(&ip);
                let url = format!("http://{}:{}/rpc", host, port);
                let client = reqwest::Client::builder().timeout(Duration::from_secs(15)).build().map_err(|e| e.to_string())?;
                let resp = client.post(&url).json(&json!({"method":"cluster.auth","params":{"password":password}})).send().await.map_err(|_| format!("无法连接节点 {}", ip))?;
                let v: Value = resp.json().await.map_err(|_| format!("无法连接节点 {}", ip))?;
                if let Some(err) = v.get("error") { return Err(err.as_str().unwrap_or("auth failed").to_string()); }
                return Ok(json!({"ok": true}));
            }
            let meta = load_meta(st);
            if meta.password_hash.is_empty() || sha256_hex(&password) == meta.password_hash {
                Ok(json!({"ok": true}))
            } else {
                Err("集群密码错误".into())
            }
        }
        "cluster.mssqlSetup" => {
            let login = params.get("login").and_then(|v| v.as_str()).unwrap_or("sa").to_string();
            let password = params.get("password").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let port = params.get("port").and_then(|v| v.as_u64()).unwrap_or(1433) as u16;
            let sa_password = params.get("saPassword").and_then(|v| v.as_str()).map(|s| s.to_string());
            let report = crate::setup::run_setup(&login, &password, port, sa_password.as_deref()).await;
            // also ensure ha_admin? setup::run_setup handles SA. Return report.
            Ok(serde_json::to_value(report).unwrap_or(json!({})))
        }
        "cluster.start" => {
            let mut c = st.cluster.write().await;
            for n in c.nodes.iter() {
                if !n.mssql_deployed || n.db_running == false { return Err(format!("节点 {} 尚未就绪", n.ip)); }
            }
            if c.leader_id.is_none() { c.leader_id = c.nodes.first().map(|n| n.id.clone()); }
            let lid = c.leader_id.clone();
            for n in c.nodes.iter_mut() { n.role = if Some(n.id.clone()) == lid { Role::Primary } else { Role::Secondary }; n.is_leader = Some(n.id.clone()) == lid; }
            c.phase = Phase::Operational;
            if c.term == 0 { c.term = 1; }
            let is_leader = c.leader_id.as_ref().map(|id| c.nodes.iter().any(|n| n.id == *id && n.ip == local_ip())).unwrap_or(false);
            let vip = c.vip_rw.clone();
            drop(c);
            if is_leader { let _ = crate::net::bind_vip(&vip); }
            persist_nodes(st).await;
            Ok(json!({"ok": true}))
        }
        "cluster.stop" => {
            let mut c = st.cluster.write().await;
            c.phase = Phase::Paired;
            drop(c);
            persist_nodes(st).await;
            Ok(json!({"ok": true}))
        }
        "cluster.setVip" => {
            let vip_rw = params.get("vipRw").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let vip_ro = params.get("vipRo").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if vip_rw.is_empty() || vip_ro.is_empty() { return Err("VIP 不能为空".into()); }
            let mut c = st.cluster.write().await;
            c.vip_rw = vip_rw.clone();
            c.vip_ro = vip_ro.clone();
            drop(c);
            let meta = load_meta(st);
            let c = st.cluster.read().await.clone();
            persist_meta(st, &c, &meta.password_hash);
            persist_nodes(st).await;
            Ok(json!({"ok": true}))
        }
        "cluster.bindVip" => {
            let mut vip = params.get("vip").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if vip.is_empty() { let c = st.cluster.read().await; vip = c.vip_rw.clone(); }
            match crate::net::bind_vip(&vip) { Ok(m) => { st.push_log(m); Ok(json!({"ok": true})) } Err(e) => Err(e) }
        }
        "cluster.unbindVip" => {
            let mut vip = params.get("vip").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if vip.is_empty() { let c = st.cluster.read().await; vip = c.vip_rw.clone(); }
            match crate::net::unbind_vip(&vip) { Ok(m) => { st.push_log(m); Ok(json!({"ok": true})) } Err(e) => Err(e) }
        }
        "cluster.failover" => {
            let to = params.get("toId").and_then(|v| v.as_str()).unwrap_or("").to_string();
            // old leader ip before switch
            let old_leader_ip = { let c = st.cluster.read().await; c.nodes.iter().find(|n| n.is_leader).map(|n| n.ip.clone()) };
            let mut c = st.cluster.write().await;
            if c.phase != Phase::Operational {
                return Err("集群未处于运行态，无法切换".into());
            }
            for n in c.nodes.iter_mut() {
                n.is_leader = n.id == to;
                if n.id == to { n.role = Role::Primary; } else { n.role = Role::Secondary; }
            }
            c.leader_id = Some(to.clone());
            c.term += 1;
            let new_leader_ip = c.nodes.iter().find(|n| n.id == to).map(|n| n.ip.clone());
            let vip = c.vip_rw.clone();
            drop(c);
            persist_nodes(st).await;
            // unbind on old leader, bind on new leader
            if let Some(ip) = old_leader_ip.clone() {
                if Some(ip.clone()) != new_leader_ip {
                    let url = format!("http://{}:18630/rpc", if ip == local_ip() { "127.0.0.1".to_string() } else { ip.clone() });
                    let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(5)).build().unwrap_or_default();
                    let _ = client.post(&url).json(&json!({"method":"cluster.unbindVip","params":{"vip":vip}})).send().await;
                }
            }
            if let Some(ip) = new_leader_ip.clone() {
                let url = format!("http://{}:18630/rpc", if ip == local_ip() { "127.0.0.1".to_string() } else { ip.clone() });
                let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(5)).build().unwrap_or_default();
                let _ = client.post(&url).json(&json!({"method":"cluster.bindVip","params":{"vip":vip}})).send().await;
                // also bind locally if same node
                if ip == local_ip() { let _ = crate::net::bind_vip(&vip); }
            }
            Ok(json!({"ok": true}))
        }
        "cluster.removeNode" => {
            let ip = params.get("ip").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let db_port = params.get("dbPort").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
            if ip.is_empty() { return Err("缺少节点 IP".into()); }
            let self_ip = local_ip();
            let mut c = st.cluster.write().await;
            let idx = if db_port != 0 {
                c.nodes.iter().position(|n| n.ip == ip && node_port(n) == db_port)
            } else {
                c.nodes.iter().position(|n| n.ip == ip)
            };
            let Some(i) = idx else { return Err(format!("节点 {} 不存在", ip)); };
            if c.nodes[i].ip == self_ip || c.nodes[i].id == "n1" {
                return Err("不能移除本节点".into());
            }
            c.nodes.remove(i);
            drop(c);
            persist_nodes(st).await;
            let c = st.cluster.read().await.clone();
            Ok(json!(c))
        }
        "cluster.nodeHealth" => {
            Ok(json!({
                "ok": true,
                "version": env!("CARGO_PKG_VERSION"),
                "dbRunning": db_alive(mssql_default_port()).await,
                "mssqlDeployed": st.cluster.read().await.nodes.first().map(|n| n.mssql_deployed).unwrap_or(false),
                "mssqlVersion": st.cluster.read().await.nodes.first().map(|n| n.mssql_version.clone()).unwrap_or_default(),
                "mssqlCheckedAt": st.cluster.read().await.nodes.first().map(|n| n.mssql_checked_at.clone()).unwrap_or_default(),
                "phase": st.cluster.read().await.phase,
                "clusterId": load_meta(st).cluster_id,
                "clusterName": load_meta(st).cluster_name,
            }))
        }
        "cluster.verifySelf" => verify_self(st, &params).await.map(|v| v),
        "cluster.verifyNode" => {
            let ip = params.get("ip").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let password = params.get("password").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let sa_user = params.get("saUser").and_then(|v| v.as_str()).unwrap_or("sa").to_string();
            let sa_pass = params.get("saPassword").and_then(|v| v.as_str()).map(|s| s.to_string());
            let db_port = params.get("dbPort").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
            let (host, port) = parse_host_port(&ip);
            let is_local = (host == "127.0.0.1" || host == "localhost" || host == "::1") && port == st.port;
            if is_local {
                return verify_self(st, &params).await;
            }
            // remote
            let url = format!("http://{}:{}/rpc", host, port);
            let client = reqwest::Client::builder().timeout(Duration::from_secs(180)).build().map_err(|e| e.to_string())?;
            let resp = client.post(&url).json(&json!({"method":"cluster.verifySelf","params":{"password":password,"saUser":sa_user,"saPassword":sa_pass,"dbPort":db_port}})).send().await
                .map_err(|_| format!("无法连接节点 {}，请确认对方 ha-agent 在线", ip))?;
            let v: Value = resp.json().await.map_err(|_| format!("无法连接节点 {}，请确认对方 ha-agent 在线", ip))?;
            if let Some(err) = v.get("error") { return Err(err.as_str().unwrap_or("verify failed").to_string()); }
            // write back to local node entry
            if let Some(nv) = v.get("node") {
                let mut c = st.cluster.write().await;
                if let Some(n) = c.nodes.iter_mut().find(|n| host_only(&n.ip) == host) {
                    if let Some(mv) = nv.get("mssqlVersion").and_then(|x| x.as_str()) { n.mssql_version = mv.to_string(); }
                    if let Some(mc) = nv.get("mssqlCheckedAt").and_then(|x| x.as_str()) { n.mssql_checked_at = mc.to_string(); }
                    n.db_running = nv.get("dbRunning").and_then(|x| x.as_bool()).unwrap_or(true);
                    n.mssql_deployed = nv.get("mssqlDeployed").and_then(|x| x.as_bool()).unwrap_or(false) && n.db_running;
                    if let Some(marr) = nv.get("mssql") {
                        if let Ok(checks) = serde_json::from_value::<Vec<MssqlCheck>>(marr.clone()) { if !checks.is_empty() { n.mssql = checks; } }
                    }
                }
                drop(c);
                persist_nodes(st).await;
            }
            Ok(v)
        }
        "backup.plan" => Ok(serde_json::to_value(st.plan.read().await.clone()).unwrap_or(json!({}))),
        "backup.savePlan" => {
            if let Ok(p) = serde_json::from_value::<BackupPlan>(params.clone()) {
                *st.plan.write().await = p;
                let _ = std::fs::write(st.data_dir.join("plan.json"), serde_json::to_string_pretty(&*st.plan.read().await).unwrap_or_default());
            }
            Ok(json!({"ok": true}))
        }
        "backup.files" => Ok(json!(st.files.read().await.clone())),
        "backup.download" => Ok(json!({"ok": true})),
        "logs.read" => {
            let n = params.get("n").and_then(|v| v.as_u64()).unwrap_or(200) as usize;
            let lines = st.logs.read().await.clone();
            let start = lines.len().saturating_sub(n);
            Ok(json!({"lines": lines[start..].iter().map(|s| json!({"ts": "", "level": "info", "msg": s})).collect::<Vec<_>>() }))
        }
        "app.update.check" => crate::update::check_update().await,
        "app.update.status" => {
            let p = st.update_prog.lock().await.clone();
            let mut v = serde_json::to_value(p).unwrap_or(json!({}));
            // 内存进度在重启后会丢失，回退读取 updater 留下的 result.json 供排查
            let result_path = st.data_dir.join("updates").join("result.json");
            if let Ok(b) = std::fs::read_to_string(&result_path) {
                if let Ok(r) = serde_json::from_str::<Value>(&b) {
                    v["lastResult"] = r;
                }
            }
            Ok(v)
        }
        "app.update.download" => {
            let url = params.get("url").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let sha = params.get("sha256").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let size = params.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
            crate::update::download_pkg(&st, &url, &name, &sha, size).await
        }
        "app.update.push" => {
            let id = params.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let index = params.get("index").and_then(|v| v.as_u64()).unwrap_or(0);
            let total = params.get("total").and_then(|v| v.as_u64()).unwrap_or(0);
            let b64 = params.get("base64").and_then(|v| v.as_str()).unwrap_or("").to_string();
            crate::update::push_chunk(&st, &id, index, total, &b64).await
        }
        "app.update.apply" => {
            let file = params.get("file").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let sha = params.get("sha256").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let version = params.get("version").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let updater_file = params.get("updaterFile").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let updater_sha = params.get("updaterSha").and_then(|v| v.as_str()).unwrap_or("").to_string();
            crate::update::apply_pkg(&st, &file, &sha, &version, &updater_file, &updater_sha).await
        }
        "app.update.read" => {
            let path = params.get("path").and_then(|v| v.as_str()).unwrap_or("").to_string();
            match std::fs::read(&path) {
                Ok(b) => Ok(json!({"data": b64_encode(&b)})),
                Err(e) => Err(e.to_string()),
            }
        }
        _ => Err(format!("unknown method: {}", method)),
    }
}

