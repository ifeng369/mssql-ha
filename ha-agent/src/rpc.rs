use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::{extract::{ConnectInfo, State}, http::StatusCode, response::IntoResponse, routing::post, Json, Router};
use serde_json::{json, Value};
use tokio::sync::RwLock;

use crate::accounts;
use crate::model::*;
use crate::pairing::PairingManager;

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct LogEntry {
    #[serde(default)] pub time: String,
    #[serde(default)] pub level: String,
    #[serde(default)] pub category: String,
    #[serde(default)] pub message: String,
}

fn log_time() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

fn append_log_file(data_dir: &Path, entry: &LogEntry) {
    let path = data_dir.join("runtime.log");
    if let Ok(m) = std::fs::metadata(&path) {
        if m.len() > 5 * 1024 * 1024 {
            let _ = std::fs::remove_file(data_dir.join("runtime.log.1"));
            let _ = std::fs::rename(&path, data_dir.join("runtime.log.1"));
        }
    }
    if let Ok(line) = serde_json::to_string(entry) {
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = writeln!(f, "{}", line);
        }
    }
}

pub struct AppState {
    pub data_dir: PathBuf,
    pub port: u16,
    pub cluster: RwLock<ClusterStatus>,
    pub plan: RwLock<BackupPlan>,
    pub pairing: tokio::sync::Mutex<PairingManager>,
    pub logs: RwLock<Vec<LogEntry>>,
    pub update_prog: tokio::sync::Mutex<crate::update::UpdateProgress>,
    pub sync: RwLock<SyncState>,
    pub sync_ports: RwLock<HashMap<u16, SyncState>>,
    /// 集群通信账号 ha_sys 密码（仅内存 + 加密落盘，不对外返回）
    pub ha_sys: RwLock<String>,
    /// 管理账户 ha_admin 密码（仅内存 + 加密落盘，可通过账号管理查看）
    pub ha_admin_pw: RwLock<String>,
    /// 设备唯一 ID（单设备单 agent）
    pub device_id: String,
    /// 本机凭据加密密钥（secret.key，不落 cluster.json）
    pub local_key: String,
    /// 认证失败限流：来源 IP -> (次数, 首次失败时间)
    pub auth_fails: std::sync::Mutex<HashMap<String, (u32, Instant)>>,
    /// TLS 首次信任状态：pending 只在认证成功后提交
    pub pin_state: Arc<std::sync::Mutex<crate::security::PinState>>,
}

fn rpc_ver_cmp(a: &str, b: &str) -> i32 {
    let pa: Vec<u32> = a.split('.').map(|x| x.parse().unwrap_or(0)).collect();
    let pb: Vec<u32> = b.split('.').map(|x| x.parse().unwrap_or(0)).collect();
    for i in 0..pa.len().max(pb.len()) {
        let d = pa.get(i).copied().unwrap_or(0) as i64 - pb.get(i).copied().unwrap_or(0) as i64;
        if d != 0 { return if d > 0 { 1 } else { -1 }; }
    }
    0
}

fn dedup_nodes(nodes: &mut Vec<HaNode>) {
    let mut kept: Vec<HaNode> = Vec::new();
    for n in nodes.drain(..) {
        let key = format!("{}:{}", n.ip, node_port(&n));
        if let Some(prev) = kept.iter_mut().find(|p| format!("{}:{}", p.ip, node_port(p)) == key) {
            let cmp = rpc_ver_cmp(&n.agent_version, &prev.agent_version);
            let better = cmp > 0 || (cmp == 0 && !prev.online && n.online);
            if better {
                let old_id = prev.id.clone();
                *prev = n;
                if prev.id.is_empty() { prev.id = old_id; }
            } else if prev.id.is_empty() && !n.id.is_empty() {
                prev.id = n.id.clone();
            }
        } else {
            kept.push(n);
        }
    }
    *nodes = kept;
}

fn ensure_unique_node_ids(nodes: &mut [HaNode]) {
    let mut used = std::collections::HashSet::new();
    let mut next = nodes.len() + 1;
    for n in nodes.iter_mut() {
        if n.id.is_empty() || !used.insert(n.id.clone()) {
            loop {
                let cand = format!("n{}", next);
                next += 1;
                if used.insert(cand.clone()) { n.id = cand; break; }
            }
        }
    }
}

impl AppState {
    pub fn new(data_dir: PathBuf, port: u16) -> Arc<Self> {
        let local_key = crate::util::local_key(&data_dir);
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
        // 去重：按 ip+端口，保留版本最高/在线记录
        dedup_nodes(&mut nodes);
        for n in nodes.iter_mut() {
            let alive = n.db_running;
            sync_mssql_alive(n, alive);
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
                ..Default::default()
            });
        } else {
            // ensure self node is first with current ip/hostname（多实例同 IP 时优先默认实例 1433）
            let self_ip = local_ip();
            let preferred_port = std::env::var("MSSQL_PORT").ok().and_then(|s| s.parse::<u16>().ok()).filter(|p| *p != 0).unwrap_or(1433);
            let self_idx = nodes.iter().position(|n| n.ip == self_ip && node_port(n) == preferred_port)
                .or_else(|| nodes.iter().position(|n| n.ip == self_ip));
            if let Some(idx) = self_idx {
                let mut n = nodes.remove(idx);
                n.hostname = hostname.clone();
                n.ip = self_ip;
                n.agent_version = env!("CARGO_PKG_VERSION").into();
                n.os = std::env::consts::OS.into();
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
                    ..Default::default()
                });
            }
            for n in nodes.iter_mut() {
                if n.ip == local_ip() {
                    n.os = std::env::consts::OS.into();
                    n.agent_version = env!("CARGO_PKG_VERSION").into();
                    n.online = true;
                }
            }
        }

        let device_id = std::fs::read_to_string(data_dir.join("device_id.txt"))
            .ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                let id = format!("dev-{}", crate::util::random_password(10).to_lowercase());
                if let Err(e) = crate::util::write_atomic(&data_dir.join("device_id.txt"), id.as_bytes()) {
                    tracing::error!("写入 device_id 失败：{}", e);
                }
                id
            });
        for n in nodes.iter_mut() {
            if n.ip == local_ip() && (n.agent_port == 0 || n.agent_port == port) {
                n.device_id = device_id.clone();
                n.agent_port = port;
            }
        }
        // 去重历史遗留的重复节点，保留版本最高记录；保留原有唯一 id 不重排
        dedup_nodes(&mut nodes);
        {
            let mut kept: Vec<HaNode> = Vec::new();
            for n in nodes.drain(..) {
                let key = if !n.instance_key.is_empty() {
                    format!("{}|{}", n.ip, n.instance_key)
                } else {
                    format!("{}|{}", n.ip, node_port(&n))
                };
                if let Some(prev) = kept.iter_mut().find(|p| {
                    let pk = if !p.instance_key.is_empty() { format!("{}|{}", p.ip, p.instance_key) } else { format!("{}|{}", p.ip, node_port(p)) };
                    pk == key
                }) {
                    if rpc_ver_cmp(&n.agent_version, &prev.agent_version) > 0 || (rpc_ver_cmp(&n.agent_version, &prev.agent_version) == 0 && !prev.online && n.online) {
                        let old_id = prev.id.clone();
                        *prev = n;
                        if prev.id.is_empty() { prev.id = old_id; }
                    }
                } else { kept.push(n); }
            }
            nodes = kept;
        }
        cleanup_placeholder_nodes(&mut nodes);
        ensure_unique_node_ids(&mut nodes);
        let mut cluster = ClusterStatus {
            cluster_id,
            cluster_name,
            has_password,
            phase: meta.phase,
            term: if meta.term == 0 { 1 } else { meta.term },
            leader_id: meta.leader_id.clone(),
            vip_rw: if meta.vip_rw.is_empty() { "192.168.1.100".into() } else { meta.vip_rw.clone() },
            vip_ro: if meta.vip_ro.is_empty() { "192.168.1.101".into() } else { meta.vip_ro.clone() },
            vip_mask: if meta.vip_mask.is_empty() { "255.255.0.0".into() } else { meta.vip_mask.clone() },
            vip_gateway: meta.vip_gateway.clone(),
            nodes,
            sync: SyncState::default(),
        };
        // 同步运行态持久化在 sync.json；重启后按磁盘状态恢复（角色以 leader 为准）
        let self_ip = local_ip();
        let is_primary = cluster.leader_id.as_ref()
            .map(|lid| cluster.nodes.iter().any(|n| &n.id == lid && n.ip == self_ip))
            .unwrap_or(false);
        let mut sync_state: SyncState = std::fs::read_to_string(data_dir.join("sync.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        if sync_state.db.is_empty() { sync_state.db = meta.sync_db.clone(); }
        sync_state.channel = "logship".into();
        sync_state.is_primary = is_primary;
        sync_state.running = sync_state.running && !sync_state.db.is_empty();
        cluster.sync = sync_state.clone();
        let mut sync_ports: HashMap<u16, SyncState> = HashMap::new();
        if let Ok(rd) = std::fs::read_dir(&data_dir) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if let Some(rest) = name.strip_prefix("sync-").and_then(|x| x.strip_suffix(".json")) {
                    if let Ok(port) = rest.parse::<u16>() {
                        if let Ok(ss) = std::fs::read_to_string(e.path()).map(|x| serde_json::from_str::<SyncState>(&x)) {
                            if let Ok(ss) = ss { sync_ports.insert(port, ss); }
                        }
                    }
                }
            }
        }
        let ha_secret = crate::util::decrypt_secret_compat(&meta.ha_sys_enc, &local_key, &meta.password_hash);
        let admin_secret = crate::util::decrypt_secret_compat(&meta.ha_admin_enc, &local_key, &meta.password_hash);
        let plan = std::fs::read_to_string(data_dir.join("plan.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let mut logs: Vec<LogEntry> = std::fs::read_to_string(data_dir.join("runtime.log"))
            .ok()
            .map(|s| s.lines().filter_map(|line| serde_json::from_str::<LogEntry>(line).ok()).collect())
            .unwrap_or_default();
        for l in logs.iter_mut() {
            if l.level.is_empty() { l.level = "info".into(); }
            if l.category.is_empty() { l.category = "system".into(); }
        }
        if logs.len() > 2000 { let cut = logs.len() - 2000; logs.drain(0..cut); }
        let ready = LogEntry {
            time: log_time(),
            level: "info".into(),
            category: "system".into(),
            message: format!("ha-agent 启动（版本 {}，监听端口 {}，本机 IP {}）", env!("CARGO_PKG_VERSION"), port, local_ip()),
        };
        append_log_file(&data_dir, &ready);
        logs.push(ready);
        let pairing = PairingManager::new(&data_dir);
        Arc::new(Self {
            data_dir: data_dir.clone(),
            port,
            cluster: RwLock::new(cluster),
            plan: RwLock::new(plan),
                pairing: tokio::sync::Mutex::new(pairing),
            logs: RwLock::new(logs),
            update_prog: tokio::sync::Mutex::new(crate::update::UpdateProgress::default()),
            sync: RwLock::new(sync_state),
            sync_ports: RwLock::new(sync_ports),
            ha_sys: RwLock::new(ha_secret),
            ha_admin_pw: RwLock::new(admin_secret),
            device_id,
            local_key,
            auth_fails: std::sync::Mutex::new(HashMap::new()),
            pin_state: Arc::new(std::sync::Mutex::new(crate::security::PinState::load(&data_dir))),
        })
    }

    pub fn auth_rate_blocked(&self, ip: &str) -> bool {
        let mut m = self.auth_fails.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((n, t)) = m.get(ip).copied() {
            if t.elapsed() > Duration::from_secs(60) {
                m.remove(ip);
                return false;
            }
            return n >= 5;
        }
        false
    }

    pub fn auth_rate_record(&self, ip: &str, ok: bool) {
        let mut m = self.auth_fails.lock().unwrap_or_else(|e| e.into_inner());
        if ok {
            m.remove(ip);
            return;
        }
        let now = Instant::now();
        let e = m.entry(ip.to_string()).or_insert((0, now));
        if e.1.elapsed() > Duration::from_secs(60) {
            *e = (1, now);
        } else {
            e.0 = e.0.saturating_add(1);
        }
    }

    pub(crate) async fn push_log(&self, level: &str, category: &str, msg: impl Into<String>) {
        let entry = LogEntry {
            time: log_time(),
            level: level.to_string(),
            category: category.to_string(),
            message: crate::security::redact(&msg.into()),
        };
        {
            let mut l = self.logs.write().await;
            l.push(entry.clone());
            let len = l.len();
            if len > 2000 {
                l.drain(0..len - 2000);
            }
        }
        append_log_file(&self.data_dir, &entry);
    }
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new().route("/rpc", post(rpc_handler)).with_state(state)
}

async fn rpc_handler(
    State(st): State<Arc<AppState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: axum::http::HeaderMap,
    req: Json<Value>,
) -> impl IntoResponse {
    // 只信任 TCP 对端地址，忽略可伪造的 X-Forwarded-For
    let peer_ip = addr.ip().to_string();
    let loopback = addr.ip().is_loopback();
    let method = req.0.get("method").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let host = headers.get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let auth_method = matches!(method.as_str(), "cluster.auth" | "cluster.verifySelf" | "cluster.verifyNode");
    if auth_method && st.auth_rate_blocked(&peer_ip) {
        return (StatusCode::OK, Json(json!({"error": "认证失败次数过多，请 60 秒后重试"})));
    }

    // RPC 鉴权：未入集群（无口令）节点全部放行；已入集群仅引导类方法匿名，其余校验 Bearer token
    let meta = load_meta(&st);
    if !meta.password_hash.is_empty() && !crate::security::is_public_method(&method) {
        let provided = headers.get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(|v| v.trim())
            .unwrap_or("");
        let secret = if meta.token_secret.is_empty() { meta.password_hash.clone() } else { meta.token_secret.clone() };
        let expected = crate::security::rpc_token(&secret);
        if !crate::security::token_ok(&expected, provided) {
            let _ = st.push_log("warn", "auth", crate::security::redact(&format!("拒绝未授权 RPC {} <- {}", method, peer_ip))).await;
            return (StatusCode::OK, Json(json!({"error": "未授权：缺少或错误的 RPC token"})));
        }
    }

    // 敏感操作审计
    let audited = matches!(
        method.as_str(),
        "cluster.accept" | "cluster.failover" | "cluster.promote"
            | "account.viewPassword" | "account.resetPassword" | "account.resetSaPassword"
            | "app.update.apply" | "app.update.push" | "app.update.download"
    );

    let res = dispatch(&st, &req.0, loopback, &peer_ip).await;
    if auth_method {
        st.auth_rate_record(&peer_ip, res.is_ok());
    }

    if audited {
        let actor = headers.get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.strip_prefix("Bearer ").unwrap_or(v).trim())
            .filter(|v| !v.is_empty())
            .map(|v| format!("token:{}", &crate::util::sha256_hex(v)[..12]))
            .unwrap_or_else(|| "anonymous".to_string());
        let ok = res.is_ok();
        crate::security::audit_append(
            &st.data_dir, &method,
            &actor,
            &crate::security::redact(&peer_ip),
            if ok { "ok" } else { "denied/error" },
        );
    }
    let via_vip: Option<(&'static str, String)> = {
        let c = st.cluster.read().await;
        let host_only = host.rsplit_once(':').map(|(h, _)| h).unwrap_or(&host).trim_matches(['[', ']']).to_string();
        if !host_only.is_empty() && host_only == c.vip_rw {
            Some(("rw", c.vip_rw.clone()))
        } else if !host_only.is_empty() && host_only == c.vip_ro {
            Some(("ro", c.vip_ro.clone()))
        } else { None }
    };
    match res {
        Ok(mut v) => {
            if v.is_object() && (method == "app.info" || method == "cluster.status" || method == "cluster.probe") {
                let identity = if via_vip.is_some() { "cluster_vip" } else { "node" };
                v["identity"] = json!(identity);
                v["agentPort"] = json!(st.port);
                if method != "cluster.probe" {
                    v["deviceId"] = json!(st.device_id);
                }
                v["nodeIp"] = json!(local_ip());
                if let Some((role, vip)) = &via_vip {
                    v["via"] = json!(format!("cluster-vip-{}", role));
                    v["vip"] = json!(vip);
                    v["vipRole"] = json!(role);
                    v["vipAgentPort"] = json!(18630);
                } else {
                    v["via"] = json!("node");
                }
            }
            (StatusCode::OK, Json(v))
        }
        Err(e) => (StatusCode::OK, Json(json!({"error": crate::security::redact(&e)}))),
    }
}

// Need ConnectInfo for loopback detection; use a wrapper via axum layer is complex. Instead detect by request? We'll keep simple: treat all as loopback false? That breaks pairCode removal (none). For join/create accept we need allow remote. We'll set loopback=false always? But cluster.status etc fine. However cluster.pairCode removed. So no need loopback gating except create (factory check uses meta). We'll ignore loopback.
// Actually to preserve remote detection for create (factory can be claimed by remote), keep loopback param false.

// We'll override: use axum ConnectInfo by changing handler signature:
// (handled below in a separate function not used)

/// 老版本升级迁移：原集群通信账号是 ha_admin；升级后拆分为
/// - ha_admin 管理账户（沿用原密码密文，支持查看/重置）
/// - ha_sys 新集群通信账户（自动生成密码、仅在集群内部使用）
pub async fn migrate_legacy_hasy(st: Arc<AppState>) {
    let meta = load_meta(&st);
    if meta.cluster_id.is_empty() || !meta.ha_sys_enc.is_empty() { return; }
    let mut port = 0u16;
    for _ in 0..20 {
        port = crate::sync::local_port(&st).await;
        if db_alive(port).await { break; }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    if port == 0 || !db_alive(port).await { return; }
    let new_pw = crate::util::random_password(24);
    match accounts::reset_login_local(&st, "ha_sys", &new_pw, Some(port)).await {
        Ok(_) => {
            *st.ha_sys.write().await = new_pw.clone();
            let mut m = load_meta(&st);
            let ph = m.password_hash.clone();
            let _ = ph;
            m.ha_sys_enc = crate::util::encrypt_secret(&new_pw, &st.local_key);
            save_meta(&st, &m);
            let _ = st.push_log("info", "account", "已创建内置集群通信账号 ha_sys").await;
        }
        Err(e) => { let _ = st.push_log("error", "account", format!("ha_sys 初始化失败：{}", e)).await; }
    }
}

/// 启动时把本机已加入集群的实例补登记到共享归属表（老版本升级迁移）
pub async fn backfill_ownership(st: Arc<AppState>) {
    let meta = load_meta(&st);
    {
        let mut c = st.cluster.write().await;
        let me = local_ip();
        for n in c.nodes.iter_mut() {
            if n.ip == me && (n.agent_port == 0 || n.agent_port == st.port) {
                n.device_id = st.device_id.clone();
                n.agent_port = st.port;
            }
        }
    }
    if meta.cluster_id.is_empty() { return; }
    let local_nodes: Vec<(usize, u16)> = {
        let c = st.cluster.read().await;
        let me = local_ip();
        c.nodes.iter().enumerate()
            .filter(|(_, n)| n.ip == me && (n.agent_port == 0 || n.agent_port == st.port))
            .map(|(i, n)| (i, node_port(n)))
            .filter(|(_, p)| *p != 0)
            .collect()
    };
    for (idx, p) in local_nodes {
        let key = instance_key_for_port(p).await;
        let _ = crate::registry::claim(&key, &meta.cluster_id, &meta.cluster_name, &local_ip(), st.port);
        let mut c = st.cluster.write().await;
        if let Some(n) = c.nodes.get_mut(idx) {
            n.device_id = st.device_id.clone();
            n.agent_port = st.port;
            n.instance_key = key;
            n.online = true;
        }
    }
    persist_nodes(&st).await;
}

fn unique_node_ips(nodes: &[HaNode]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for n in nodes {
        if !n.ip.is_empty() && seen.insert(n.ip.clone()) {
            out.push(n.ip.clone());
        }
    }
    out
}

fn quorum_size(nodes: &[HaNode]) -> usize {
    let n = unique_node_ips(nodes).len();
    if n == 0 { 1 } else { n / 2 + 1 }
}

fn has_quorum(nodes: &[HaNode], reachable: &HashSet<String>) -> bool {
    let ips = unique_node_ips(nodes);
    let alive = ips.iter().filter(|ip| reachable.contains(*ip)).count();
    alive >= quorum_size(nodes) && !ips.is_empty()
}

/// 只有达到多数派、且自己是对端可达的从节点中 IP 最小者才可升主，避免双主
fn should_promote(
    nodes: &[HaNode],
    self_ip: &str,
    reachable: &HashSet<String>,
    leader_ip: &str,
    leader_bad: bool,
    self_healthy: bool,
) -> bool {
    if !leader_bad || !self_healthy || leader_ip == self_ip || leader_ip.is_empty() {
        return false;
    }
    if !has_quorum(nodes, reachable) {
        return false;
    }
    let mut candidates: Vec<&str> = nodes.iter()
        .filter(|n| n.ip != leader_ip && reachable.contains(&n.ip) && (n.online || n.ip == self_ip))
        .map(|n| n.ip.as_str())
        .collect();
    candidates.sort_unstable();
    candidates.first().copied() == Some(self_ip)
}

static PEER_PIN_BOOTSTRAP_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();

/// 为集群成员补齐 TLS 公钥 pin：已存在会正常校验，首次连接允许 TOFU 临时记录，
/// 握手成功后提交。用于节点间互信缺失（升级/新增节点/历史成员）导致的误判离线。
async fn bootstrap_peer_pins(st: &Arc<AppState>, nodes: Vec<HaNode>) {
    let lock = PEER_PIN_BOOTSTRAP_LOCK.get_or_init(|| tokio::sync::Mutex::new(()));
    let _guard = lock.lock().await;
    let me = local_ip();
    let mut seen = std::collections::HashSet::new();
    for n in nodes {
        if n.ip.is_empty() { continue; }
        let (host, parsed_port) = parse_host_port(&n.ip);
        if host == me || host == "127.0.0.1" || host == "localhost" { continue; }
        let port = if parsed_port != 18630 { parsed_port } else if n.agent_port > 0 { n.agent_port } else { 18630 };
        if !seen.insert(format!("{}:{}", host, port)) { continue; }
        let url = format!("https://{}:{}/rpc", host, port);
        let ps = st.pin_state.clone();
        let Ok(client) = crate::security::https_client_builder_with_state(&st.data_dir, ps.clone(), true)
            .timeout(Duration::from_secs(5)).build() else { continue; };
        let ok = client.post(&url)
            .json(&json!({"method":"cluster.status","params":{}}))
            .send().await.is_ok();
        if ok {
            let _ = crate::security::commit_pending_pins(&ps);
        } else {
            crate::security::discard_pending_pins(&ps);
        }
    }
}

fn spawn_peer_pin_bootstrap(st: &Arc<AppState>, nodes: Vec<HaNode>) {
    if nodes.is_empty() { return; }
    let st2 = st.clone();
    tokio::spawn(async move { bootstrap_peer_pins(&st2, nodes).await; });
}

/// 只会话内存里缓存，容器内执行 SQL 的路径
pub async fn spawn_peer_watch(st: Arc<AppState>) {
    // 与 bootstrap 共用同一 PinState：补齐 pin 后无需重建 client，后台探测立即生效
    let client = crate::security::https_client_builder_with_state(
        &st.data_dir,
        st.pin_state.clone(),
        false,
    ).timeout(Duration::from_secs(5)).build().unwrap_or_default();
    let startup_nodes = { let c = st.cluster.read().await; c.nodes.clone() };
    spawn_peer_pin_bootstrap(&st, startup_nodes);
    let mut interval = tokio::time::interval(Duration::from_secs(5));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut misses: HashMap<String, u32> = HashMap::new();
    let mut db_misses: HashMap<String, u32> = HashMap::new();
    let mut no_quorum_rounds: u32 = 0;
    let mut last_vip_plan: Option<(String, String)> = None;
    let mut last_vip_plan_at = Instant::now();
    loop {
        interval.tick().await;
        let alive = db_alive(crate::sync::local_port(&st).await).await;
        let tracked: Vec<HaNode> = {
            let c = st.cluster.read().await;
            let mut seen = std::collections::HashSet::new();
            c.nodes.iter().filter(|n| n.ip != local_ip() && seen.insert(n.ip.clone())).cloned().collect()
        };
        let mut results: Vec<(String, Option<Value>, Option<Duration>)> = Vec::new();
        let mut peer_db: HashMap<String, bool> = HashMap::new();
        let client = Arc::new(client.clone());
        let mut set = tokio::task::JoinSet::new();
        for n in tracked.clone() {
            let client = client.clone();
            set.spawn(async move {
                let host = if let Some((ip_only, rest)) = n.ip.split_once(':') {
                    format!("{}:{}", ip_only, rest.parse::<u16>().unwrap_or(18630))
                } else if n.agent_port > 0 {
                    format!("{}:{}", n.ip, n.agent_port)
                } else { format!("{}:18630", n.ip) };
                let url = format!("https://{}/rpc", host);
                let start = Instant::now();
                let resp = client.post(&url).json(&json!({"method":"cluster.status","params":{}})).send().await;
                let elapsed = start.elapsed();
                match resp {
                    Ok(r) => match r.json::<Value>().await {
                        Ok(v) if v.get("error").is_none() => {
                            let db = v.get("dbRunning").and_then(|x| x.as_bool())
                                .or_else(|| v.get("nodes").and_then(|x| x.as_array()).and_then(|a| a.first()).and_then(|n0| n0.get("dbRunning")).and_then(|x| x.as_bool()))
                                .unwrap_or(true);
                            (n.ip, Some(v), Some(elapsed), Some(db))
                        }
                        _ => (n.ip, None, None, None),
                    },
                    Err(_) => (n.ip, None, None, None),
                }
            });
        }
        while let Some(joined) = set.join_next().await {
            let Ok((ip, v, elapsed, db)) = joined else { continue };
            match (&v, db) {
                (Some(_), Some(db)) => {
                    misses.insert(ip.clone(), 0);
                    peer_db.insert(ip.clone(), db);
                    if db { db_misses.insert(ip.clone(), 0); }
                    else { *db_misses.entry(ip.clone()).or_insert(0) += 1; }
                    results.push((ip, v, elapsed));
                }
                _ => {
                    *misses.entry(ip.clone()).or_insert(0) += 1;
                    db_misses.insert(ip.clone(), 0);
                    results.push((ip, None, None));
                }
            }
        }
        let reachable: HashSet<String> = {
            let mut set = HashSet::new();
            set.insert(local_ip());
            for (ip, v, _) in &results {
                if let Some(val) = v {
                    if val.get("error").is_none() { set.insert(ip.clone()); }
                }
            }
            set
        };

        let prev_local_alive = st.cluster.read().await.nodes.first().map(|n| n.db_running).unwrap_or(true);
        let mut node_events: Vec<(&'static str, String)> = Vec::new();
        {
            let c_prev = st.cluster.read().await;
            for (ip, v, _) in &results {
                let prev: Vec<&HaNode> = c_prev.nodes.iter().filter(|n| n.ip == *ip).collect();
                let prev_online = prev.iter().any(|n| n.online);
                let prev_db = prev.iter().any(|n| n.db_running);
                match v {
                    Some(val) => {
                        if prev.is_empty() {
                            let aport = val.get("agentPort").and_then(|x| x.as_u64()).unwrap_or(18630);
                            node_events.push(("info", format!("发现并上线节点 {}（agent 端口 {}）", ip, aport)));
                        } else if !prev_online {
                            node_events.push(("info", format!("节点 {} 恢复上线", ip)));
                        }
                        let db = peer_db.get(ip).copied().unwrap_or(true);
                        if !db && prev_db {
                            node_events.push(("warn", format!("节点 {} 数据库异常（数据库未运行）", ip)));
                        } else if db && prev.iter().any(|n| !n.db_running) {
                            node_events.push(("info", format!("节点 {} 数据库恢复正常", ip)));
                        }
                    }
                    None => {
                        if misses.get(ip).copied().unwrap_or(0) >= 3 && prev_online {
                            node_events.push(("warn", format!("节点 {} 离线（连续 3 轮探测失败）", ip)));
                        }
                    }
                }
            }
        }
        if prev_local_alive != alive {
            if !alive {
                node_events.push(("warn", "本机数据库心跳异常（数据库未运行）".to_string()));
            } else {
                node_events.push(("info", "本机数据库心跳恢复正常".to_string()));
            }
        }

        // 1) 更新各节点在线/数据库状态；同 IP 多实例按 ip+端口/instanceKey 对齐对端上报
        {
            let mut c = st.cluster.write().await;
            let me = local_ip();
            for n in c.nodes.iter_mut().filter(|n| n.ip == me) {
                n.online = true;
            }
            if let Some(n) = c.nodes.first_mut() {
                sync_mssql_alive(n, alive);
                n.online = true;
            }
            for (ip, v, elapsed) in &results {
                match v {
                    Some(val) => {
                        let peer_nodes = val.get("nodes").and_then(|x| x.as_array()).cloned().unwrap_or_default();
                        // 先清理对端设备不再上报的实例，避免旧节点被错误回填成重复实例
                        if !peer_nodes.is_empty() {
                            let peer_keys: Vec<(String, u16)> = peer_nodes.iter()
                                .filter(|x| x.get("ip").and_then(|s| s.as_str()) == Some(ip.as_str()))
                                .map(|x| {
                                    let k = x.get("instanceKey").and_then(|s| s.as_str()).unwrap_or("").to_string();
                                    let p = x.get("mssql").and_then(|m| m.as_array())
                                        .and_then(|a| a.iter().find(|m| m.get("ok").and_then(|o| o.as_bool()) == Some(true)).or_else(|| a.first()))
                                        .and_then(|m| m.get("port")).and_then(|p| p.as_u64()).unwrap_or(0) as u16;
                                    (k, p)
                                }).collect();
                            if !peer_keys.is_empty() {
                                c.nodes.retain(|n| n.ip != *ip || peer_keys.iter().any(|(k, p)| {
                                    (!k.is_empty() && n.instance_key == *k) || (*p != 0 && node_port(n) == *p)
                                }));
                            }
                        }
                        {
                        for node in c.nodes.iter_mut().filter(|n| n.ip == *ip) {
                            node.online = true;
                            let target_port = node_port(node);
                            let pn = peer_nodes.iter()
                                .filter(|x| x.get("ip").and_then(|s| s.as_str()) == Some(ip.as_str()))
                                .find(|x| {
                                    let xp = x.get("mssql").and_then(|m| m.as_array())
                                        .and_then(|a| a.iter().find(|m| m.get("ok").and_then(|o| o.as_bool()) == Some(true)).or_else(|| a.first()))
                                        .and_then(|m| m.get("port")).and_then(|p| p.as_u64()).unwrap_or(0) as u16;
                                    (!node.instance_key.is_empty() && x.get("instanceKey").and_then(|s| s.as_str()) == Some(node.instance_key.as_str()))
                                        || (target_port != 0 && xp == target_port)
                                })
                                .or_else(|| if node.instance_key.is_empty() && target_port == 0 {
                                    peer_nodes.iter().find(|x| x.get("ip").and_then(|s| s.as_str()) == Some(ip.as_str()))
                                } else { None });
                            if let Some(pn) = pn {
                                if let Some(db) = pn.get("dbRunning").and_then(|x| x.as_bool()) { node.db_running = db; }
                                if let Some(md) = pn.get("mssqlDeployed").and_then(|x| x.as_bool()) { node.mssql_deployed = md && node.db_running; }
                                if let Some(mv) = pn.get("mssqlVersion").and_then(|x| x.as_str()) { if !mv.is_empty() { node.mssql_version = mv.to_string(); } }
                                if let Some(av) = pn.get("agentVersion").and_then(|x| x.as_str()) { if !av.is_empty() { node.agent_version = av.to_string(); } }
                                if let Some(mc) = pn.get("mssqlCheckedAt").and_then(|x| x.as_str()) { if !mc.is_empty() { node.mssql_checked_at = mc.to_string(); } }
                                if let Ok(checks) = serde_json::from_value::<Vec<MssqlCheck>>(pn.get("mssql").cloned().unwrap_or(Value::Null)) {
                                    if !checks.is_empty() { node.mssql = checks; }
                                }
                                if node.db_running && !node.mssql_deployed && node.mssql.iter().any(|c| c.ok) {
                                    node.mssql_deployed = true;
                                }
                                if let Some(d) = pn.get("deviceId").and_then(|x| x.as_str()) { if !d.is_empty() { node.device_id = d.to_string(); } }
                                if let Some(k) = pn.get("instanceKey").and_then(|x| x.as_str()) { if !k.is_empty() { node.instance_key = k.to_string(); } }
                                if let Some(p) = pn.get("agentPort").and_then(|x| x.as_u64()) { if p > 0 { node.agent_port = p as u16; } }
                                if let Some(s) = pn.get("syncDb").and_then(|x| x.as_str()) { node.sync_db = s.to_string(); }
                                if let Some(s) = pn.get("syncChannel").and_then(|x| x.as_str()) { node.sync_channel = s.to_string(); }
                                if let Some(s) = pn.get("syncState").and_then(|x| x.as_str()) { node.sync_state = s.to_string(); }
                                if let Some(s) = pn.get("syncLagSec").and_then(|x| x.as_u64()) { node.sync_lag_sec = s; }
                            } else if let Some(db) = peer_db.get(ip).copied().or_else(|| val.get("dbRunning").and_then(|x| x.as_bool())) {
                                node.db_running = db;
                            }
                            if let Some(e) = elapsed { node.lag_ms = e.as_millis() as u64; }
                        }
                        }
                        // 对端同设备新增实例（如本机加入新实例）同步学习到成员表
                        for pn in peer_nodes.iter().filter(|x| x.get("ip").and_then(|s| s.as_str()) == Some(ip.as_str())) {
                            let pkey = pn.get("instanceKey").and_then(|s| s.as_str()).unwrap_or("");
                            let pport = pn.get("mssql").and_then(|m| m.as_array())
                                .and_then(|a| a.iter().find(|m| m.get("ok").and_then(|o| o.as_bool()) == Some(true)).or_else(|| a.first()))
                                .and_then(|m| m.get("port")).and_then(|p| p.as_u64()).unwrap_or(0) as u16;
                            let exists = c.nodes.iter().any(|n| n.ip == *ip && (
                                (!pkey.is_empty() && n.instance_key == pkey)
                                || (pport != 0 && node_port(n) == pport)
                            ));
                            if exists { continue; }
                            if let Ok(mut nn) = serde_json::from_value::<HaNode>(pn.clone()) {
                                let taken: std::collections::HashSet<String> = c.nodes.iter().map(|x| x.id.clone()).collect();
                                if nn.id.is_empty() || taken.contains(&nn.id) {
                                    let mut k = c.nodes.len() + 1;
                                    while taken.contains(&format!("n{}", k)) { k += 1; }
                                    nn.id = format!("n{}", k);
                                }
                                nn.online = true;
                                c.nodes.push(nn);
                            }
                        }
                    }
                    None => {
                        // 单次探测失败不立即判定离线，连续 3 轮（约 15s）失败才置离线，避免同步繁忙/网络抖动误报
                        if misses.get(ip).copied().unwrap_or(0) >= 3 {
                            for n in c.nodes.iter_mut().filter(|n| n.ip == *ip) { n.online = false; }
                        }
                    }
                }
            }
        }
        for (lv, msg) in node_events {
            let _ = st.push_log(lv, "node", msg).await;
        }

        // 2) 冲突收敛：对端 term 更高就无条件让位，避免脑裂
        //    注意各节点本地分配的 id 可能重复（都有 n1），leader 用 IP + 数据库实例端口对齐
        let mut adopt: Option<(String, u16, u64)> = None; // (leader_ip, leader_db_port, term)
        {
            let c = st.cluster.read().await;
            for (_ip, v, _) in &results {
                let Some(val) = v else { continue };
                let pterm = val.get("term").and_then(|x| x.as_u64()).unwrap_or(0);
                let pleader_id = val.get("leaderId").and_then(|x| x.as_str()).unwrap_or("");
                let peer_nodes = val.get("nodes").and_then(|x| x.as_array()).cloned().unwrap_or_default();
                let lnode = peer_nodes.iter()
                    .find(|n| !pleader_id.is_empty() && n.get("id").and_then(|x| x.as_str()) == Some(pleader_id))
                    .or_else(|| peer_nodes.iter().find(|n| n.get("isLeader").and_then(|x| x.as_bool()) == Some(true)));
                let leader_ip = lnode.and_then(|n| n.get("ip").and_then(|x| x.as_str())).unwrap_or("").to_string();
                let leader_port = lnode.map(|n| node_json_port(n)).unwrap_or(0);
                if pterm > c.term && !leader_ip.is_empty() {
                    adopt = Some((leader_ip, leader_port, pterm));
                }
            }
            // 本节点因 quorum 保护被降为 paired 后，若多数派恢复且对端仍一致认可某个
            // operational leader（含本节点自己），按同任期/更高任期收敛回去，避免永久停在“初始化中”。
            if adopt.is_none() && c.phase != Phase::Operational && has_quorum(&c.nodes, &reachable) {
                let mut best: Option<(u64, String, u16)> = None;
                for (_ip, v, _) in &results {
                    let Some(val) = v else { continue };
                    if val.get("phase").and_then(|x| x.as_str()) != Some("operational") { continue; }
                    let pterm = val.get("term").and_then(|x| x.as_u64()).unwrap_or(0);
                    let pleader_id = val.get("leaderId").and_then(|x| x.as_str()).unwrap_or("");
                    let peer_nodes = val.get("nodes").and_then(|x| x.as_array()).cloned().unwrap_or_default();
                    let lnode = peer_nodes.iter()
                        .find(|n| !pleader_id.is_empty() && n.get("id").and_then(|x| x.as_str()) == Some(pleader_id))
                        .or_else(|| peer_nodes.iter().find(|n| n.get("isLeader").and_then(|x| x.as_bool()) == Some(true)));
                    let leader_ip = lnode.and_then(|n| n.get("ip").and_then(|x| x.as_str())).unwrap_or("").to_string();
                    if leader_ip.is_empty() { continue; }
                    let leader_port = lnode.map(|n| node_json_port(n)).unwrap_or(0);
                    if best.as_ref().map(|b| pterm > b.0).unwrap_or(true) {
                        best = Some((pterm, leader_ip, leader_port));
                    }
                }
                if let Some((pterm, leader_ip, leader_port)) = best {
                    if pterm >= c.term {
                        adopt = Some((leader_ip, leader_port, pterm));
                    }
                }
            }
        }
        if let Some((leader_ip, leader_port, pterm)) = adopt {
            let self_leader = leader_ip == local_ip();
            let (vip, vip_ro, mask) = {
                let mut c = st.cluster.write().await;
                let lid = c.nodes.iter()
                    .find(|n| n.ip == leader_ip && (leader_port == 0 || node_port(n) == leader_port))
                    .or_else(|| c.nodes.iter().find(|n| n.ip == leader_ip))
                    .map(|n| n.id.clone());
                c.leader_id = lid.clone();
                c.term = pterm;
                c.phase = Phase::Operational;
                for n in c.nodes.iter_mut() {
                    n.is_leader = Some(&n.id) == lid.as_ref();
                    n.role = if n.is_leader { Role::Primary } else { Role::Secondary };
                    n.phase = Phase::Operational;
                }
                (c.vip_rw.clone(), c.vip_ro.clone(), c.vip_mask.clone())
            };
            if self_leader {
                // 对端更高任期认定本节点为主：对齐任期/角色后继续走本轮主节点 VIP 对账
                let meta = load_meta(&st);
                let snap = st.cluster.read().await.clone();
                persist_meta(&st, &snap, &meta);
                let _ = persist_nodes(&st).await;
                let _ = st.push_log("info", "cluster", format!("同步更高任期 term={}，本节点为主节点", pterm)).await;
            } else {
                // 本机不再是主节点：解绑读写 VIP；若本机仍是只读 VIP 承载节点则保持/绑定只读 VIP
                let _ = crate::net::unbind_vip(&vip);
                let me = local_ip();
                let ro_here = { let c = st.cluster.read().await; vip_ro_ip(&c).as_deref() == Some(me.as_str()) };
                if ro_here { let _ = crate::net::bind_vip(&vip_ro, &mask); }
                else { let _ = crate::net::unbind_vip(&vip_ro); }
                let meta = load_meta(&st);
                let snap = st.cluster.read().await.clone();
                persist_meta(&st, &snap, &meta);
                let _ = persist_nodes(&st).await;
                let _ = st.push_log("warn", "cluster", format!("检测到更高任期 term={}，本节点让位给主节点 {}", pterm, leader_ip)).await;
                let _ = st.push_log("warn", "vip", format!("主节点变更：本机解除读写 VIP {}，只读 VIP {} {}", vip, vip_ro, if ro_here { "保留在本机" } else { "同时解除" })).await;
                continue;
            }
        }

        // 3) 自动接管：需多数派在线，且自己是对端可达从节点中 IP 最小者，避免双主
        let promote = {
            let c = st.cluster.read().await;
            if c.phase != Phase::Operational { false } else {
                let self_ip = local_ip();
                let self_node = c.nodes.iter().find(|n| n.ip == self_ip);
                let leader = c.nodes.iter().find(|n| n.is_leader)
                    .or_else(|| c.leader_id.as_ref().and_then(|id| c.nodes.iter().find(|n| &n.id == id)));
                match (self_node, leader) {
                    (Some(sn), Some(ld)) if sn.id != ld.id && ld.ip != self_ip => {
                        let down = misses.get(&ld.ip).copied().unwrap_or(0) >= 3;
                        let db_bad = db_misses.get(&ld.ip).copied().unwrap_or(0) >= 2;
                        let self_healthy = sn.online && sn.db_running && alive;
                        should_promote(&c.nodes, &self_ip, &reachable, &ld.ip, down || db_bad, self_healthy)
                    }
                    _ => false,
                }
            }
        };
        if promote {
            let default_port = crate::sync::local_port(&st).await;
            let (vip, vip_ro, mask) = {
                let mut c = st.cluster.write().await;
                let self_id = c.nodes.iter().find(|n| n.ip == local_ip() && node_port(n) == default_port)
                    .or_else(|| c.nodes.iter().find(|n| n.ip == local_ip()))
                    .map(|n| n.id.clone()).unwrap_or_default();
                c.leader_id = Some(self_id.clone());
                c.term += 1;
                for n in c.nodes.iter_mut() {
                    n.is_leader = n.id == self_id;
                    n.role = if n.is_leader { Role::Primary } else { Role::Secondary };
                    n.phase = Phase::Operational;
                }
                (c.vip_rw.clone(), c.vip_ro.clone(), c.vip_mask.clone())
            };
            let meta = load_meta(&st);
            let snap = st.cluster.read().await.clone();
            persist_meta(&st, &snap, &meta);
            let _ = persist_nodes(&st).await;
            let _ = st.push_log("warn", "cluster", format!("主节点失联或数据库异常，本节点接管为新的主节点（term={}）", snap.term)).await;
            let _ = st.push_log("warn", "vip", format!("VIP 漂移：读写 VIP {} 漂移至本机 {}；只读 VIP {} 将分配到可用从节点", vip, local_ip(), vip_ro)).await;
            // 数据库升主由 sync::spawn_sync 按 leader_for_port 统一执行，避免与同步任务重复 promote
            let _ = crate::net::bind_vip(&vip, &mask);
            let ro_ip = {
                let c = st.cluster.read().await;
                c.nodes.iter().find(|n| n.ip != local_ip() && n.online).map(|n| n.ip.clone())
            };
            match ro_ip {
                Some(ip) => bind_vip_on(&st, &ip, &vip_ro, &mask).await,
                None => { let _ = crate::net::bind_vip(&vip_ro, &mask); }
            }
        }

        // 3.5) 主节点失去多数派连续 3 轮：放弃主节点身份并释放 VIP，防止脑裂
        {
            let (self_leader, quorum_ok, vip, vip_ro) = {
                let c = st.cluster.read().await;
                let sl = c.phase == Phase::Operational && c.leader_id.as_ref()
                    .map(|lid| c.nodes.iter().any(|n| &n.id == lid && n.ip == local_ip()))
                    .unwrap_or(false);
                (sl, has_quorum(&c.nodes, &reachable), c.vip_rw.clone(), c.vip_ro.clone())
            };
            if self_leader && !quorum_ok {
                no_quorum_rounds += 1;
            } else {
                no_quorum_rounds = 0;
            }
            if self_leader && no_quorum_rounds >= 3 {
                // 先 fencing 数据库，再释放 VIP，避免分区后旧主继续可写
                let ports = crate::sync::local_ports(&st).await;
                for p in ports {
                    if crate::sync::leader_for_port(&st, p).await {
                        crate::sync::fence(&st, p).await;
                    }
                }
                let _ = crate::net::unbind_vip(&vip);
                let _ = crate::net::unbind_vip(&vip_ro);
                let snap = {
                    let mut c = st.cluster.write().await;
                    c.phase = Phase::Paired;
                    c.leader_id = None;
                    for n in c.nodes.iter_mut() {
                        n.is_leader = false;
                        n.role = Role::Secondary;
                        n.phase = Phase::Paired;
                    }
                    c.clone()
                };
                let meta = load_meta(&st);
                persist_meta(&st, &snap, &meta);
                let _ = persist_nodes(&st).await;
                no_quorum_rounds = 0;
                let _ = st.push_log("error", "cluster", "本节点与多数派失联（quorum 不足），已 fencing 数据库并放弃主节点身份").await;
                let _ = st.push_log("warn", "vip", format!("quorum 保护：已释放本机读写 VIP {} 与只读 VIP {}", vip, vip_ro)).await;
            }
        }

        // 4) 主节点对账 VIP 承载：从节点掉线/恢复时自动把只读 VIP 迁到可用节点，读写 VIP 保持在主节点
        {
            let (self_leader, leader_ip, ro_ip, vip, vip_ro, mask, all_ips) = {
                let c = st.cluster.read().await;
                let self_leader = c.phase == Phase::Operational && c.leader_id.as_ref()
                    .map(|lid| c.nodes.iter().any(|n| &n.id == lid && n.ip == local_ip()))
                    .unwrap_or(false);
                (self_leader, vip_leader_ip(&c), vip_ro_ip(&c), c.vip_rw.clone(), c.vip_ro.clone(), c.vip_mask.clone(),
                 c.nodes.iter().map(|n| n.ip.clone()).collect::<Vec<_>>())
            };
            if self_leader && leader_ip.as_deref() == Some(local_ip().as_str()) {
                let plan = (leader_ip.clone().unwrap_or_default(), ro_ip.clone().unwrap_or_default());
                let changed = last_vip_plan.as_ref() != Some(&plan);
                let periodic = last_vip_plan_at.elapsed() > Duration::from_secs(10);
                if changed || periodic {
                    let me = local_ip();
                    let _ = crate::net::bind_vip(&vip, &mask);
                    if let Some(ip) = ro_ip.as_deref() {
                        if ip == me { let _ = crate::net::bind_vip(&vip_ro, &mask); }
                        else { bind_vip_on(&st, ip, &vip_ro, &mask).await; }
                    }
                    if changed {
                        let old_plan = last_vip_plan.clone();
                        for ip in &all_ips {
                            if ip != &me { unbind_vip_on(&st, ip, &vip).await; }
                            else if ro_ip.as_deref() != Some(me.as_str()) { let _ = crate::net::unbind_vip(&vip_ro); }
                            if Some(ip.as_str()) != ro_ip.as_deref() {
                                if ip == &me { let _ = crate::net::unbind_vip(&vip_ro); }
                                else { unbind_vip_on(&st, ip, &vip_ro).await; }
                            }
                        }
                        match old_plan {
                            Some((old_l, old_ro)) => {
                                if old_l != plan.0 || old_ro != plan.1 {
                                    let _ = st.push_log("warn", "vip", format!(
                                        "VIP 漂移：读写 VIP {} 承载节点 {} -> {}；只读 VIP {} 承载节点 {} -> {}",
                                        vip, old_l, plan.0, vip_ro, old_ro, plan.1)).await;
                                }
                            }
                            None => {
                                let _ = st.push_log("info", "vip", format!(
                                    "VIP 就位：读写 VIP {} 在 {}，只读 VIP {} 在 {}", vip, plan.0, vip_ro, plan.1)).await;
                            }
                        }
                    }
                    last_vip_plan = Some(plan);
                    last_vip_plan_at = Instant::now();
                }
            } else {
                last_vip_plan = None;
            }
        }

        let _ = persist_nodes(&st).await;
    }
}

// ---- helpers ----


pub(crate) fn b64_encode(input: &[u8]) -> String {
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

fn usable_local_ip(ip: &str) -> bool {
    !ip.is_empty() && ip != "::1" && !ip.starts_with("127.")
}

fn detect_local_ip() -> String {
    #[cfg(target_os = "linux")]
    if let Some(ip) = crate::sys::primary_ipv4() {
        if usable_local_ip(&ip) { return ip; }
    }
    if let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0") {
        if sock.connect("8.8.8.8:80").is_ok() {
            if let Ok(addr) = sock.local_addr() {
                let ip = addr.ip().to_string();
                if usable_local_ip(&ip) { return ip; }
            }
        }
    }
    "127.0.0.1".into()
}

static LOCAL_IP_CACHE: std::sync::RwLock<Option<String>> = std::sync::RwLock::new(None);

pub fn local_ip() -> String {
    if let Ok(v) = std::env::var("HA_SELF_IP") {
        let v = v.trim().to_string();
        if !v.is_empty() { return v; }
    }
    if let Ok(g) = LOCAL_IP_CACHE.read() {
        if let Some(ip) = g.as_ref() { return ip.clone(); }
    }
    let ip = detect_local_ip();
    if usable_local_ip(&ip) {
        if let Ok(mut g) = LOCAL_IP_CACHE.write() { *g = Some(ip.clone()); }
    }
    ip
}

fn refresh_cache(cache: &mut Option<String>, detected: &str) -> Option<String> {
    if !usable_local_ip(detected) { return None; }
    if cache.as_deref() == Some(detected) { return None; }
    *cache = Some(detected.to_string());
    Some(detected.to_string())
}

/// 检测本机主 IP 变化并刷新缓存；未变化或当前不可用时返回 None。
pub fn refresh_local_ip() -> Option<String> {
    if let Ok(v) = std::env::var("HA_SELF_IP") {
        if !v.trim().is_empty() { return None; }
    }
    match LOCAL_IP_CACHE.write() {
        Ok(mut g) => refresh_cache(&mut g, &detect_local_ip()),
        Err(_) => None,
    }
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

fn write_state_file(path: &Path, content: &str) {
    if let Err(e) = crate::util::write_atomic(path, content.as_bytes()) {
        tracing::error!("写入状态文件 {} 失败：{}", path.display(), e);
    }
}

/// 直接覆盖 cluster.json（同步配置等局部修改用）
pub fn save_meta(st: &AppState, meta: &ClusterMeta) {
    let path = st.data_dir.join("cluster.json");
    write_state_file(&path, &serde_json::to_string_pretty(meta).unwrap_or_default());
}

fn persist_meta(st: &AppState, c: &ClusterStatus, old: &ClusterMeta) {
    // 同步配置（库名/间隔/账号密码）不在 ClusterStatus 里，写回时保留原值
    let meta = ClusterMeta {
        cluster_id: c.cluster_id.clone(),
        cluster_name: c.cluster_name.clone(),
        password_hash: old.password_hash.clone(),
        token_secret: old.token_secret.clone(),
        vip_rw: c.vip_rw.clone(),
        vip_ro: c.vip_ro.clone(),
        vip_mask: c.vip_mask.clone(),
        vip_gateway: c.vip_gateway.clone(),
        phase: c.phase,
        term: c.term,
        leader_id: c.leader_id.clone(),
        sync_db: old.sync_db.clone(),
        sync_dbs: old.sync_dbs.clone(),
        log_sec: if old.log_sec == 0 { 5 } else { old.log_sec },
        log_sec_by_db: old.log_sec_by_db.clone(),
        sql_password: old.sql_password.clone(),
        ha_admin_enc: old.ha_admin_enc.clone(),
        ha_sys_enc: old.ha_sys_enc.clone(),
    };
    let path = st.data_dir.join("cluster.json");
    write_state_file(&path, &serde_json::to_string_pretty(&meta).unwrap_or_default());
}

async fn persist_nodes(st: &AppState) {
    let c = st.cluster.read().await.clone();
    let path = st.data_dir.join("nodes.json");
    write_state_file(&path, &serde_json::to_string_pretty(&c.nodes).unwrap_or_default());
}

fn mssql_default_port() -> u16 {
    std::env::var("MSSQL_PORT").ok().and_then(|s| s.parse().ok()).unwrap_or(1433)
}

async fn db_alive(port: u16) -> bool {
    tokio::time::timeout(Duration::from_millis(700), tokio::net::TcpStream::connect(("127.0.0.1", port)))
        .await.ok().and_then(|r| r.ok()).is_some()
}

/// 本机某个 SQL 端口对应的共享实例注册 key
async fn instance_key_for_port(port: u16) -> String {
    if let Some((name, rt)) = crate::mssql::container_for_port(port).await {
        crate::registry::instance_key(&rt, &name, port)
    } else {
        crate::registry::instance_key("native", "default", port)
    }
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

fn node_json_port(n: &Value) -> u16 {
    n.get("mssql").and_then(|x| x.as_array())
        .and_then(|a| a.iter().find(|x| x.get("ok").and_then(|o| o.as_bool()) == Some(true)).or_else(|| a.first()))
        .and_then(|x| x.get("port")).and_then(|x| x.as_u64())
        .unwrap_or(0) as u16
}

fn node_port(n: &HaNode) -> u16 {
    let ok = n.mssql.iter().find(|c| c.ok);
    (ok.or_else(|| n.mssql.first())).map(|c| c.port).unwrap_or(0)
}

/// 首次启动生成的空占位节点：无实例端口、无 instanceKey、无 MSSQL 验证记录
fn is_placeholder_node(n: &HaNode) -> bool {
    n.instance_key.trim().is_empty() && node_port(n) == 0 && n.mssql.is_empty()
}

/// 同一 IP 上已有真实实例节点时，清掉初始化阶段的空占位节点，避免加入集群后出现
/// “端口 - / 未就绪”的重复从节点
fn cleanup_placeholder_nodes(nodes: &mut Vec<HaNode>) {
    let valid_ips: std::collections::HashSet<String> = nodes.iter()
        .filter(|n| !is_placeholder_node(n))
        .map(|n| n.ip.clone())
        .collect();
    nodes.retain(|n| !(is_placeholder_node(n) && valid_ips.contains(&n.ip)));
}

/// 数据库恢复在线时，若已有成功的 MSSQL 验证记录，恢复 mssql_deployed，避免一直停在“未就绪”。
fn sync_mssql_alive(n: &mut HaNode, alive: bool) {
    n.db_running = alive;
    if !alive {
        n.mssql_deployed = false;
    } else if !n.mssql_deployed && n.mssql.iter().any(|c| c.ok) {
        n.mssql_deployed = true;
    }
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

/// 合并远端节点信息（按 ip+端口）：本机节点以本地为准，不被远端覆盖
fn merge_remote_node(c: &mut ClusterStatus, n: HaNode) {
    if n.ip == local_ip() { return; }
    if !n.device_id.is_empty() {
        c.nodes.retain(|x| x.ip == n.ip || x.device_id != n.device_id);
    }
    if let Some(ex) = c.nodes.iter_mut().find(|x| x.ip == n.ip && node_port(x) == node_port(&n)) {
        if !n.hostname.is_empty() { ex.hostname = n.hostname.clone(); }
        if !n.os.is_empty() { ex.os = n.os.clone(); }
        if !n.mssql_version.is_empty() { ex.mssql_version = n.mssql_version.clone(); }
        if !n.mssql.is_empty() { ex.mssql = n.mssql.clone(); }
        if !n.agent_version.is_empty() { ex.agent_version = n.agent_version.clone(); }
        if n.mssql_deployed { ex.mssql_deployed = true; }
        if n.db_running { ex.db_running = true; }
        if !n.mssql_checked_at.is_empty() { ex.mssql_checked_at = n.mssql_checked_at.clone(); }
        if !n.device_id.is_empty() { ex.device_id = n.device_id.clone(); }
        if !n.instance_key.is_empty() { ex.instance_key = n.instance_key.clone(); }
        if n.agent_port != 0 { ex.agent_port = n.agent_port; }
        if !n.sync_db.is_empty() { ex.sync_db = n.sync_db.clone(); }
        if !n.sync_channel.is_empty() { ex.sync_channel = n.sync_channel.clone(); }
        if !n.sync_state.is_empty() { ex.sync_state = n.sync_state.clone(); }
        if n.sync_lag_sec != 0 { ex.sync_lag_sec = n.sync_lag_sec; }
        if !n.mssql.is_empty() && n.mssql.iter().any(|m| m.ok) { ex.mssql = n.mssql.clone(); }
        // online 状态由 agent 自身巡检决定，不接受控制台/对端推送覆盖
    } else {
        let mut copy = n;
        // 避免与已有节点 id 冲突（控制台推来的表里 id 可能与本机节点重名）
        let taken: std::collections::HashSet<String> = c.nodes.iter().map(|x| x.id.clone()).collect();
        if copy.id.is_empty() || taken.contains(&copy.id) {
            let mut k = c.nodes.len() + 1;
            while taken.contains(&format!("n{}", k)) { k += 1; }
            copy.id = format!("n{}", k);
        }
        c.nodes.push(copy);
    }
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
    if !meta.password_hash.is_empty() && !crate::util::verify_password(&password, &meta.password_hash) {
        return Err("集群密码错误".into());
    }
    let db_port = params.get("dbPort").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
    let mut port = if db_port != 0 { db_port } else { mssql_default_port() };
    if !db_alive(port).await {
        match crate::mssql::ensure_native_tcp(port).await {
            Ok(Some(np)) => port = np,
            Err(e) => return Err(format!("开启 SQL TCP 协议失败：{}", e)),
            Ok(None) => {}
        }
        if !db_alive(port).await {
            return Err(format!("数据库未运行：本机 {} 端口无法连接，请先启动 MSSQL 服务", port));
        }
    }
    let sa_user = params.get("saUser").and_then(|v| v.as_str()).unwrap_or("sa").to_string();
    let sa_pass = params.get("saPassword").and_then(|v| v.as_str()).map(|s| s.to_string());
    let ha_pw = st.ha_sys.read().await.clone();
    let login_pw = if ha_pw.is_empty() { password.clone() } else { ha_pw };
    let check = crate::mssql::ensure_login(port, "ha_sys", &login_pw, &sa_user, sa_pass.as_deref()).await;
    // ensure_login returns (MssqlCheck, bool); but our mssql::ensure_login returns (MssqlCheck, bool)
    let (chk, needs_sa) = check;
    if needs_sa {
        return Err(format!("NEED_SA|{}", chk.message));
    }
    if !chk.ok {
        return Err(format!("MSSQL 初始化未通过：{}", chk.message));
    }
    let ikey = instance_key_for_port(port).await;
    crate::registry::claim(&ikey, &meta.cluster_id, &meta.cluster_name, &local_ip(), st.port)?;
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
        n.device_id = st.device_id.clone();
        n.agent_port = st.port;
        n.instance_key = ikey.clone();
    } else {
        // 追加：克隆首节点作为模板
        let taken: std::collections::HashSet<String> = c.nodes.iter().map(|x| x.id.clone()).collect();
        let mut k = c.nodes.len() + 1;
        while taken.contains(&format!("n{}", k)) { k += 1; }
        let mut tmpl = c.nodes.first().cloned().unwrap_or_else(|| HaNode {
            id: format!("n{}", k),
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
            ..Default::default()
        });
        tmpl.id = format!("n{}", k);
        tmpl.mssql = vec![chk.clone()];
        tmpl.mssql_deployed = true;
        tmpl.db_running = true;
        tmpl.mssql_checked_at = now_stamp();
        tmpl.mssql_version = chk.version.clone();
        tmpl.ip = local_ip();
        tmpl.device_id = st.device_id.clone();
        tmpl.agent_port = st.port;
        tmpl.instance_key = ikey.clone();
        tmpl.sync_db.clear();
        tmpl.sync_state.clear();
        tmpl.sync_lag_sec = 0;
        tmpl.is_leader = false;
        tmpl.role = Role::Secondary;
        c.nodes.push(tmpl);
    }
    let node_clone = if let Some(i) = c.nodes.iter().position(|n| host_only(&n.ip) == host_only(&local_ip()) && node_port(n) == port) {
        c.nodes[i].clone()
    } else {
        c.nodes.last().cloned().unwrap()
    };
    drop(c);
    persist_nodes(st).await;
    st.push_log("debug", "node", format!("节点验证：ha_sys（{}）", if chk.ok { "成功" } else { "失败" })).await;
    Ok(json!({"node": node_clone, "mssql": [chk], "dbRunning": true}))
}

async fn peer_agent_port(st: &AppState, ip: &str) -> u16 {
    let c = st.cluster.read().await;
    c.nodes.iter().find(|n| n.ip == ip && n.agent_port != 0).map(|n| n.agent_port).unwrap_or(18630)
}

async fn rpc_peer_at(ip: &str, port: u16, method: &str, params: Value) {
    let host = if ip == local_ip() { "127.0.0.1".to_string() } else { ip.to_string() };
    let url = format!("https://{}:{}/rpc", host, port);
    let client = crate::security::https_builder().timeout(std::time::Duration::from_secs(5)).build().unwrap_or_default();
    let _ = client.post(&url).json(&json!({"method": method, "params": params})).send().await;
}

async fn rpc_peer_st(st: &AppState, ip: &str, method: &str, params: Value) {
    let p = peer_agent_port(st, ip).await;
    rpc_peer_at(ip, p, method, params).await;
}

/// 带结果/错误返回的节点 RPC（账号下发等需要知道每个节点成败）
async fn rpc_peer_result_port(ip: &str, port: u16, method: &str, params: Value) -> Result<Value, String> {
    let host = if ip == local_ip() { "127.0.0.1".to_string() } else { ip.to_string() };
    let url = format!("https://{}:{}/rpc", host, port);
    let client = crate::security::https_builder().timeout(std::time::Duration::from_secs(60)).build().map_err(|e| e.to_string())?;
    let resp = client.post(&url).json(&json!({"method": method, "params": params})).send().await
        .map_err(|e| format!("连接 {} 失败：{}", ip, e))?;
    let v: Value = resp.json().await.map_err(|e| e.to_string())?;
    if let Some(err) = v.get("error").and_then(|x| x.as_str()) { return Err(err.to_string()); }
    Ok(v.get("result").cloned().unwrap_or(v))
}

async fn rpc_node_result(st: &AppState, ip: &str, method: &str, params: Value) -> Result<Value, String> {
    let p = peer_agent_port(st, ip).await;
    rpc_peer_result_port(ip, p, method, params).await
}

/// 把本机集群运行态同步给其余节点：各节点 leaderId 按 IP+实例端口对齐，VIP/phase 全网一致
async fn push_cluster_state(st: &Arc<AppState>) {
    let c = st.cluster.read().await.clone();
    let meta = load_meta(st);
    let leader_node = c.leader_id.as_ref().and_then(|lid| c.nodes.iter().find(|n| &n.id == lid));
    let leader_ip = leader_node.map(|n| n.ip.clone()).unwrap_or_default();
    let leader_db_port = leader_node.map(node_port).unwrap_or(0);
    let params = json!({
        "clusterId": c.cluster_id,
        "clusterName": c.cluster_name,
        "hasPassword": c.has_password,
        "passwordHash": meta.password_hash,
        "tokenSecret": meta.token_secret,
        "phase": match c.phase { Phase::Operational => "operational", Phase::Paired => "paired", Phase::Unpaired => "unpaired" },
        "term": c.term,
        "leaderIp": leader_ip,
        "leaderDbPort": leader_db_port,
        "vipRw": c.vip_rw,
        "vipRo": c.vip_ro,
        "vipMask": c.vip_mask,
        "vipGateway": c.vip_gateway,
        "syncDbs": meta.sync_dbs,
        "logSec": meta.log_sec,
        "logSecByDb": meta.log_sec_by_db,
    });
    let peers: Vec<(String, u16)> = c.nodes.iter().filter(|n| n.ip != local_ip()).map(|n| (n.ip.clone(), n.agent_port.max(18630))).collect();
    let mut handles = Vec::new();
    for (ip, port) in peers {
        let p = params.clone();
        handles.push(tokio::spawn(async move { rpc_peer_at(&ip, port, "cluster.syncState", p).await; }));
    }
    for h in handles { let _ = h.await; }
}

/// 在指定节点上绑定 VIP；本机直接操作网卡，远端走 RPC
async fn bind_vip_on(st: &AppState, ip: &str, vip: &str, mask: &str) {
    if vip.trim().is_empty() { return; }
    if ip == local_ip() {
        let _ = crate::net::bind_vip(vip, mask);
    } else {
        rpc_peer_st(st, ip, "cluster.bindVip", json!({"vip": vip, "mask": mask, "silent": true})).await;
    }
}

async fn unbind_vip_on(st: &AppState, ip: &str, vip: &str) {
    if vip.trim().is_empty() { return; }
    if ip == local_ip() {
        let _ = crate::net::unbind_vip(vip);
    } else {
        rpc_peer_st(st, ip, "cluster.unbindVip", json!({"vip": vip, "silent": true})).await;
    }
}

/// 主节点 IP（leader_id 为空时退回第一个节点）
fn vip_leader_ip(c: &ClusterStatus) -> Option<String> {
    let lid = c.leader_id.clone();
    c.nodes
        .iter()
        .find(|n| Some(n.id.clone()) == lid)
        .or_else(|| c.nodes.first())
        .map(|n| n.ip.clone())
}

/// 只读 VIP 承载节点：优先第一个从节点，没有从节点时退回主节点
fn vip_ro_ip(c: &ClusterStatus) -> Option<String> {
    let lid = c.leader_id.clone();
    c.nodes
        .iter()
        .find(|n| Some(&n.id) != lid.as_ref() && n.online)
        .or_else(|| c.nodes.iter().find(|n| Some(&n.id) == lid.as_ref()))
        .or_else(|| c.nodes.iter().find(|n| n.online))
        .or_else(|| c.nodes.first())
        .map(|n| n.ip.clone())
}

/// 进程重启后恢复 VIP：集群处于运行态时把读写/只读 VIP 重新绑回承载节点
pub async fn restore_vip_on_boot(st: Arc<AppState>) {
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    let (phase, leader_ip, ro_ip, vip, vip_ro, mask) = {
        let c = st.cluster.read().await;
        (
            c.phase,
            vip_leader_ip(&c),
            vip_ro_ip(&c),
            c.vip_rw.clone(),
            c.vip_ro.clone(),
            c.vip_mask.clone(),
        )
    };
    if phase != Phase::Operational {
        // 非运行态也可能残留上次崩溃/强杀留下的 VIP
        let me = local_ip();
        unbind_vip_on(&st, &me, &vip).await;
        unbind_vip_on(&st, &me, &vip_ro).await;
        return;
    }
    if let Some(ip) = leader_ip.as_deref() { bind_vip_on(&st, ip, &vip, &mask).await; }
    if let Some(ip) = ro_ip.as_deref() { bind_vip_on(&st, ip, &vip_ro, &mask).await; }
    // 本机不是承载节点时摘掉残留 VIP（IP 地址会随网卡跨进程重启保留）
    let me = local_ip();
    if Some(&me) != leader_ip.as_ref() { unbind_vip_on(&st, &me, &vip).await; }
    if Some(&me) != ro_ip.as_ref() { unbind_vip_on(&st, &me, &vip_ro).await; }
}

async fn dispatch(st: &Arc<AppState>, req: &Value, _loopback: bool, _peer_ip: &str) -> Result<Value, String> {
    let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or(json!({}));
    match method {
        "app.info" => Ok(json!({"name":"ha-agent","version":env!("CARGO_PKG_VERSION"),"port":st.port})),
        "cluster.status" => {
            let main_port = crate::sync::local_port(st).await;
            let alive = db_alive(main_port).await;
            let default_sync = crate::sync::current(st).await;
            let local_idx_ports: Vec<(usize, u16)> = {
                let c = st.cluster.read().await;
                let me = local_ip();
                c.nodes.iter().enumerate()
                    .filter(|(_, n)| n.ip == me && (n.agent_port == 0 || n.agent_port == st.port))
                    .map(|(i, n)| (i, node_port(n)))
                    .collect()
            };
            let mut alive_map: HashMap<usize, bool> = HashMap::new();
            for (i, p) in &local_idx_ports {
                let port = if *p > 0 { *p } else { main_port };
                alive_map.insert(*i, db_alive(port).await);
            }
            {
                let mut c = st.cluster.write().await;
                let me = local_ip();
                for n in c.nodes.iter_mut() {
                    if n.ip == me && (n.agent_port == 0 || n.agent_port == st.port) {
                        n.os = std::env::consts::OS.into();
                        n.device_id = st.device_id.clone();
                        n.agent_port = st.port;
                    }
                }
                if let Some(n) = c.nodes.first_mut() {
                    sync_mssql_alive(n, alive);
                    n.online = true;
                }
                for (i, ok) in alive_map.iter() {
                    if let Some(n) = c.nodes.get_mut(*i) {
                        sync_mssql_alive(n, *ok);
                        n.online = true;
                    }
                }
                // 本机同步状态写进对应主实例节点
                for (idx, p) in local_idx_ports.iter() {
                    let sp = if *p > 0 { *p } else { main_port };
                    let sync_state = crate::sync::current_at(st, Some(sp)).await;
                    let db_alive_here = alive_map.get(idx).copied().unwrap_or(false);
                    if let Some(n) = c.nodes.get_mut(*idx) {
                        n.sync_db = if sync_state.databases.is_empty() { sync_state.db.clone() } else { sync_state.databases.join(",") };
                        n.sync_channel = sync_state.channel.clone();
                        n.sync_lag_sec = if db_alive_here { sync_state.lag_sec } else { 0 };
                        n.sync_state = if !db_alive_here || !sync_state.running {
                            "off".into()
                        } else if !sync_state.last_error.is_empty() {
                            "error".into()
                        } else if sync_state.running && sync_state.is_primary {
                            "primary".into()
                        } else if sync_state.initialized {
                            "syncing".into()
                        } else {
                            "init".into()
                        };
                    }
                }
                c.sync = default_sync.clone();
            }
            let mut v = serde_json::to_value(st.cluster.read().await.clone()).unwrap_or(json!({}));
            v["factory"] = json!(is_factory(&load_meta(st)));
            Ok(v)
        }
        "cluster.discovery" => {
            let kind = params.get("kind").and_then(|v| v.as_str()).unwrap_or("");
            let meta = load_meta(st);
            match kind {
                "join" => {
                    if !is_factory(&meta) { return Err("节点已加入集群，不作为待加入节点".into()); }
                }
                "cluster" => {
                    if is_factory(&meta) { return Err("节点尚未加入集群".into()); }
                }
                "joinable" => {
                    let cid = params.get("clusterId").and_then(|v| v.as_str()).unwrap_or("").trim();
                    if cid.is_empty() || meta.cluster_id.is_empty() || meta.cluster_id != cid || is_factory(&meta) {
                        return Err("集群 ID 不匹配".into());
                    }
                }
                _ => return Err("未知发现类型".into()),
            }
            let mut sum = crate::discover::discovery_summary(st, kind == "joinable").await;
            if kind != "joinable" {
                if let Some(obj) = sum.as_object_mut() {
                    for k in ["deviceId", "vip", "vipRo", "instances"] {
                        obj.remove(k);
                    }
                }
            }
            Ok(sum)
        }
        "cluster.discover" => Ok(json!(st.cluster.read().await.nodes.clone())),
        "cluster.syncNodes" => {
            // 控制台把合并后的全量节点表推给每台 agent，保证成员表互通（自动选主需要）
            let arr = params.get("nodes").and_then(|v| v.as_array()).cloned().unwrap_or_default();
            {
                let mut c = st.cluster.write().await;
                for nv in arr {
                    if let Ok(n) = serde_json::from_value::<HaNode>(nv) { merge_remote_node(&mut c, n); }
                }
                cleanup_placeholder_nodes(&mut c.nodes);
            }
            persist_nodes(st).await;
            let c = st.cluster.read().await.clone();
            spawn_peer_pin_bootstrap(st, c.nodes.clone());
            Ok(json!(c))
        }
        "cluster.syncState" => {
            // 主节点把集群运行态同步给其它节点（各节点本地 id 分配可能不同，leader 用 IP 对齐）
            {
                let mut c = st.cluster.write().await;
                if let Some(v) = params.get("clusterId").and_then(|x| x.as_str()) { if !v.is_empty() { c.cluster_id = v.into(); } }
                if let Some(v) = params.get("clusterName").and_then(|x| x.as_str()) { c.cluster_name = v.into(); }
                if let Some(v) = params.get("hasPassword").and_then(|x| x.as_bool()) { c.has_password = v; }
                if let Some(v) = params.get("phase").and_then(|x| x.as_str()) {
                    c.phase = match v { "operational" => Phase::Operational, "unpaired" => Phase::Unpaired, _ => Phase::Paired };
                }
                if let Some(v) = params.get("term").and_then(|x| x.as_u64()) { c.term = v.max(1); }
                if let Some(v) = params.get("vipRw").and_then(|x| x.as_str()) { if !v.is_empty() { c.vip_rw = v.into(); } }
                if let Some(v) = params.get("vipRo").and_then(|x| x.as_str()) { if !v.is_empty() { c.vip_ro = v.into(); } }
                if let Some(v) = params.get("vipMask").and_then(|x| x.as_str()) { if !v.is_empty() { c.vip_mask = v.into(); } }
                if let Some(v) = params.get("vipGateway").and_then(|x| x.as_str()) { c.vip_gateway = v.into(); }
                let leader_ip = params.get("leaderIp").and_then(|x| x.as_str()).unwrap_or("").to_string();
                let leader_id = params.get("leaderId").and_then(|x| x.as_str()).unwrap_or("").to_string();
                let leader_db_port = params.get("leaderDbPort").and_then(|x| x.as_u64()).unwrap_or(0) as u16;
                let lid = if !leader_ip.is_empty() {
                    c.nodes.iter()
                        .find(|n| n.ip == leader_ip && (leader_db_port == 0 || node_port(n) == leader_db_port))
                        .or_else(|| c.nodes.iter().find(|n| n.ip == leader_ip))
                        .map(|n| n.id.clone())
                } else if !leader_id.is_empty() {
                    Some(leader_id)
                } else { None };
                c.leader_id = lid.clone();
                let ph = c.phase;
                for n in c.nodes.iter_mut() {
                    n.is_leader = Some(&n.id) == lid.as_ref();
                    n.role = if n.is_leader { Role::Primary } else { Role::Secondary };
                    n.phase = ph;
                }
            }
            let mut meta = load_meta(st);
            if let Some(h) = params.get("passwordHash").and_then(|x| x.as_str()) {
                if !h.is_empty() { meta.password_hash = h.to_string(); }
            }
            if let Some(ts) = params.get("tokenSecret").and_then(|x| x.as_str()) {
                if !ts.is_empty() { meta.token_secret = ts.to_string(); }
            }
            if let Some(v) = params.get("syncDbs").and_then(|x| x.as_array()) {
                meta.sync_dbs = v.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).filter(|s| crate::util::valid_db_name(s)).collect();
                meta.sync_db = meta.sync_dbs.first().cloned().unwrap_or_default();
            }
            if let Some(v) = params.get("logSec").and_then(|x| x.as_u64()) { if v > 0 { meta.log_sec = v; } }
            if let Some(v) = params.get("logSecByDb").and_then(|x| x.as_object()) {
                meta.log_sec_by_db = v.iter().filter_map(|(k, val)| {
                    if !crate::util::valid_db_name(k) { return None; }
                    val.as_u64().map(|n| (k.clone(), n.clamp(1, 300)))
                }).collect();
            }
            let snap = st.cluster.read().await.clone();
            persist_meta(st, &snap, &meta);
            persist_nodes(st).await;
            Ok(json!({"ok": true}))
        }
        "cluster.rename" => {
            // 仅改集群名：不动 term/leader/vip
            let name = params.get("clusterName").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            if name.is_empty() { return Err("集群名称不能为空".into()); }
            {
                let mut c = st.cluster.write().await;
                c.cluster_name = name.clone();
            }
            let snap = st.cluster.read().await.clone();
            let meta = load_meta(st);
            persist_meta(st, &snap, &meta);
            persist_nodes(st).await;
            // 只把「名称」广播给其它节点，且放后台执行：重发全量 cluster.syncState 会重算
            // leader/role，导致各节点反复改判主从而出现同步延迟；转发节点带 forwarded=true 不再继续转发
            let forwarded = params.get("forwarded").and_then(|v| v.as_bool()).unwrap_or(false);
            if !forwarded {
                let peers: Vec<(String, u16)> = snap.nodes.iter()
                    .filter(|n| n.ip != local_ip())
                    .map(|n| (n.ip.clone(), n.agent_port.max(18630)))
                    .collect();
                let st2 = st.clone();
                let n2 = name.clone();
                let peer_count = peers.len();
                tokio::spawn(async move {
                    for (ip, port) in peers {
                        rpc_peer_at(&ip, port, "cluster.rename", json!({ "clusterName": n2, "forwarded": true })).await;
                    }
                    let _ = st2.push_log("info", "cluster", format!("集群名称已同步到 {} 个节点", peer_count)).await;
                });
            }
            let _ = st.push_log("info", "cluster", format!("集群名称已修改为「{}」", name)).await;
            Ok(json!({"ok": true, "clusterName": name}))
        }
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
                    let url = format!("https://{}:18630/rpc", ip);
                    let client = crate::security::https_builder().timeout(Duration::from_millis(600)).build().ok()?;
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
                format!("https://{}:{}/rpc", host, port)
            } else {
                format!("https://{}:{}/rpc", host, port)
            };
            let client = crate::security::https_builder().timeout(Duration::from_secs(15)).build().map_err(|e| e.to_string())?;
            let resp = client.post(&url).json(&json!({"method":"cluster.status","params":{}})).send().await.map_err(|_| format!("无法连接节点 {}", ip))?;
            let v: Value = resp.json().await.map_err(|_| format!("无法连接节点 {}", ip))?;
            let identity = v.get("identity").and_then(|x| x.as_str()).unwrap_or("node").to_string();
            let vip = if identity == "cluster_vip" {
                v.get("vip").cloned().unwrap_or_else(|| v.get("vipRw").cloned().unwrap_or(json!("")))
            } else {
                v.get("vipRw").cloned().unwrap_or(json!(""))
            };
            Ok(json!({
                "ip": ip,
                "host": host,
                "port": port,
                "clusterName": v.get("clusterName").cloned().unwrap_or(json!("")),
                "hasPassword": v.get("hasPassword").cloned().unwrap_or(json!(false)),
                "phase": v.get("phase").cloned().unwrap_or(json!("paired")),
                "nodeCount": v.get("nodes").and_then(|x| x.as_array()).map(|a| a.len()).unwrap_or(0),
                "factory": v.get("factory").cloned().unwrap_or(json!(false)),
                "clusterId": v.get("clusterId").cloned().unwrap_or(json!("")),
                "vip": vip,
                "vipRo": v.get("vipRo").cloned().unwrap_or(json!("")),
                "identity": identity,
                "agentPort": v.get("agentPort").cloned().unwrap_or(json!(18630)),
                "nodeIp": v.get("nodeIp").cloned().unwrap_or(json!("")),
                "via": v.get("via").cloned().unwrap_or(json!("node")),
                "vipRole": v.get("vipRole").cloned().unwrap_or(json!("")),
                "vipAgentPort": v.get("vipAgentPort").cloned().unwrap_or(json!(18630)),
            }))
        }
        "cluster.dbInstances" => {
            let mut instances = crate::mssql::list_db_instances().await;
            let meta = load_meta(st);
            for inst in instances.iter_mut() {
                let key = crate::registry::instance_key(&inst.kind, &inst.name, inst.host_port);
                if let Some(own) = crate::registry::get(&key) {
                    if !own.cluster_id.is_empty() {
                        inst.owner_cluster_id = own.cluster_id.clone();
                        inst.owner_cluster_name = own.cluster_name.clone();
                        if own.cluster_id != meta.cluster_id {
                            inst.selectable = false;
                            inst.note = "其他集群".into();
                        }
                    }
                }
            }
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
                let mut p = if db_port != 0 { db_port } else { mssql_default_port() };
                if !db_alive(p).await {
                    match crate::mssql::ensure_native_tcp(p).await {
                        Ok(Some(np)) => p = np,
                        Err(e) => return Err(format!("开启 SQL TCP 协议失败：{}", e)),
                        Ok(None) => {}
                    }
                    if !db_alive(p).await {
                        return Err(format!("数据库未运行：本机 {} 端口无法连接，请先启动 MSSQL 服务", p));
                    }
                }
                let ha_pw = st.ha_sys.read().await.clone();
                let use_pw = if ha_pw.is_empty() { password.clone() } else { ha_pw };
                let check = crate::mssql::ensure_login(p, "ha_sys", &use_pw, &sa_user, sa_pass.as_deref()).await;
                let (chk, needs_sa) = check;
                if needs_sa { return Err(format!("NEED_SA|{}", chk.message)); }
                if !chk.ok { return Err(format!("MSSQL 初始化未通过：{}", chk.message)); }
                let ikey = instance_key_for_port(p).await;
                let meta = load_meta(st);
                let mut c = st.cluster.write().await;
                let local_match = c.nodes.iter().position(|n| n.ip == local_ip()
                    && ((n.agent_port == 0 || n.agent_port == st.port) && (node_port(n) == p || (!n.instance_key.is_empty() && n.instance_key == ikey))));
                let idx = local_match.or_else(|| {
                    // 复用本机首次启动生成的空占位节点，避免加入后留下端口为 0 的重复节点
                    c.nodes.iter().position(|n| n.ip == local_ip() && is_placeholder_node(n))
                }).or_else(|| {
                    // 兼容旧节点（未填 instanceKey/agentPort 且端口匹配）
                    c.nodes.iter().position(|n| n.ip == local_ip() && (node_port(n) == p || n.agent_port == 0))
                });
                let key_for_node = if let Some(i) = idx {
                    let n = &mut c.nodes[i];
                    n.mssql = vec![chk.clone()];
                    n.mssql_deployed = true;
                    n.db_running = true;
                    n.mssql_checked_at = now_stamp();
                    n.mssql_version = chk.version.clone();
                    n.device_id = st.device_id.clone();
                    n.agent_port = st.port;
                    if n.instance_key.is_empty() { n.instance_key = ikey.clone(); }
                    n.instance_key.clone()
                } else {
                    let taken: std::collections::HashSet<String> = c.nodes.iter().map(|x| x.id.clone()).collect();
                    let mut k = c.nodes.len() + 1;
                    while taken.contains(&format!("n{}", k)) { k += 1; }
                    let new_key = ikey.clone();
                    let mut tmpl = c.nodes.first().cloned().unwrap_or_else(|| HaNode {
                        id: format!("n{}", k), hostname: String::new(), ip: local_ip(), os: std::env::consts::OS.into(),
                        agent_version: env!("CARGO_PKG_VERSION").into(), mssql_version: String::new(), mssql_deployed: false,
                        mssql: vec![], db_running: true, mssql_checked_at: String::new(), phase: Phase::Paired,
                        role: Role::Secondary, lag_ms: 0, online: true, is_leader: false, ..Default::default()
                    });
                    tmpl.id = format!("n{}", k);
                    tmpl.hostname = format!("{}-{}", local_ip(), p);
                    tmpl.ip = local_ip();
                    tmpl.mssql = vec![chk.clone()];
                    tmpl.mssql_deployed = true;
                    tmpl.db_running = true;
                    tmpl.mssql_checked_at = now_stamp();
                    tmpl.mssql_version = chk.version.clone();
                    tmpl.role = Role::Secondary;
                    tmpl.is_leader = false;
                    tmpl.online = true;
                    tmpl.device_id = st.device_id.clone();
                    tmpl.agent_port = st.port;
                    tmpl.instance_key = new_key.clone();
                    tmpl.sync_db.clear(); tmpl.sync_channel.clear(); tmpl.sync_state.clear(); tmpl.sync_lag_sec = 0;
                    c.nodes.push(tmpl);
                    new_key
                };
                if !meta.cluster_id.is_empty() {
                    let _ = crate::registry::claim(&key_for_node, &meta.cluster_id, &meta.cluster_name, &local_ip(), st.port);
                }
                drop(c);
                persist_nodes(st).await;
                if !meta.sync_dbs.is_empty() && !st.sync_ports.read().await.contains_key(&p) {
                    crate::sync::init_port_state(st, p, meta.sync_dbs.clone()).await;
                    crate::sync::persist(st).await;
                }
                let _ = st.push_log("info", "node", format!("节点加入集群：本机 {} 实例端口 {}", local_ip(), p)).await;
                let c = st.cluster.read().await.clone();
                Ok(json!(c))
            } else {
                // remote: call cluster.accept on target
                let url = format!("https://{}:{}/rpc", host, port);
                let self_c = st.cluster.read().await.clone();
                let self_meta = load_meta(st);
                let self_plan = st.plan.read().await.clone();
                let ha_pw = st.ha_sys.read().await.clone();
                let admin_pw = st.ha_admin_pw.read().await.clone();
                if ha_pw.is_empty() { return Err("当前集群缺少 ha_sys 凭据，请先重置通信账号密码".into()); }
                if admin_pw.is_empty() { return Err("当前集群缺少 ha_admin 管理账户凭据，请先重置管理账户密码".into()); }
                let self_node = st.cluster.read().await.nodes.first().cloned().unwrap_or_else(|| HaNode {
                    id: "n1".into(), hostname: String::new(), ip: local_ip(), os: std::env::consts::OS.into(),
                    agent_version: env!("CARGO_PKG_VERSION").into(), mssql_version: String::new(), mssql_deployed: false,
                    mssql: vec![], db_running: true, mssql_checked_at: String::new(), phase: Phase::Paired,
                    role: Role::Primary, lag_ms: 0, online: true, is_leader: true,
                    ..Default::default()
                });
                // 加入一个新节点时本机还没有对方的 TLS pin，需要允许首次连接临时 TOFU；
                // 只有 cluster.accept 成功后提交 pin，失败则丢弃，避免新节点（尤其经 FRP/NAT 映射）被误报“无法连接”。
                let pin_state = st.pin_state.clone();
                let client = crate::security::https_client_builder_with_state(
                    &st.data_dir,
                    pin_state.clone(),
                    true,
                ).timeout(Duration::from_secs(60)).build().map_err(|e| e.to_string())?;
                let resp = match client.post(&url).json(&json!({
                    "method": "cluster.accept",
                    "params": {
                        "clusterId": self_c.cluster_id,
                        "clusterName": self_c.cluster_name,
                        "passwordHash": self_meta.password_hash,
                        "tokenSecret": self_meta.token_secret,
                        "plan": self_plan,
                        "node": self_node,
                        "nodes": self_c.nodes,
                        "password": password,
                        "haSysPassword": ha_pw,
                        "haAdminPassword": admin_pw,
                        "syncDbs": self_meta.sync_dbs,
                        "logSec": self_meta.log_sec,
                        "logSecByDb": self_meta.log_sec_by_db,
                        "vipRw": self_c.vip_rw,
                        "vipRo": self_c.vip_ro,
                        "vipMask": self_c.vip_mask,
                        "vipGateway": self_c.vip_gateway,
                        "phase": self_c.phase,
                        "term": self_c.term,
                        "leaderId": self_c.leader_id,
                        "saUser": sa_user,
                        "saPassword": sa_pass,
                        "dbPort": db_port,
                    }
                })).send().await {
                    Ok(r) => r,
                    Err(e) => {
                        crate::security::discard_pending_pins(&pin_state);
                        return Err(format!("无法连接节点 {}：{}", ip, e));
                    }
                };
                let v: Value = match resp.json().await {
                    Ok(v) => v,
                    Err(e) => {
                        crate::security::discard_pending_pins(&pin_state);
                        return Err(format!("读取节点 {} 响应失败：{}", ip, e));
                    }
                };
                if let Some(err) = v.get("error") {
                    crate::security::discard_pending_pins(&pin_state);
                    return Err(err.as_str().unwrap_or("join failed").to_string());
                }
                crate::security::commit_pending_pins(&pin_state)?;
                // sync meta/plan
                if let Some(cid) = v.get("clusterId").and_then(|x| x.as_str()) { 
                    let mut m = load_meta(st);
                    m.cluster_id = cid.to_string();
                    if let Some(cn) = v.get("clusterName").and_then(|x| x.as_str()) { m.cluster_name = cn.to_string(); }
                    if let Some(ph) = v.get("passwordHash").and_then(|x| x.as_str()) { m.password_hash = ph.to_string(); }
                    if let Some(ts) = v.get("tokenSecret").and_then(|x| x.as_str()) { if !ts.is_empty() { m.token_secret = ts.to_string(); } }
                    write_state_file(&st.data_dir.join("cluster.json"), &serde_json::to_string_pretty(&m).unwrap_or_default());
                }
                if let Some(p) = v.get("plan") {
                    if let Ok(pl) = serde_json::from_value::<BackupPlan>(p.clone()) {
                        *st.plan.write().await = pl;
                        write_state_file(&st.data_dir.join("plan.json"), &serde_json::to_string_pretty(&*st.plan.read().await).unwrap_or_default());
                    }
                }
                let node_val = v.get("node").cloned();
                // 合并对端返回的全量成员表（按 ip+端口，避免同机多实例互相覆盖）
                if let Some(arr) = v.get("nodes").and_then(|x| x.as_array()) {
                    let mut c = st.cluster.write().await;
                    for nv in arr.clone() {
                        if let Ok(n) = serde_json::from_value::<HaNode>(nv) { merge_remote_node(&mut c, n); }
                    }
                }
                // 用返回的本节点信息合并（agentPort/instanceKey/dbPort 都在其中）
                if let Some(nv) = node_val {
                    if let Ok(n) = serde_json::from_value::<HaNode>(nv) {
                        let mut c = st.cluster.write().await;
                        let _ = db_port;
                        merge_remote_node(&mut c, n);
                    }
                }
                persist_nodes(st).await;
                let _ = st.push_log("info", "node", format!("节点加入集群：{}（实例端口 {}）", ip, if db_port != 0 { db_port.to_string() } else { "自动".into() })).await;
                let c = st.cluster.read().await.clone();
                Ok(json!(c))
            }
        }
        "cluster.accept" => {
            let cluster_id = params.get("clusterId").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let cluster_name = params.get("clusterName").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let password_hash = params.get("passwordHash").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let ha_sys_pw = params.get("haSysPassword").and_then(|v| v.as_str()).unwrap_or("")
                .to_string();
            let ha_sys_pw = if ha_sys_pw.is_empty() {
                params.get("haAdminPassword").and_then(|v| v.as_str()).unwrap_or("")
                    .to_string()
            } else { ha_sys_pw };
            let ha_admin_pw = {
                let p = params.get("haAdminPassword").and_then(|v| v.as_str()).unwrap_or("").to_string();
                if p.is_empty() { crate::util::random_password(24) } else { p }
            };
            let sa_user = params.get("saUser").and_then(|v| v.as_str()).unwrap_or("sa").to_string();
            let sa_pass = params.get("saPassword").and_then(|v| v.as_str()).map(|s| s.to_string());
            let db_port = params.get("dbPort").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
            let incoming_phase = match params.get("phase").and_then(|x| x.as_str()) {
                Some("operational") => Some(Phase::Operational),
                Some("unpaired") => Some(Phase::Unpaired),
                Some("paired") => Some(Phase::Paired),
                _ => None,
            };
            let incoming_term = params.get("term").and_then(|x| x.as_u64()).unwrap_or(0);
            let incoming_leader_id = params.get("leaderId").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let plan: Option<BackupPlan> = params.get("plan").and_then(|v| serde_json::from_value(v.clone()).ok());
            if cluster_id.is_empty() { return Err("缺少集群 ID".into()); }
            let meta0 = load_meta(st);
            if !meta0.cluster_id.is_empty() && meta0.cluster_id != cluster_id {
                return Err("该节点已加入其他集群，不能重复加入".into());
            }
            let mut port = if db_port != 0 { db_port } else { mssql_default_port() };
            if !db_alive(port).await {
                match crate::mssql::ensure_native_tcp(port).await {
                    Ok(Some(np)) => port = np,
                    Err(e) => return Err(format!("开启 SQL TCP 协议失败：{}", e)),
                    Ok(None) => {}
                }
                if !db_alive(port).await {
                    return Err(format!("数据库未运行：本机 {} 端口无法连接，请先启动 MSSQL 服务", port));
                }
            }
            // 实例归属：其他集群已占用则拒绝
            let ikey = instance_key_for_port(port).await;
            if let Some(own) = crate::registry::get(&ikey) {
                if !own.cluster_id.is_empty() && own.cluster_id != cluster_id {
                    return Err(format!("该实例已属于集群 {}，不能重复添加", if own.cluster_name.is_empty() { &own.cluster_id } else { &own.cluster_name }));
                }
            }
            if ha_sys_pw.is_empty() { return Err("缺少集群通信账号凭据".into()); }
            let check = crate::mssql::ensure_login(port, "ha_sys", &ha_sys_pw, &sa_user, sa_pass.as_deref()).await;
            let (chk, needs_sa) = check;
            if needs_sa { return Err(format!("NEED_SA|{}", chk.message)); }
            if !chk.ok { return Err(format!("MSSQL 初始化未通过：{}", chk.message)); }
            // 管理账户 ha_admin 同样创建/同步
            {
                let (achk, aneeds) = crate::mssql::ensure_login(port, "ha_admin", &ha_admin_pw, &sa_user, sa_pass.as_deref()).await;
                if aneeds { return Err(format!("NEED_SA|{}", achk.message)); }
                if !achk.ok { return Err(format!("管理账户初始化未通过：{}", achk.message)); }
            }
            let ha_enc = crate::util::encrypt_secret(&ha_sys_pw, &st.local_key);
            let admin_enc = crate::util::encrypt_secret(&ha_admin_pw, &st.local_key);
            {
                let mut c = st.cluster.write().await;
                c.cluster_id = cluster_id.clone();
                c.cluster_name = cluster_name.clone();
                c.has_password = !password_hash.is_empty();
                if let Some(ph) = incoming_phase { c.phase = ph; }
                if incoming_term > 0 { c.term = incoming_term; }
                if !incoming_leader_id.is_empty() { c.leader_id = Some(incoming_leader_id.clone()); }
                if let Some(v) = params.get("vipRw").and_then(|x| x.as_str()) { if !v.is_empty() { c.vip_rw = v.into(); } }
                if let Some(v) = params.get("vipRo").and_then(|x| x.as_str()) { if !v.is_empty() { c.vip_ro = v.into(); } }
                if let Some(v) = params.get("vipMask").and_then(|x| x.as_str()) { if !v.is_empty() { c.vip_mask = v.into(); } }
                if let Some(v) = params.get("vipGateway").and_then(|x| x.as_str()) { c.vip_gateway = v.into(); }
            }
            let mut m = load_meta(st);
            m.cluster_id = cluster_id.clone();
            m.cluster_name = cluster_name;
            m.password_hash = password_hash.clone();
            if let Some(ts) = params.get("tokenSecret").and_then(|x| x.as_str()) {
                if !ts.is_empty() { m.token_secret = ts.to_string(); }
            }
            m.ha_admin_enc = admin_enc;
            m.ha_sys_enc = ha_enc;
            if let Some(v) = params.get("vipRw").and_then(|x| x.as_str()) { if !v.is_empty() { m.vip_rw = v.into(); } }
            if let Some(v) = params.get("vipRo").and_then(|x| x.as_str()) { if !v.is_empty() { m.vip_ro = v.into(); } }
            if let Some(v) = params.get("vipMask").and_then(|x| x.as_str()) { if !v.is_empty() { m.vip_mask = v.into(); } }
            if let Some(v) = params.get("vipGateway").and_then(|x| x.as_str()) { m.vip_gateway = v.into(); }
            if let Some(v) = params.get("syncDbs").and_then(|x| x.as_array()) {
                m.sync_dbs = v.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).filter(|s| crate::util::valid_db_name(s)).collect();
                m.sync_db = m.sync_dbs.first().cloned().unwrap_or_default();
            }
            if let Some(v) = params.get("logSec").and_then(|x| x.as_u64()) { if v > 0 { m.log_sec = v; } }
            if let Some(v) = params.get("logSecByDb").and_then(|x| x.as_object()) {
                m.log_sec_by_db = v.iter().filter_map(|(k, val)| {
                    if !crate::util::valid_db_name(k) { return None; }
                    val.as_u64().map(|n| (k.clone(), n.clamp(1, 300)))
                }).collect();
            }
            save_meta(st, &m);
            *st.ha_sys.write().await = ha_sys_pw;
            *st.ha_admin_pw.write().await = ha_admin_pw;
            if !m.sync_dbs.is_empty() {
                crate::sync::init_port_state(st, port, m.sync_dbs.clone()).await;
                crate::sync::persist(st).await;
            }
            crate::registry::claim(&ikey, &cluster_id, &load_meta(st).cluster_name, &local_ip(), st.port)?;
            if let Some(p) = plan {
                *st.plan.write().await = p;
                write_state_file(&st.data_dir.join("plan.json"), &serde_json::to_string_pretty(&*st.plan.read().await).unwrap_or_default());
            }
            {
                let mut c = st.cluster.write().await;
                // 合并发起方节点与全量成员表（remote 节点）
                if let Some(nv) = params.get("node").cloned() {
                    if let Ok(n) = serde_json::from_value::<HaNode>(nv) { merge_remote_node(&mut c, n); }
                }
                if let Some(arr) = params.get("nodes").and_then(|x| x.as_array()) {
                    for nv in arr.clone() {
                        if let Ok(n) = serde_json::from_value::<HaNode>(nv) { merge_remote_node(&mut c, n); }
                    }
                }
                // 本节点：按实例端口匹配（同机多实例追加），写入本次验证的实例信息
                let me_ip = local_ip();
                // 同一 deviceId 的旧 IP 记录（例如 VM 从 NAT 切到桥接后重新加入）直接清理
                let me_dev = st.device_id.clone();
                c.nodes.retain(|n| n.ip == me_ip || n.device_id.is_empty() || n.device_id != me_dev);
                let ph = c.phase;
                let matched = c.nodes.iter().position(|n| n.ip == me_ip
                    && (n.instance_key == ikey || node_port(n) == port || is_placeholder_node(n)));
                if let Some(i) = matched {
                    let n = &mut c.nodes[i];
                    n.mssql = vec![chk.clone()];
                    n.mssql_deployed = true;
                    n.db_running = true;
                    n.mssql_checked_at = now_stamp();
                    n.mssql_version = chk.version.clone();
                    n.phase = ph;
                    n.device_id = st.device_id.clone();
                    n.agent_port = st.port;
                    n.instance_key = ikey.clone();
                } else {
                    let taken: std::collections::HashSet<String> = c.nodes.iter().map(|x| x.id.clone()).collect();
                    let mut k = c.nodes.len() + 1;
                    while taken.contains(&format!("n{}", k)) { k += 1; }
                    let mut tmpl = c.nodes.iter().find(|n| n.ip == me_ip).cloned().unwrap_or_else(|| HaNode {
                        id: format!("n{}", k),
                        hostname: String::new(),
                        ip: me_ip.clone(),
                        os: std::env::consts::OS.into(),
                        agent_version: env!("CARGO_PKG_VERSION").into(),
                        mssql_version: String::new(),
                        mssql_deployed: false,
                        mssql: vec![],
                        db_running: true,
                        mssql_checked_at: String::new(),
                        phase: ph,
                        role: Role::Secondary,
                        lag_ms: 0,
                        online: true,
                        is_leader: false,
                        ..Default::default()
                    });
                    tmpl.id = format!("n{}", k);
                    tmpl.mssql = vec![chk.clone()];
                    tmpl.mssql_deployed = true;
                    tmpl.db_running = true;
                    tmpl.mssql_checked_at = now_stamp();
                    tmpl.mssql_version = chk.version.clone();
                    tmpl.phase = ph;
                    tmpl.ip = me_ip;
                    tmpl.device_id = st.device_id.clone();
                    tmpl.agent_port = st.port;
                    tmpl.instance_key = ikey.clone();
                    tmpl.is_leader = false;
                    tmpl.role = Role::Secondary;
                    tmpl.sync_db.clear();
                    tmpl.sync_state.clear();
                    tmpl.sync_lag_sec = 0;
                    c.nodes.push(tmpl);
                }
                cleanup_placeholder_nodes(&mut c.nodes);
                if c.leader_id.as_deref().map(|lid| !c.nodes.iter().any(|n| n.id == lid)).unwrap_or(true) {
                    c.leader_id = c.nodes.iter().find(|n| n.is_leader).map(|n| n.id.clone());
                }
                let lid = c.leader_id.clone();
                let phase_all = c.phase;
                for n in c.nodes.iter_mut() {
                    let is_leader = lid.as_deref() == Some(n.id.as_str());
                    n.is_leader = is_leader;
                    n.role = if is_leader { Role::Primary } else { Role::Secondary };
                    n.phase = phase_all;
                }
            }
            {
                let c = st.cluster.read().await;
                let mut m2 = load_meta(st);
                m2.phase = c.phase;
                m2.term = c.term;
                m2.leader_id = c.leader_id.clone();
                save_meta(st, &m2);
            }
            persist_nodes(st).await;
            let _ = st.push_log("info", "node", format!("节点已加入集群：{} 实例端口 {}（{}）", local_ip(), port, ikey)).await;
            let c = st.cluster.read().await.clone();
            // 新节点需要主动连接现有集群节点做日志同步/状态同步：后台为所有 peer 补齐 TLS pin
            spawn_peer_pin_bootstrap(st, c.nodes.clone());
            let all_nodes = c.nodes.clone();
            let me = all_nodes.iter().find(|n| n.ip == local_ip() && (n.instance_key == ikey || node_port(n) == port)).cloned()
                .or_else(|| all_nodes.iter().find(|n| n.ip == local_ip()).cloned());
            Ok(json!({"node": me, "nodes": all_nodes, "clusterId": c.cluster_id, "clusterName": c.cluster_name, "passwordHash": m.password_hash, "tokenSecret": m.token_secret, "plan": st.plan.read().await.clone(), "mssql": [chk]}))
        }
        "cluster.create" => {
            let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let password = params.get("password").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let sa_user = params.get("saUser").and_then(|v| v.as_str()).unwrap_or("sa").to_string();
            let sa_pass = params.get("saPassword").and_then(|v| v.as_str()).map(|s| s.to_string());
            let db_port = params.get("dbPort").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
            if name.trim().is_empty() { return Err("集群名称不能为空".into()); }
            if password.len() < 12 { return Err("集群密码至少 12 位".into()); }
            let mut port = if db_port != 0 { db_port } else { mssql_default_port() };
            if !db_alive(port).await {
                match crate::mssql::ensure_native_tcp(port).await {
                    Ok(Some(np)) => port = np,
                    Err(e) => return Err(format!("开启 SQL TCP 协议失败：{}", e)),
                    Ok(None) => {}
                }
                if !db_alive(port).await {
                    return Err(format!("数据库未运行：本机 {} 端口无法连接，请先启动 MSSQL 服务", port));
                }
            }
            let meta0 = load_meta(st);
            if !meta0.cluster_id.is_empty() {
                return Err("该节点已加入集群，不能重复创建".into());
            }
            // 实例归属检查 + 生成 ha_admin 随机密码（明文只在内存/事务中，不落盘不回传）
            let key0 = instance_key_for_port(port).await;
            if let Some(own) = crate::registry::get(&key0) {
                if !own.cluster_id.is_empty() {
                    return Err(format!("该实例已属于集群 {}", if own.cluster_name.is_empty() { &own.cluster_id } else { &own.cluster_name }));
                }
            }
            let ha_pw = crate::util::random_password(24);
            let admin_pw = crate::util::random_password(24);
            let check = crate::mssql::ensure_login(port, "ha_sys", &ha_pw, &sa_user, sa_pass.as_deref()).await;
            let (chk, needs_sa) = check;
            if needs_sa { return Err(format!("NEED_SA|{}", chk.message)); }
            if !chk.ok { return Err(format!("MSSQL 初始化未通过：{}", chk.message)); }
            {
                let (achk, aneeds) = crate::mssql::ensure_login(port, "ha_admin", &admin_pw, &sa_user, sa_pass.as_deref()).await;
                if aneeds { return Err(format!("NEED_SA|{}", achk.message)); }
                if !achk.ok { return Err(format!("管理账户初始化未通过：{}", achk.message)); }
            }
            let cluster_id = format!("cluster-{}", chrono::Local::now().timestamp());
            let ph = crate::util::hash_password(&password);
            let token_secret = crate::util::sha256_hex(&format!("{}{}", crate::util::random_password(32), chrono::Local::now().timestamp_nanos_opt().unwrap_or(0)));
            let enc = crate::util::encrypt_secret(&ha_pw, &st.local_key);
            let admin_enc = crate::util::encrypt_secret(&admin_pw, &st.local_key);
            {
                let mut c = st.cluster.write().await;
                c.cluster_id = cluster_id.clone();
                c.cluster_name = name.clone();
                c.has_password = true;
                c.nodes.first_mut().map(|n| n.id = "n1".into());
                if let Some(n) = c.nodes.first_mut() {
                    n.mssql = vec![chk.clone()];
                    n.mssql_deployed = true;
                    n.db_running = true;
                    n.mssql_checked_at = now_stamp();
                    n.mssql_version = chk.version.clone();
                    n.ip = local_ip();
                    n.device_id = st.device_id.clone();
                    n.agent_port = st.port;
                    n.instance_key = key0.clone();
                }
            }
            // 先记录 meta 让归属注册表拿到 clusterId/Name
            let mut m = load_meta(st);
            m.cluster_id = cluster_id.clone();
            m.cluster_name = name;
            m.password_hash = ph.clone();
            m.token_secret = token_secret;
            m.ha_sys_enc = enc;
            m.ha_admin_enc = admin_enc;
            if m.vip_rw.is_empty() { m.vip_rw = "192.168.1.100".into(); }
            if m.vip_ro.is_empty() { m.vip_ro = "192.168.1.101".into(); }
            save_meta(st, &m);
            *st.ha_sys.write().await = ha_pw;
            *st.ha_admin_pw.write().await = admin_pw;
            crate::registry::claim(&key0, &cluster_id, &m.cluster_name, &local_ip(), st.port)?;
            persist_nodes(st).await;
            let _ = st.push_log("info", "cluster", format!("创建集群「{}」（ID {}，首个实例端口 {}）", m.cluster_name, cluster_id, port)).await;
            let c = st.cluster.read().await.clone();
            Ok(json!(c))
        }
        "cluster.auth" => {
            let password = params.get("password").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let ip = params.get("ip").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if !ip.is_empty() && ip != "127.0.0.1" && ip != "localhost" {
                // forward
                let (host, port) = parse_host_port(&ip);
                let url = format!("https://{}:{}/rpc", host, port);
                let client = crate::security::https_client_builder_with_state(
                    &st.data_dir,
                    st.pin_state.clone(),
                    true,
                ).build().map_err(|e| e.to_string())?;
                let resp = client.post(&url).json(&json!({"method":"cluster.auth","params":{"password":password}})).send().await.map_err(|e| format!("无法连接节点 {}：{}", ip, e))?;
                let v: Value = resp.json().await.map_err(|e| e.to_string())?;
                if let Some(err) = v.get("error") {
                    crate::security::discard_pending_pins(&st.pin_state);
                    return Err(err.as_str().unwrap_or("auth failed").to_string());
                }
                if v.get("ok") == Some(&serde_json::json!(true)) {
                    crate::security::commit_pending_pins(&st.pin_state)?;
                } else {
                    crate::security::discard_pending_pins(&st.pin_state);
                }
                return Ok(v);
            }
            let meta = load_meta(st);
            if meta.password_hash.is_empty() || crate::util::verify_password(&password, &meta.password_hash) {
                // 返回 RPC token（裸 token）：控制端保存后自己拼 `Bearer <token>`，避免重复前缀
                let secret = if meta.token_secret.is_empty() { meta.password_hash.clone() } else { meta.token_secret.clone() };
                let token = if meta.password_hash.is_empty() { String::new() } else { crate::security::rpc_token(&secret) };
                Ok(json!({"ok": true, "token": token}))
            } else {
                let _ = st.push_log("warn", "auth", format!("集群认证失败（密码错误，来源 {}）", if ip.is_empty() { "本机" } else { ip.as_str() })).await;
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
            for n in c.nodes.iter_mut() { n.role = if Some(n.id.clone()) == lid { Role::Primary } else { Role::Secondary }; n.is_leader = Some(n.id.clone()) == lid; n.phase = Phase::Operational; }
            c.phase = Phase::Operational;
            if c.term == 0 { c.term = 1; }
            let leader_ip = vip_leader_ip(&c);
            let ro_ip = vip_ro_ip(&c);
            let vip = c.vip_rw.clone();
            let vip_ro = c.vip_ro.clone();
            let mask = c.vip_mask.clone();
            let all_ips: Vec<String> = c.nodes.iter().map(|n| n.ip.clone()).collect();
            drop(c);
            // 读写 VIP 落在主节点，只读 VIP 落在从节点（无从节点时退回主节点）
            if let Some(ip) = leader_ip.as_deref() { bind_vip_on(&st, ip, &vip, &mask).await; }
            if let Some(ip) = ro_ip.as_deref() { bind_vip_on(&st, ip, &vip_ro, &mask).await; }
            // 清掉其它节点上残留的 VIP，避免同一地址出现在两台机器上
            for ip in &all_ips {
                if Some(ip) != leader_ip.as_ref() { unbind_vip_on(&st, ip, &vip).await; }
                if Some(ip) != ro_ip.as_ref() { unbind_vip_on(&st, ip, &vip_ro).await; }
            }
            let meta = load_meta(st);
            let snap = st.cluster.read().await.clone();
            persist_meta(st, &snap, &meta);
            persist_nodes(st).await;
            push_cluster_state(st).await;
            let _ = st.push_log("info", "cluster", format!("集群启动：term={}，主节点 {}", snap.term, leader_ip.clone().unwrap_or_default())).await;
            let _ = st.push_log("info", "vip", format!("VIP 就位：读写 VIP {} -> {}，只读 VIP {} -> {}", vip, leader_ip.clone().unwrap_or_default(), vip_ro, ro_ip.clone().unwrap_or_default())).await;
            // 已配置同步库且尚未运行 → 随集群启动自动开始日志传送
            let any_sync_running = {
                let m = st.sync_ports.read().await;
                m.values().any(|s| s.running) || st.sync.read().await.running
            };
            if !meta.sync_dbs.is_empty() && !any_sync_running {
                if let Err(e) = crate::sync::start_all(st, Some(meta.sync_dbs.clone())).await {
                    let _ = st.push_log("error", "sync", format!("启动日志同步失败：{}", e)).await;
                }
            }
            Ok(json!({"ok": true}))
        }
        "cluster.stop" => {
            let mut c = st.cluster.write().await;
            c.phase = Phase::Paired;
            for n in c.nodes.iter_mut() { n.phase = Phase::Paired; }
            let vip = c.vip_rw.clone();
            let vip_ro = c.vip_ro.clone();
            let mut targets: Vec<(String, u16)> = Vec::new();
            for n in c.nodes.iter() {
                if !targets.iter().any(|(ip, _)| *ip == n.ip) {
                    targets.push((n.ip.clone(), n.agent_port.max(18630)));
                }
            }
            drop(c);
            // 停止集群：所有节点上的读写/只读 VIP 全部摘掉（并行执行，避免离线节点拖到超时）
            let mut groups: Vec<tokio::task::JoinHandle<()>> = Vec::new();
            let me = local_ip();
            for (ip, port) in targets {
                for v in [vip.clone(), vip_ro.clone()] {
                    if v.trim().is_empty() { continue; }
                    if ip == me {
                        groups.push(tokio::spawn(async move {
                            let _ = tokio::task::spawn_blocking(move || { let _ = crate::net::unbind_vip(&v); }).await;
                        }));
                    } else {
                        let ipc = ip.clone();
                        groups.push(tokio::spawn(async move {
                            rpc_peer_at(&ipc, port, "cluster.unbindVip", json!({"vip": v, "silent": true})).await;
                        }));
                    }
                }
            }
            let _ = tokio::time::timeout(Duration::from_secs(8), async {
                for h in groups { let _ = h.await; }
            }).await;
            let meta = load_meta(st);
            let snap = st.cluster.read().await.clone();
            persist_meta(st, &snap, &meta);
            persist_nodes(st).await;
            push_cluster_state(st).await;
            let _ = st.push_log("warn", "cluster", "集群已停止，进入待机状态，所有 VIP 已解除").await;
            Ok(json!({"ok": true}))
        }
        "cluster.setVip" => {
            let vip_rw = params.get("vipRw").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let vip_ro = params.get("vipRo").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let vip_mask = params.get("mask").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let vip_gateway = params.get("gateway").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if vip_rw.is_empty() || vip_ro.is_empty() { return Err("VIP 不能为空".into()); }
            let mut c = st.cluster.write().await;
            let old_rw = c.vip_rw.clone();
            let old_ro = c.vip_ro.clone();
            let operational = c.phase == crate::model::Phase::Operational;
            let leader_ip = vip_leader_ip(&c);
            let ro_ip = vip_ro_ip(&c);
            c.vip_rw = vip_rw.clone();
            c.vip_ro = vip_ro.clone();
            if !vip_mask.is_empty() { c.vip_mask = vip_mask; }
            if !vip_gateway.is_empty() { c.vip_gateway = vip_gateway; }
            let mask = c.vip_mask.clone();
            drop(c);
            // 运行态下改 VIP：解绑旧地址、绑定新地址（读写跟随主节点，只读跟随从节点）
            if operational {
                if let Some(ip) = leader_ip.as_deref() {
                    if old_rw != vip_rw { unbind_vip_on(&st, ip, &old_rw).await; }
                    bind_vip_on(&st, ip, &vip_rw, &mask).await;
                }
                if let Some(ip) = ro_ip.as_deref() {
                    if old_ro != vip_ro { unbind_vip_on(&st, ip, &old_ro).await; }
                    bind_vip_on(&st, ip, &vip_ro, &mask).await;
                }
            }
            let meta = load_meta(st);
            let c = st.cluster.read().await.clone();
            persist_meta(st, &c, &meta);
            persist_nodes(st).await;
            push_cluster_state(st).await;
            let _ = st.push_log("info", "vip", format!(
                "修改 VIP 配置：读写 {} -> {}，只读 {} -> {}，掩码 {}",
                old_rw, c.vip_rw, old_ro, c.vip_ro, c.vip_mask)).await;
            Ok(json!({"ok": true}))
        }
        "cluster.bindVip" => {
            let mut vip = params.get("vip").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let mask = params.get("mask").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if vip.is_empty() { let c = st.cluster.read().await; vip = c.vip_rw.clone(); }
            let msk = if mask.is_empty() { st.cluster.read().await.vip_mask.clone() } else { mask };
            let silent = params.get("silent").and_then(|v| v.as_bool()).unwrap_or(false);
            match crate::net::bind_vip(&vip, &msk) {
                Ok(m) => { if !silent { st.push_log("info", "vip", format!("绑定 VIP {}：{}", vip, m)).await; } Ok(json!({"ok": true})) }
                Err(e) => { if !silent { st.push_log("error", "vip", format!("绑定 VIP {} 失败：{}", vip, e)).await; } Err(e) }
            }
        }
        "cluster.unbindVip" => {
            let mut vip = params.get("vip").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if vip.is_empty() { let c = st.cluster.read().await; vip = c.vip_rw.clone(); }
            let silent = params.get("silent").and_then(|v| v.as_bool()).unwrap_or(false);
            match crate::net::unbind_vip(&vip) {
                Ok(m) => { if !silent { st.push_log("info", "vip", format!("解绑 VIP {}：{}", vip, m)).await; } Ok(json!({"ok": true})) }
                Err(e) => { if !silent { st.push_log("error", "vip", format!("解绑 VIP {} 失败：{}", vip, e)).await; } Err(e) }
            }
        }
        "cluster.failover" => {
            let to = params.get("toId").and_then(|v| v.as_str()).unwrap_or("").to_string();
            // 切换前的读写/只读 VIP 承载节点
            let mut c = st.cluster.write().await;
            if c.phase != Phase::Operational {
                return Err("集群未处于运行态，无法切换".into());
            }
            let old_leader_ip = vip_leader_ip(&c).or_else(|| c.nodes.iter().find(|n| n.is_leader).map(|n| n.ip.clone()));
            let old_ro_ip = vip_ro_ip(&c);
            let vip = c.vip_rw.clone();
            let vip_ro = c.vip_ro.clone();
            let mask = c.vip_mask.clone();
            for n in c.nodes.iter_mut() {
                n.is_leader = n.id == to;
                if n.id == to { n.role = Role::Primary; } else { n.role = Role::Secondary; }
            }
            c.leader_id = Some(to.clone());
            c.term += 1;
            let new_leader_ip = vip_leader_ip(&c);
            let new_ro_ip = vip_ro_ip(&c);
            drop(c);
            let meta = load_meta(st);
            let snap = st.cluster.read().await.clone();
            persist_meta(st, &snap, &meta);
            persist_nodes(st).await;
            // 旧承载节点解绑（已不再承载时）
            if let Some(ip) = old_leader_ip.as_deref() {
                if Some(ip) != new_leader_ip.as_deref() { unbind_vip_on(&st, ip, &vip).await; }
            }
            if let Some(ip) = old_ro_ip.as_deref() {
                // 旧承载节点仍是新承载节点时不解绑，避免 VIP 抖动
                if Some(ip) != new_ro_ip.as_deref() { unbind_vip_on(&st, ip, &vip_ro).await; }
            }
            // 新承载节点绑定
            if let Some(ip) = new_leader_ip.as_deref() { bind_vip_on(&st, ip, &vip, &mask).await; }
            if let Some(ip) = new_ro_ip.as_deref() { bind_vip_on(&st, ip, &vip_ro, &mask).await; }
            push_cluster_state(st).await;
            let _ = st.push_log("warn", "cluster", format!(
                "手动故障切换：主节点 {} -> {}（term={}）",
                old_leader_ip.clone().unwrap_or_default(), new_leader_ip.clone().unwrap_or_default(), snap.term)).await;
            let _ = st.push_log("warn", "vip", format!(
                "VIP 漂移：读写 VIP {} 承载节点 {} -> {}，只读 VIP {} 承载节点 {} -> {}",
                vip, old_leader_ip.unwrap_or_default(), new_leader_ip.unwrap_or_default(),
                vip_ro, old_ro_ip.unwrap_or_default(), new_ro_ip.unwrap_or_default())).await;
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
            // 幂等：节点已被该 agent 删除（例如上一次多节点移除部分成功后重试）视为成功
            let Some(i) = idx else {
                let cur = c.clone();
                drop(c);
                return Ok(json!(cur));
            };
            let removed = c.nodes[i].clone();
            // 只保护当前真正的主节点；不能用 id=="n1" 或下标判断，多实例/历史 id 会把从节点误判成本节点
            let local_primary = removed.ip == self_ip
                && (removed.is_leader || removed.role == Role::Primary || c.leader_id.as_deref() == Some(removed.id.as_str()));
            if local_primary {
                return Err("不能移除本节点".into());
            }
            c.nodes.remove(i);
            let ip_still_used = c.nodes.iter().any(|n| n.ip == removed.ip);
            let meta = load_meta(st);
            let still_used = !removed.instance_key.is_empty() && c.nodes.iter().any(|n| n.instance_key == removed.instance_key);
            if !meta.cluster_id.is_empty() && !still_used {
                if !removed.instance_key.is_empty() {
                    let _ = crate::registry::release(&removed.instance_key, &meta.cluster_id);
                }
            }
            drop(c);
            persist_nodes(st).await;
            if !ip_still_used {
                match crate::security::remove_pins_for_host(&st.pin_state, &removed.ip) {
                    Ok(n) if n > 0 => tracing::info!("已清理节点 {} 的 {} 条 TLS pin", removed.ip, n),
                    Ok(_) => {}
                    Err(e) => tracing::warn!("清理节点 {} TLS pin 失败: {}", removed.ip, e),
                }
            }
            let _ = st.push_log("warn", "node", format!(
                "移除节点 {}:{}（实例 {}）", removed.ip, node_port(&removed), removed.instance_key)).await;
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
            let url = format!("https://{}:{}/rpc", host, port);
            let client = crate::security::https_client_builder_with_state(
                &st.data_dir,
                st.pin_state.clone(),
                true,
            ).timeout(Duration::from_secs(180)).build().map_err(|e| e.to_string())?;
            let resp = client.post(&url).json(&json!({"method":"cluster.verifySelf","params":{"password":password,"saUser":sa_user,"saPassword":sa_pass,"dbPort":db_port}})).send().await
                .map_err(|_| format!("无法连接节点 {}，请确认对方 ha-agent 在线", ip))?;
            let v: Value = resp.json().await.map_err(|_| format!("无法连接节点 {}，请确认对方 ha-agent 在线", ip))?;
            if let Some(err) = v.get("error") {
                crate::security::discard_pending_pins(&st.pin_state);
                return Err(err.as_str().unwrap_or("verify failed").to_string());
            }
            crate::security::commit_pending_pins(&st.pin_state)?;
            // write back to local node entry
            if let Some(nv) = v.get("node") {
                let resp_port = nv.get("mssql").and_then(|m| m.as_array())
                    .and_then(|a| a.iter().find(|m| m.get("ok").and_then(|o| o.as_bool()) == Some(true)).or_else(|| a.first()))
                    .and_then(|m| m.get("port")).and_then(|p| p.as_u64()).unwrap_or(0) as u16;
                let target_port = if db_port != 0 { db_port } else { resp_port };
                let mut c = st.cluster.write().await;
                if let Some(n) = c.nodes.iter_mut().find(|n| host_only(&n.ip) == host
                    && (target_port == 0 || node_port(n) == target_port || n.instance_key == nv.get("instanceKey").and_then(|x| x.as_str()).unwrap_or(""))) {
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
                write_state_file(&st.data_dir.join("plan.json"), &serde_json::to_string_pretty(&*st.plan.read().await).unwrap_or_default());
            }
            Ok(json!({"ok": true}))
        }
        "backup.files" => Ok(json!(crate::backup::list_files(st).await)),
        "backup.catalog" => Ok(crate::backup::catalog(st).await),
        "backup.download" => {
            let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let port = params.get("port").and_then(|v| v.as_u64()).map(|x| x as u16).filter(|x| *x != 0);
            let db = params.get("db").and_then(|v| v.as_str()).filter(|s| !s.is_empty());
            let offset = params.get("offset").and_then(|v| v.as_u64());
            let len = params.get("len").and_then(|v| v.as_u64());
            crate::backup::download(st, name, port, db, offset, len).await
        }
        "backup.delete" => {
            let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let port = params.get("port").and_then(|v| v.as_u64()).map(|x| x as u16).filter(|x| *x != 0);
            let db = params.get("db").and_then(|v| v.as_str()).filter(|s| !s.is_empty());
            crate::backup::delete_file(st, name, port, db).await
        }
        "backup.run" => {
            let port = params.get("port").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
            let db = params.get("db").and_then(|v| v.as_str()).unwrap_or("");
            let kind = params.get("kind").and_then(|v| v.as_str()).unwrap_or("FULL");
            if port == 0 { return Err("缺少 SQL 实例端口".into()); }
            if !crate::util::valid_db_name(db) { return Err("数据库名非法".into()); }
            crate::backup::run_backup(st, port, db, kind).await
        }
        "backup.push" => crate::backup::backup_push(st, &params).await,
        "backup.cleanup" => {
            let days = params.get("keepDays").and_then(|v| v.as_i64()).unwrap_or(14);
            crate::backup::cleanup(st, days).await
        }
        "restore.chainPlan" => {
            let db = params.get("db").and_then(|v| v.as_str()).unwrap_or("");
            let port = params.get("port").and_then(|v| v.as_u64()).map(|x| x as u16).filter(|x| *x != 0);
            let target = params.get("targetTime").and_then(|v| v.as_str());
            crate::backup::chain_plan(st, db, port, target).await
        }
        "restore.toNewDatabase" => {
            let db = params.get("db").and_then(|v| v.as_str()).unwrap_or("");
            let port = params.get("port").and_then(|v| v.as_u64()).map(|x| x as u16).filter(|x| *x != 0);
            let new_name = params.get("newName").and_then(|v| v.as_str()).unwrap_or("");
            let target = params.get("targetTime").and_then(|v| v.as_str());
            crate::backup::restore_to_new_database(st, db, port, new_name, target).await
        }
        "restore.history" => Ok(crate::backup::restore_history(st).await),
        "maint.list" => Ok(json!({ "plans": crate::maintenance::list(st) })),
        "maint.save" => {
            let Some(pv) = params.get("plan").cloned() else { return Err("缺少维护计划".into()); };
            let plan: crate::maintenance::MaintenancePlan = serde_json::from_value(pv).map_err(|e| format!("维护计划格式错误：{}", e))?;
            let saved = crate::maintenance::local_save(st, plan).await?;
            let c = st.cluster.read().await.clone();
            let mut seen = std::collections::HashSet::new();
            for n in c.nodes.iter().filter(|n| n.ip != local_ip()) {
                if !seen.insert(n.ip.clone()) { continue; }
                rpc_peer_st(st, &n.ip, "maint.applyPlan", json!({"plan": saved})).await;
            }
            Ok(json!({ "ok": true, "plan": saved }))
        }
        "maint.applyPlan" => {
            let Some(pv) = params.get("plan").cloned() else { return Err("缺少维护计划".into()); };
            let plan: crate::maintenance::MaintenancePlan = serde_json::from_value(pv).map_err(|e| format!("维护计划格式错误：{}", e))?;
            let saved = crate::maintenance::local_save(st, plan).await?;
            Ok(json!({ "ok": true, "plan": saved }))
        }
        "maint.delete" => {
            let id = params.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            crate::maintenance::local_delete(st, &id).await?;
            let c = st.cluster.read().await.clone();
            let mut seen = std::collections::HashSet::new();
            for n in c.nodes.iter().filter(|n| n.ip != local_ip()) {
                if !seen.insert(n.ip.clone()) { continue; }
                rpc_peer_st(st, &n.ip, "maint.applyDelete", json!({"id": id})).await;
            }
            Ok(json!({ "ok": true }))
        }
        "maint.applyDelete" => {
            let id = params.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let _ = crate::maintenance::local_delete(st, id).await;
            Ok(json!({ "ok": true }))
        }
        "maint.run" => {
            let id = params.get("id").and_then(|v| v.as_str()).unwrap_or("");
            crate::maintenance::run_plan(st, id, "manual").await
        }
        "maint.history" => Ok(crate::maintenance::history(st).await),
        "logs.read" => {
            let category = params.get("category").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            let level = params.get("level").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            let q = params.get("q").and_then(|v| v.as_str()).unwrap_or("").trim().to_lowercase();
            let from = params.get("from").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            let to = params.get("to").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            let lines: Vec<LogEntry> = {
                let all = st.logs.read().await;
                all.iter().filter(|l| {
                    (category.is_empty() || category == "all" || l.category == category)
                        && (level.is_empty() || level == "all" || l.level == level)
                        && (from.is_empty() || l.time >= from)
                        && (to.is_empty() || l.time <= to)
                        && (q.is_empty() || l.message.to_lowercase().contains(&q) || l.category.to_lowercase().contains(&q))
                }).cloned().collect()
            };
            let mut lines = lines;
            lines.reverse();
            let total = lines.len();
            if params.get("page").is_some() || params.get("pageSize").is_some() {
                let page = params.get("page").and_then(|v| v.as_u64()).unwrap_or(1).max(1) as usize;
                let page_size = params.get("pageSize").or_else(|| params.get("tail")).and_then(|v| v.as_u64()).unwrap_or(50).clamp(1, 200) as usize;
                // 时间倒序：第 1 页即最新的 page_size 条
                let start = (page - 1).saturating_mul(page_size);
                let end = start.saturating_add(page_size).min(total);
                let page_lines = if start < total { lines[start..end].to_vec() } else { Vec::new() };
                Ok(json!({
                    "lines": page_lines, "total": total, "page": page, "pageSize": page_size,
                    "totalPages": (total + page_size - 1) / page_size,
                }))
            } else {
                let n = params.get("tail").or_else(|| params.get("n")).and_then(|v| v.as_u64()).unwrap_or(300).clamp(1, 2000) as usize;
                let end = n.min(total);
                Ok(json!({ "lines": lines[..end].to_vec(), "total": total, "page": 1, "pageSize": n, "totalPages": 1 }))
            }
        }
        "app.update.check" => {
            let proxy = params.get("proxy").and_then(|v| v.as_str()).unwrap_or("");
            let proxy_type = params.get("proxyType").or_else(|| params.get("proxy_type"))
                .and_then(|v| v.as_str()).unwrap_or("prefix");
            crate::update::check_update(proxy, proxy_type).await
        }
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
            let sig = params.get("signature").and_then(|v| v.as_str()).unwrap_or("").to_string();
            crate::update::download_pkg(&st, &url, &name, &sha, size, &sig).await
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
            let signature = params.get("signature").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let updater_signature = params.get("updaterSignature").and_then(|v| v.as_str()).unwrap_or("").to_string();
            crate::update::apply_pkg(&st, &file, &sha, &version, &updater_file, &updater_sha, &signature, &updater_signature).await
        }
        "app.update.read" => Err("已禁用任意文件读取".into()),
        "sync.status" => {
            let port = params.get("dbPort").or_else(|| params.get("port")).and_then(|v| v.as_u64()).map(|x| x as u16).filter(|x| *x != 0);
            let s = crate::sync::current_at(st, port).await;
            Ok(serde_json::to_value(s).unwrap_or(json!({})))
        }
        "sync.set" => {
            let dbs: Option<Vec<String>> = params.get("databases").and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect());
            let db_legacy = params.get("db").and_then(|v| v.as_str()).map(|s| vec![s.to_string()]);
            let log_sec = params.get("logSec").and_then(|v| v.as_u64());
            let log_sec_by_db: Option<HashMap<String, u64>> = params.get("logSecByDb").and_then(|v| v.as_object())
                .map(|o| o.iter().filter_map(|(k, v)| v.as_u64().map(|n| (k.clone(), n))).collect());
            let port = params.get("dbPort").or_else(|| params.get("port")).and_then(|v| v.as_u64()).map(|x| x as u16).filter(|x| *x != 0);
            let chosen = dbs.or(db_legacy);
            if let Some(list) = &chosen {
                if let Some(bad) = list.iter().find(|d| !crate::util::valid_db_name(d)) {
                    return Err(format!("数据库名非法：{}", bad));
                }
            }
            if let Some(m) = &log_sec_by_db {
                if let Some(bad) = m.keys().find(|k| !crate::util::valid_db_name(k)) {
                    return Err(format!("数据库名非法：{}", bad));
                }
            }
            crate::sync::set_config(st, port, chosen, log_sec, log_sec_by_db).await;
            crate::sync::sync_into_cluster(st).await;
            crate::sync::persist(st).await;
            let _ = st.push_log("info", "sync", format!(
                "更新日志同步配置：实例端口 {}，日志间隔 {} 秒",
                port.map(|p| p.to_string()).unwrap_or_else(|| "默认".into()),
                log_sec.filter(|x| *x > 0).unwrap_or(crate::sync::log_sec(st)))).await;
            Ok(json!({"ok": true}))
        }
        "sync.databases" => {
            let port = params.get("dbPort").or_else(|| params.get("port")).and_then(|v| v.as_u64()).map(|x| x as u16).filter(|x| *x != 0)
                .unwrap_or(crate::sync::local_port(st).await);
            let list = crate::sync::user_databases_port(st, port).await?;
            Ok(json!({"databases": list}))
        }
        "sync.start" => {
            let dbs: Option<Vec<String>> = params.get("databases").and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect());
            let db_legacy = params.get("db").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(|s| vec![s.to_string()]);
            let port = params.get("dbPort").or_else(|| params.get("port")).and_then(|v| v.as_u64()).map(|x| x as u16).filter(|x| *x != 0);
            let chosen = dbs.or(db_legacy);
            if let Some(list) = &chosen {
                if let Some(bad) = list.iter().find(|d| !crate::util::valid_db_name(d)) {
                    return Err(format!("数据库名非法：{}", bad));
                }
            }
            let s = crate::sync::start_port(st, chosen, port).await?;
            Ok(serde_json::to_value(s).unwrap_or(json!({})))
        }
        "sync.stop" => {
            let port = params.get("dbPort").or_else(|| params.get("port")).and_then(|v| v.as_u64()).map(|x| x as u16).filter(|x| *x != 0);
            let s = crate::sync::stop_port(st, port).await;
            Ok(serde_json::to_value(s).unwrap_or(json!({})))
        }
        "sync.reseed" => {
            let port = params.get("dbPort").or_else(|| params.get("port")).and_then(|v| v.as_u64()).map(|x| x as u16).filter(|x| *x != 0);
            let s = crate::sync::reseed_port(st, port).await?;
            Ok(serde_json::to_value(s).unwrap_or(json!({})))
        }
        "sync.manifest" => {
            let port = params.get("dbPort").or_else(|| params.get("port")).and_then(|v| v.as_u64()).map(|x| x as u16).filter(|x| *x != 0)
                .unwrap_or(crate::sync::local_port(st).await);
            let db = match params.get("db").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                Some(d) => d.to_string(),
                None => crate::sync::state_for(st, port).await.db,
            };
            if db.is_empty() { return Err("尚未设置同步数据库".into()); }
            if !crate::util::valid_db_name(&db) { return Err("数据库名非法".into()); }
            Ok(crate::sync::manifest(st, &db, port))
        }
        "sync.file" => {
            let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let offset = params.get("offset").and_then(|v| v.as_u64()).unwrap_or(0);
            let len = params.get("len").and_then(|v| v.as_u64()).unwrap_or(512 * 1024).min(2 * 1024 * 1024) as usize;
            let port = params.get("dbPort").or_else(|| params.get("port")).and_then(|v| v.as_u64()).map(|x| x as u16).filter(|x| *x != 0)
                .unwrap_or(crate::sync::local_port(st).await);
            let db = match params.get("db").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                Some(d) => d.to_string(),
                None => crate::sync::state_for(st, port).await.db,
            };
            let valid = name == "full.bak" || name == "undo.bak"
                || ((name.starts_with("full_") && name.ends_with(".bak")) || (name.starts_with("log_") && name.ends_with(".trn")))
                    && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-');
            if !valid || db.is_empty() || !crate::util::valid_db_name(&db) {
                return Err("非法文件名".into());
            }
            let path = crate::sync::file_path(st, port, &db, &name);
            let mut f = std::fs::File::open(&path).map_err(|e| format!("打开 {} 失败：{}", name, e))?;
            let total = f.metadata().map(|m| m.len()).unwrap_or(0);
            f.seek(SeekFrom::Start(offset)).map_err(|e| e.to_string())?;
            let mut buf = vec![0u8; len];
            let n = f.read(&mut buf).map_err(|e| e.to_string())?;
            buf.truncate(n);
            let eof = offset + n as u64 >= total;
            Ok(json!({"data": b64_encode(&buf), "eof": eof, "total": total}))
        }
        "account.list" => {
            let mut list = vec![
                ClusterAccount {
                    account: "ha_sys".into(),
                    databases: vec!["*".into()],
                    permission: "rw".into(),
                    updated_at: String::new(),
                    is_ha_admin: false,
                    built_in: "ha_sys".into(),
                    enabled: true,
                },
                ClusterAccount {
                    account: "ha_admin".into(),
                    databases: vec!["*".into()],
                    permission: "rw".into(),
                    updated_at: String::new(),
                    is_ha_admin: false,
                    built_in: "ha_admin".into(),
                    enabled: true,
                },
            ];
            for a in accounts::load_accounts(st) {
                if !a.account.eq_ignore_ascii_case("ha_sys") && !a.account.eq_ignore_ascii_case("ha_admin") {
                    list.push(a);
                }
            }
            Ok(json!({"accounts": list}))
        }
        "account.apply" => {
            let account = params.get("account").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            let databases: Vec<String> = params.get("databases").and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect()).unwrap_or_default();
            let permission = params.get("permission").and_then(|v| v.as_str()).unwrap_or("ro").to_string();
            let password = params.get("password").and_then(|v| v.as_str()).unwrap_or("").to_string();
            accounts::apply_local(st, &account, &databases, &permission, &password, None).await?;
            let item = ClusterAccount {
                account,
                databases,
                permission,
                updated_at: now_stamp(),
                is_ha_admin: false,
                built_in: String::new(),
                enabled: true,
            };
            accounts::upsert_account(st, &item);
            Ok(json!({"ok": true}))
        }
        "account.create" => {
            let account = params.get("account").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            let databases: Vec<String> = params.get("databases").and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect()).unwrap_or_default();
            let permission = params.get("permission").and_then(|v| v.as_str()).unwrap_or("ro").to_string();
            let password = params.get("password").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if account.is_empty() { return Err("账号不能为空".into()); }
            if account.eq_ignore_ascii_case("ha_sys") || account.eq_ignore_ascii_case("ha_admin") {
                return Err("内置账户不能新增，请使用重置密码".into());
            }
            if password.is_empty() { return Err("密码不能为空".into()); }
            if databases.is_empty() { return Err("请至少选择一个数据库".into()); }
            if permission != "ro" && permission != "rw" { return Err("权限只能是只读或读写".into()); }
            accounts::apply_local(st, &account, &databases, &permission, &password, None).await?;
            let item = ClusterAccount { account: account.clone(), databases: databases.clone(), permission: permission.clone(), updated_at: now_stamp(), is_ha_admin: false, built_in: String::new(), enabled: true };
            accounts::upsert_account(st, &item);
            let _ = st.push_log("info", "account", format!(
                "创建账号 {}：数据库 {}，权限 {}（将同步到集群各节点）",
                account, databases.join(","), permission)).await;
            let c = st.cluster.read().await.clone();
            let mut results = serde_json::Map::new();
            results.insert(local_ip(), json!({"ok": true, "message": ""}));
            for n in c.nodes.iter().filter(|n| n.ip != local_ip()) {
                let r = rpc_node_result(st, &n.ip, "account.apply", json!({
                    "account": account, "databases": databases, "permission": permission, "password": password
                })).await;
                match r {
                    Ok(_) => { results.insert(n.ip.clone(), json!({"ok": true, "message": ""})); }
                    Err(e) => { results.insert(n.ip.clone(), json!({"ok": false, "message": e})); }
                }
            }
            Ok(json!({"ok": true, "results": results}))
        }
        "account.update" => {
            let account = params.get("account").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            let databases: Vec<String> = params.get("databases").and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect()).unwrap_or_default();
            let permission = params.get("permission").and_then(|v| v.as_str()).unwrap_or("ro").to_string();
            let enabled = params.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);
            let password = params.get("password").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if account.is_empty() { return Err("账号不能为空".into()); }
            if databases.is_empty() { return Err("请至少选择一个数据库".into()); }
            if accounts::load_accounts(st).iter().all(|a| !a.account.eq_ignore_ascii_case(&account))
                && (account.eq_ignore_ascii_case("ha_sys") || account.eq_ignore_ascii_case("ha_admin")) {
                return Err("内置账户请使用重置密码".into());
            }
            let existing = accounts::load_accounts(st).into_iter().find(|a| a.account.eq_ignore_ascii_case(&account));
            let old_dbs = existing.as_ref().map(|a| a.databases.clone()).unwrap_or_default();
            let pw_opt = if password.is_empty() { None } else { Some(password.as_str()) };
            accounts::update_local(st, &account, &old_dbs, &databases, &permission, enabled, pw_opt, None).await?;
            let item = ClusterAccount { account: account.clone(), databases: databases.clone(), permission: permission.clone(), updated_at: now_stamp(), is_ha_admin: false, built_in: String::new(), enabled };
            accounts::upsert_account(st, &item);
            let _ = st.push_log("info", "account", format!(
                "修改账号 {}：数据库 {}，权限 {}，状态 {}",
                account, databases.join(","), permission, if enabled { "启用" } else { "禁用" })).await;
            let c = st.cluster.read().await.clone();
            let mut results = serde_json::Map::new();
            results.insert(local_ip(), json!({"ok": true, "message": ""}));
            for n in c.nodes.iter().filter(|n| n.ip != local_ip()) {
                let r = rpc_node_result(st, &n.ip, "account.applyUpdate", json!({
                    "account": account, "oldDatabases": old_dbs, "databases": databases,
                    "permission": permission, "enabled": enabled, "password": password
                })).await;
                match r {
                    Ok(_) => { results.insert(n.ip.clone(), json!({"ok": true, "message": ""})); }
                    Err(e) => { results.insert(n.ip.clone(), json!({"ok": false, "message": e})); }
                }
            }
            Ok(json!({"ok": true, "results": results}))
        }
        "account.delete" => {
            let account = params.get("account").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            if account.is_empty() { return Err("账号不能为空".into()); }
            if account.eq_ignore_ascii_case("ha_sys") || account.eq_ignore_ascii_case("ha_admin") {
                return Err("内置账户不能删除".into());
            }
            let existing = accounts::load_accounts(st).into_iter().find(|a| a.account.eq_ignore_ascii_case(&account));
            let databases = existing.as_ref().map(|a| a.databases.clone()).unwrap_or_default();
            accounts::delete_local(st, &account, &databases, None).await?;
            accounts::remove_account(st, &account);
            let c = st.cluster.read().await.clone();
            let mut results = serde_json::Map::new();
            results.insert(local_ip(), json!({"ok": true, "message": ""}));
            let mut seen = std::collections::HashSet::new();
            for n in c.nodes.iter().filter(|n| n.ip != local_ip()) {
                if !seen.insert(n.ip.clone()) { continue; }
                let r = rpc_node_result(st, &n.ip, "account.applyDelete", json!({
                    "account": account, "databases": databases
                })).await;
                match r {
                    Ok(_) => { results.insert(n.ip.clone(), json!({"ok": true, "message": ""})); }
                    Err(e) => { results.insert(n.ip.clone(), json!({"ok": false, "message": e})); }
                }
            }
            let ok_n = results.values().filter(|v| v.get("ok").and_then(|x| x.as_bool()) == Some(true)).count();
            let fail_n = results.len().saturating_sub(ok_n);
            let _ = st.push_log(if fail_n > 0 { "warn" } else { "info" }, "account", format!(
                "删除账号 {}：节点成功 {}，失败 {}", account, ok_n, fail_n)).await;
            Ok(json!({"ok": true, "results": results}))
        }
        "account.applyDelete" => {
            let account = params.get("account").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            let databases: Vec<String> = params.get("databases").and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect()).unwrap_or_default();
            if account.is_empty() { return Err("账号不能为空".into()); }
            accounts::delete_local(st, &account, &databases, None).await?;
            accounts::remove_account(st, &account);
            Ok(json!({"ok": true}))
        }
        "account.applyUpdate" => {
            let account = params.get("account").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            let old_dbs: Vec<String> = params.get("oldDatabases").and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect()).unwrap_or_default();
            let databases: Vec<String> = params.get("databases").and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect()).unwrap_or_default();
            let permission = params.get("permission").and_then(|v| v.as_str()).unwrap_or("ro").to_string();
            let enabled = params.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);
            let password = params.get("password").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let pw_opt = if password.is_empty() { None } else { Some(password.as_str()) };
            accounts::update_local(st, &account, &old_dbs, &databases, &permission, enabled, pw_opt, None).await?;
            let item = ClusterAccount { account, databases, permission, updated_at: now_stamp(), is_ha_admin: false, built_in: String::new(), enabled };
            accounts::upsert_account(st, &item);
            Ok(json!({"ok": true}))
        }
        "account.resetPassword" => {
            let account = params.get("account").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            let password = params.get("password").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let dbs_param: Option<Vec<String>> = params.get("databases").and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect());
            let perm_param = params.get("permission").and_then(|v| v.as_str()).map(|s| s.to_string());
            if account.is_empty() { return Err("账号不能为空".into()); }
            if password.is_empty() { return Err("密码不能为空".into()); }
            if account.eq_ignore_ascii_case("ha_sys") || account.eq_ignore_ascii_case("ha_admin") {
                return Err("内置账户请使用专用重置入口".into());
            }
            let existing = accounts::load_accounts(st).into_iter().find(|a| a.account.eq_ignore_ascii_case(&account));
            let was_enabled = existing.as_ref().map(|a| a.enabled).unwrap_or(true);
            let databases = dbs_param.or_else(|| existing.as_ref().map(|a| a.databases.clone())).unwrap_or_default();
            let permission = perm_param.or_else(|| existing.as_ref().map(|a| a.permission.clone())).unwrap_or_else(|| "ro".into());
            if databases.is_empty() { return Err("请至少选择一个数据库".into()); }
            accounts::apply_local(st, &account, &databases, &permission, &password, None).await?;
            let item = ClusterAccount { account: account.clone(), databases: databases.clone(), permission: permission.clone(), updated_at: now_stamp(), is_ha_admin: false, built_in: String::new(), enabled: was_enabled };
            accounts::upsert_account(st, &item);
            let _ = st.push_log("info", "account", format!("重置账号 {} 密码（将同步到集群各节点）", account)).await;
            let c = st.cluster.read().await.clone();
            let mut results = serde_json::Map::new();
            results.insert(local_ip(), json!({"ok": true, "message": ""}));
            for n in c.nodes.iter().filter(|n| n.ip != local_ip()) {
                let r = rpc_node_result(st, &n.ip, "account.apply", json!({
                    "account": account, "databases": databases, "permission": permission, "password": password
                })).await;
                match r {
                    Ok(_) => { results.insert(n.ip.clone(), json!({"ok": true, "message": ""})); }
                    Err(e) => { results.insert(n.ip.clone(), json!({"ok": false, "message": e})); }
                }
            }
            Ok(json!({"ok": true, "results": results}))
        }
        "account.viewPassword" => {
            let account = params.get("account").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            if !account.eq_ignore_ascii_case("ha_admin") {
                return Err("仅内置管理账户 ha_admin 支持查看密码".into());
            }
            let meta = load_meta(st);
            let pw = {
                let cur = st.ha_admin_pw.read().await.clone();
                if !cur.is_empty() { cur } else { crate::util::decrypt_secret_compat(&meta.ha_admin_enc, &st.local_key, &meta.password_hash) }
            };
            if pw.is_empty() { return Err("管理账户密码尚未初始化".into()); }
            Ok(json!({"account": "ha_admin", "password": pw}))
        }
        "account.resetAdminPassword" => {
            let meta = load_meta(st);
            if meta.cluster_id.is_empty() { return Err("尚未加入集群".into()); }
            let input = params.get("password").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if input.is_empty() { return Err("密码不能为空".into()); }
            let new_pw = input;
            let enc = crate::util::encrypt_secret(&new_pw, &st.local_key);
            let mut results = serde_json::Map::new();
            match accounts::reset_login_local(st, "ha_admin", &new_pw, None).await {
                Ok(_) => {
                    *st.ha_admin_pw.write().await = new_pw.clone();
                    let mut m = load_meta(st);
                    m.ha_admin_enc = enc.clone();
                    save_meta(st, &m);
                    results.insert(local_ip(), json!({"ok": true, "message": ""}));
                }
                Err(e) => { results.insert(local_ip(), json!({"ok": false, "message": e})); }
            }
            let c = st.cluster.read().await.clone();
            for n in c.nodes.iter().filter(|n| n.ip != local_ip()) {
                let r = rpc_node_result(st, &n.ip, "cluster.applyAdminPassword", json!({
                    "password": new_pw, "adminEnc": enc, "passwordHash": meta.password_hash
                })).await;
                match r {
                    Ok(_) => { results.insert(n.ip.clone(), json!({"ok": true, "message": ""})); }
                    Err(e) => { results.insert(n.ip.clone(), json!({"ok": false, "message": e})); }
                }
            }
            Ok(json!({"ok": true, "results": results}))
        }
        "cluster.applyAdminPassword" => {
            let pw = params.get("password").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let enc = params.get("adminEnc").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if pw.is_empty() && enc.is_empty() { return Err("缺少凭据".into()); }
            let mut m = load_meta(st);
            if let Some(h) = params.get("passwordHash").and_then(|v| v.as_str()) { if !h.is_empty() { m.password_hash = h.to_string(); } }
            let use_pw = if !pw.is_empty() { pw } else { crate::util::decrypt_secret_compat(&enc, &st.local_key, &m.password_hash) };
            if use_pw.is_empty() { return Err("凭据解密失败".into()); }
            accounts::reset_login_local(st, "ha_admin", &use_pw, None).await?;
            *st.ha_admin_pw.write().await = use_pw.clone();
            m.ha_admin_enc = crate::util::encrypt_secret(&use_pw, &st.local_key);
            save_meta(st, &m);
            Ok(json!({"ok": true}))
        }
        "account.resetHaSys" => {
            let meta = load_meta(st);
            if meta.cluster_id.is_empty() { return Err("尚未加入集群".into()); }
            let new_pw = crate::util::random_password(24);
            let enc = crate::util::encrypt_secret(&new_pw, &st.local_key);
            let mut results = serde_json::Map::new();
            match accounts::reset_login_local(st, "ha_sys", &new_pw, None).await {
                Ok(_) => {
                    *st.ha_sys.write().await = new_pw.clone();
                    let mut m = load_meta(st);
                    m.ha_sys_enc = enc.clone();
                    save_meta(st, &m);
                    results.insert(local_ip(), json!({"ok": true, "message": ""}));
                }
                Err(e) => { results.insert(local_ip(), json!({"ok": false, "message": e})); }
            }
            let c = st.cluster.read().await.clone();
            for n in c.nodes.iter().filter(|n| n.ip != local_ip()) {
                let r = rpc_node_result(st, &n.ip, "cluster.applyHaSys", json!({
                    "password": new_pw, "haSysEnc": enc, "passwordHash": meta.password_hash
                })).await;
                match r {
                    Ok(_) => { results.insert(n.ip.clone(), json!({"ok": true, "message": ""})); }
                    Err(e) => { results.insert(n.ip.clone(), json!({"ok": false, "message": e})); }
                }
            }
            Ok(json!({"ok": true, "results": results}))
        }
        "cluster.applyHaSys" => {
            let pw = params.get("password").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let enc = params.get("haSysEnc").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if pw.is_empty() && enc.is_empty() { return Err("缺少凭据".into()); }
            let mut m = load_meta(st);
            if let Some(h) = params.get("passwordHash").and_then(|v| v.as_str()) { if !h.is_empty() { m.password_hash = h.to_string(); } }
            let use_pw = if !pw.is_empty() { pw } else { crate::util::decrypt_secret_compat(&enc, &st.local_key, &m.password_hash) };
            if use_pw.is_empty() { return Err("凭据解密失败".into()); }
            accounts::reset_login_local(st, "ha_sys", &use_pw, None).await?;
            *st.ha_sys.write().await = use_pw.clone();
            m.ha_sys_enc = crate::util::encrypt_secret(&use_pw, &st.local_key);
            save_meta(st, &m);
            Ok(json!({"ok": true}))
        }
        _ => Err(format!("unknown method: {}", method)),
    }
}


#[cfg(test)]
mod quorum_tests {
    use super::*;

    fn node(ip: &str, online: bool) -> HaNode {
        HaNode { ip: ip.into(), online, ..Default::default() }
    }

    #[test]
    fn local_ip_cache_refresh_only_changes_on_new_usable_ip() {
        let mut cache = Some("192.168.23.128".to_string());
        assert_eq!(refresh_cache(&mut cache, "127.0.0.1"), None);
        assert_eq!(cache.as_deref(), Some("192.168.23.128"));
        assert_eq!(refresh_cache(&mut cache, "192.168.23.128"), None);
        assert_eq!(refresh_cache(&mut cache, "192.168.18.213").as_deref(), Some("192.168.18.213"));
        assert_eq!(cache.as_deref(), Some("192.168.18.213"));
    }

    #[test]
    fn quorum_needs_majority() {
        let nodes = vec![node("10.0.0.1", true), node("10.0.0.2", true), node("10.0.0.3", true)];
        assert_eq!(quorum_size(&nodes), 2);
        let mut reach = HashSet::new();
        reach.insert("10.0.0.1".to_string());
        assert!(!has_quorum(&nodes, &reach));
        reach.insert("10.0.0.2".to_string());
        assert!(has_quorum(&nodes, &reach));
    }

    #[test]
    fn only_lowest_reachable_candidate_promotes() {
        let nodes = vec![node("10.0.0.1", false), node("10.0.0.2", true), node("10.0.0.3", true)];
        let mut reach = HashSet::new();
        reach.extend(["10.0.0.2".to_string(), "10.0.0.3".to_string()]);
        assert!(should_promote(&nodes, "10.0.0.2", &reach, "10.0.0.1", true, true));
        assert!(!should_promote(&nodes, "10.0.0.3", &reach, "10.0.0.1", true, true));
        // 失去多数派时不能升主
        let mut minority = HashSet::new();
        minority.insert("10.0.0.3".to_string());
        assert!(!should_promote(&nodes, "10.0.0.3", &minority, "10.0.0.1", true, true));
    }
}
