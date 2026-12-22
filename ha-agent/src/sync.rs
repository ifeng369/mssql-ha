//! 数据同步（日志传送，多库）：主节点定期对每个库 BACKUP LOG，从节点拉取并按顺序 RESTORE WITH STANDBY。
//! 每个库独立备份链、独立延迟/错误，互不影响；凭据使用集群通信账号 ha_admin（加密存储，不落明文）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use serde_json::{json, Value};

use crate::model::{SyncItem, SyncState};
use crate::rpc::{load_meta, local_ip, save_meta, AppState};

const CHANNEL: &str = "logship";
const CHUNK: u64 = 512 * 1024;
/// 同步滞后告警阈值（秒）
const LAG_WARN_SEC: u64 = 60;
/// 空闲时自适应间隔上限（秒）：无写入时每小时一次日志同步
const IDLE_MAX_INTERVAL: u64 = 3600;
/// 日志增长探针轮询间隔（毫秒）
const PROBE_EVERY_MS: u128 = 2000;
/// 判定「日志增长」的最小增量（MB，约 0.2KB）
const PROBE_EPS_MB: f64 = 0.0002;

/// 每库日志传送内存态：当前生效的备份间隔、最小空备份体积（用于识别空备份）、
/// 日志增长探针基线/采样时间、滞后告警是否已发
#[derive(Clone, Default)]
struct LogTrack {
    interval: u64,
    /// 历史上观察到的最小日志备份体积：等于空备份基线；备份体积超过它即说明库上有实际写入
    min_size: u64,
    /// 上次探针读到的「自上次日志备份以来的日志量(MB)」
    probe_val: Option<f64>,
    probe_at_ms: u128,
    lagged: bool,
    /// 最近一次已写入运行日志的同步错误（与持久化 last_error 解耦）
    logged_error: String,
}

static LOG_TRACK: std::sync::OnceLock<std::sync::Mutex<HashMap<(u16, String), LogTrack>>> = std::sync::OnceLock::new();
/// 每库一条指向目标库的保活连接：防止 AUTO_CLOSE 库在空闲期关闭，导致 DMV 探针取不到行
static PROBE_KEEP: std::sync::OnceLock<tokio::sync::Mutex<HashMap<(u16, String), crate::mssql::DbConn>>> = std::sync::OnceLock::new();

fn probe_keep() -> &'static tokio::sync::Mutex<HashMap<(u16, String), crate::mssql::DbConn>> {
    PROBE_KEEP.get_or_init(|| tokio::sync::Mutex::new(HashMap::new()))
}

fn log_track() -> &'static std::sync::Mutex<HashMap<(u16, String), LogTrack>> {
    LOG_TRACK.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn log_track_get(port: u16, db: &str) -> Option<LogTrack> {
    log_track().lock().ok().and_then(|m| m.get(&(port, db.to_string())).cloned())
}

fn log_track_update(port: u16, db: &str, f: impl FnOnce(&mut LogTrack)) {
    if let Ok(mut m) = log_track().lock() {
        f(m.entry((port, db.to_string())).or_default());
    }
}

fn reset_track_port(port: u16) {
    if let Ok(mut m) = log_track().lock() {
        m.retain(|(p, _), _| *p != port);
    }
}

fn should_log_error(port: u16, db: &str, e: &str) -> bool {
    let mut log = false;
    log_track_update(port, db, |t| {
        if t.logged_error != e {
            t.logged_error = e.to_string();
            log = true;
        }
    });
    log
}

fn clear_logged_error(port: u16, db: &str) {
    log_track_update(port, db, |t| t.logged_error.clear());
}

fn now() -> i64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn now_ms() -> u128 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)
}

fn q(s: &str) -> String { s.replace('\'', "''") }
fn ident(s: &str) -> String { format!("[{}]", s.replace(']', "]]")) }
fn safe_name(s: &str) -> String {
    let v: String = s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect();
    if v.is_empty() { "db".into() } else { v }
}
fn valid_file(name: &str) -> bool {
    if name == "full.bak" || name == "undo.bak" { return true; }
    let ok_full = name.starts_with("full_") && name.ends_with(".bak");
    let ok_log = name.starts_with("log_") && name.ends_with(".trn");
    (ok_full || ok_log) && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-')
}

/// 本机默认 SQL 端口：优先 MSSQL_PORT，其次本机登记的默认实例 1433，最后最小端口。
/// 多实例同 IP 时不能按节点数组首项取端口，否则会误操作非默认实例。
pub async fn local_port(st: &AppState) -> u16 {
    if let Some(p) = std::env::var("MSSQL_PORT").ok().and_then(|s| s.parse::<u16>().ok()) {
        if p != 0 { return p; }
    }
    let ip = local_ip();
    let c = st.cluster.read().await;
    let mut ports: Vec<u16> = c.nodes.iter().filter(|n| n.ip == ip).map(node_db_port).filter(|p| *p != 0).collect();
    ports.sort_unstable();
    ports.dedup();
    if ports.contains(&1433) { 1433 } else { ports.first().copied().unwrap_or(1433) }
}

fn node_db_port(n: &crate::model::HaNode) -> u16 {
    n.mssql.iter().find(|x| x.ok).or_else(|| n.mssql.first()).map(|x| x.port).unwrap_or(0)
}

/// 本机已加入集群的全部 SQL 实例端口（同一 agent 多实例）
pub(crate) async fn local_ports(st: &AppState) -> Vec<u16> {
    let ip = local_ip();
    let c = st.cluster.read().await;
    let mut seen = std::collections::HashSet::new();
    let mut v: Vec<u16> = c.nodes.iter()
        .filter(|n| n.ip == ip && (n.agent_port == 0 || n.agent_port == st.port))
        .map(node_db_port)
        .filter(|p| *p != 0 && seen.insert(*p))
        .collect();
    if v.is_empty() { v.push(std::env::var("MSSQL_PORT").ok().and_then(|s| s.parse().ok()).unwrap_or(1433)); }
    v
}

pub(crate) fn sync_dir(st: &AppState, port: u16, db: &str) -> PathBuf {
    st.data_dir.join("sync").join(format!("p{}", port)).join(db)
}

/// 取某实例端口的同步状态（未初始化时回落全局默认状态）
pub async fn state_for(st: &Arc<AppState>, port: u16) -> SyncState {
    let map = st.sync_ports.read().await;
    if let Some(s) = map.get(&port) { return s.clone(); }
    // 多实例（已有按端口状态）时，未知端口不能用其他实例的 legacy 状态，否则延迟/同步状态串实例
    if !map.is_empty() { return SyncState::default(); }
    drop(map);
    st.sync.read().await.clone()
}

async fn mutate<F: FnOnce(&mut SyncState)>(st: &Arc<AppState>, port: u16, f: F) {
    let base = {
        let m = st.sync_ports.read().await;
        match m.get(&port) { Some(s) => Some(s.clone()), None => None }
    };
    let mut s = match base { Some(s) => s, None => st.sync.read().await.clone() };
    f(&mut s);
    st.sync_ports.write().await.insert(port, s);
}

async fn put_state(st: &Arc<AppState>, port: u16, s: SyncState) {
    st.sync_ports.write().await.insert(port, s);
}

pub(crate) async fn leader_for_port(st: &Arc<AppState>, port: u16) -> bool {
    let c = st.cluster.read().await;
    let ip = local_ip();
    match c.leader_id.as_ref() {
        Some(lid) => c.nodes.iter().any(|n| &n.id == lid && n.ip == ip && node_db_port(n) == port),
        None => c.nodes.iter().any(|n| n.ip == ip && node_db_port(n) == port && n.is_leader),
    }
}

/// 集群通信账号凭据执行 SQL；失败依次回落管理账户 ha_admin、SA 环境变量
pub(crate) async fn sql(st: &Arc<AppState>, port: u16, stmt: &str) -> Result<String, String> {
    let sys_pw = st.ha_sys.read().await.clone();
    let admin_pw = st.ha_admin_pw.read().await.clone();
    let mut last = String::new();
    if !sys_pw.is_empty() {
        match crate::mssql::sql_exec(port, "ha_sys", &sys_pw, stmt).await {
            Ok(o) => return Ok(o),
            Err(e) => last = e,
        }
    }
    if !admin_pw.is_empty() {
        match crate::mssql::sql_exec(port, "ha_admin", &admin_pw, stmt).await {
            Ok(o) => return Ok(o),
            Err(e) => last = e,
        }
    }
    if let Some(sa) = crate::mssql::sa_password(port).await {
        match crate::mssql::sql_exec(port, "sa", &sa, stmt).await {
            Ok(o) => return Ok(o),
            Err(e) => last = e,
        }
    }
    if let Ok(o) = crate::mssql::sql_exec_windows_auth(port, stmt).await { return Ok(o); }
    Err(if last.is_empty() { "缺少数据库凭据（ha_sys 未初始化）".into() } else { last })
}

pub(crate) async fn sql_sep(st: &Arc<AppState>, port: u16, stmt: &str, sep: &str) -> Result<String, String> {
    let sys_pw = st.ha_sys.read().await.clone();
    let admin_pw = st.ha_admin_pw.read().await.clone();
    let mut last = String::new();
    if !sys_pw.is_empty() {
        match crate::mssql::sql_exec_sep(port, "ha_sys", &sys_pw, stmt, sep).await {
            Ok(o) => return Ok(o),
            Err(e) => last = e,
        }
    }
    if !admin_pw.is_empty() {
        match crate::mssql::sql_exec_sep(port, "ha_admin", &admin_pw, stmt, sep).await {
            Ok(o) => return Ok(o),
            Err(e) => last = e,
        }
    }
    if let Some(sa) = crate::mssql::sa_password(port).await {
        match crate::mssql::sql_exec_sep(port, "sa", &sa, stmt, sep).await {
            Ok(o) => return Ok(o),
            Err(e) => last = e,
        }
    }
    Err(if last.is_empty() { "缺少数据库凭据（ha_sys 未初始化）".into() } else { last })
}

/// 用户数据库列表（排除系统库和离线库）
pub async fn user_databases_port(st: &Arc<AppState>, port: u16) -> Result<Vec<String>, String> {
    let out = sql_sep(st, port, "SET NOCOUNT ON; SELECT name FROM sys.databases WHERE database_id > 4 AND state = 0 ORDER BY name;", "").await?;
    Ok(out.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect())
}

/// 备份文件的两套路径：宿主机（供 RPC 下载/拷贝）与 SQL 能看到的路径（容器内或本机）
pub(crate) struct Paths { pub(crate) host: PathBuf, pub(crate) sql: String, pub(crate) container: bool }

pub(crate) async fn paths(st: &Arc<AppState>, port: u16, db: &str, name: &str) -> Result<Paths, String> {
    if !crate::util::valid_db_name(db) {
        return Err("数据库名称非法".into());
    }
    if !crate::util::valid_update_name(name) {
        return Err("同步文件名非法".into());
    }
    let dir = sync_dir(st, port, db);
    let _ = std::fs::create_dir_all(&dir);
    let sub = format!("hasync/p{}/{}", port, db);
    if crate::mssql::container_for_port(port).await.is_some() {
        let inner = format!("/var/opt/mssql/{}", sub);
        static CONTAINER_DIRS: std::sync::OnceLock<tokio::sync::Mutex<std::collections::HashSet<String>>> = std::sync::OnceLock::new();
        let dirs = CONTAINER_DIRS.get_or_init(|| tokio::sync::Mutex::new(std::collections::HashSet::new()));
        let mut guard = dirs.lock().await;
        let key = format!("{}|{}", port, db);
        if !guard.contains(&key) {
            crate::mssql::container_shell(port, &format!("mkdir -p {}", inner)).await?;
            guard.insert(key);
        }
        drop(guard);
        Ok(Paths { host: dir.join(name), sql: format!("{}/{}", inner, name), container: true })
    } else {
        let base = sql_sep(st, port, "SET NOCOUNT ON; SELECT CONVERT(nvarchar(4000), SERVERPROPERTY('InstanceDefaultBackupPath'));", "")
            .await.ok()
            .map(|s| s.lines().last().unwrap_or("").trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| dir.display().to_string());
        #[cfg(unix)]
        let mut linux_owner_base: Option<PathBuf> = None;
        let sql_path = if base.starts_with('/') {
            // Linux 容器内的 Unix 路径不能被 Windows PathBuf 拼成反斜杠
            #[cfg(unix)]
            { linux_owner_base = Some(PathBuf::from(base.trim_end_matches('/'))); }
            PathBuf::from(format!("{}/hasync/p{}/{}/{}", base.trim_end_matches('/'), port, db, name))
        } else if base == dir.display().to_string() {
            // SQL 查询失败回落宿主目录时，不再重复追加 hasync/p{port}/{db}
            dir.join(name)
        } else {
            PathBuf::from(&base).join("hasync").join(format!("p{}", port)).join(db).join(name)
        };
        if let Some(p) = sql_path.parent() {
            std::fs::create_dir_all(p).map_err(|e| format!("创建 SQL 备份目录失败：{}", e))?;
            // Linux 原生 SQL Server 以 mssql 用户运行，agent 以 root 创建的 hasync 目录若保持
            // root:root 755，RESTORE LOG ... WITH STANDBY 写 undo_*.bak 会报 Access denied (5)。
            // 目录归属对齐到实例默认备份目录的属主，保证 SQL 能写 undo 文件。
            #[cfg(unix)]
            if let Some(owner) = linux_owner_base.as_deref() {
                if let Ok(meta) = std::fs::metadata(owner) {
                    use std::os::unix::ffi::OsStrExt;
                    use std::os::unix::fs::MetadataExt;
                    if let Ok(cpath) = std::ffi::CString::new(p.as_os_str().as_bytes()) {
                        unsafe { libc::chown(cpath.as_ptr(), meta.uid(), meta.gid()); }
                    }
                }
            }
        }
        Ok(Paths { host: dir.join(name), sql: sql_path.display().to_string(), container: false })
    }
}

fn copy_native(from: &Path, to: &Path) -> Result<(), String> {
    if let Some(d) = to.parent() { let _ = std::fs::create_dir_all(d); }
    std::fs::copy(from, to).map(|_| ()).map_err(|e| format!("复制备份文件失败：{}", e))
}

/// 备份完成后把 SQL 写出的文件同步到控制端可下载目录（原生模式做文件复制，容器模式 cp 出来）
pub(crate) async fn publish_to_host(port: u16, p: &Paths) -> Result<(), String> {
    if p.container {
        crate::mssql::container_copy_out(port, &p.sql, &p.host).await
    } else {
        copy_native(Path::new(&p.sql), &p.host)
    }
}

/// 从节点开始还原前把下载到宿主机目录的文件送到 SQL 能读取的位置
pub(crate) async fn publish_to_sql(port: u16, p: &Paths) -> Result<(), String> {
    if p.container {
        crate::mssql::container_copy_in(port, &p.host, &p.sql).await
    } else {
        copy_native(&p.host, Path::new(&p.sql))
    }
}

fn item_of(s: &SyncState, db: &str) -> SyncItem {
    s.items.iter().find(|i| i.db == db).cloned().unwrap_or_else(|| SyncItem { db: db.to_string(), ..Default::default() })
}

fn update_item<F: FnOnce(&mut SyncItem)>(s: &mut SyncState, db: &str, f: F) {
    if !s.items.iter().any(|i| i.db == db) {
        s.items.push(SyncItem { db: db.to_string(), ..Default::default() });
    }
    if let Some(it) = s.items.iter_mut().find(|i| i.db == db) { f(it); }
}

async fn refresh_state(st: &Arc<AppState>) {
    let snap = current_at(st, None).await;
    let ports: Vec<(u16, SyncState)> = {
        let m = st.sync_ports.read().await;
        m.iter().map(|(p, s)| (*p, s.clone())).collect()
    };
    let mut c = st.cluster.write().await;
    c.sync = snap;
    for (p, mut s) in ports {
        s.channel = CHANNEL.into();
        let state_label = if !s.running {
            "off".to_string()
        } else if !s.last_error.is_empty() {
            "error".to_string()
        } else if s.is_primary {
            "primary".to_string()
        } else if s.initialized {
            "syncing".to_string()
        } else {
            "init".to_string()
        };
        let me = local_ip();
        for n in c.nodes.iter_mut().filter(|n| n.ip == me && node_db_port(n) == p) {
            n.sync_db = if s.databases.is_empty() { s.db.clone() } else { s.databases.join(",") };
            n.sync_channel = s.channel.clone();
            n.sync_lag_sec = s.lag_sec;
            n.sync_state = state_label.clone();
        }
    }
}

pub async fn persist(st: &Arc<AppState>) {
    let def = current_at(st, None).await;
    if let Err(e) = crate::util::write_atomic(&st.data_dir.join("sync.json"), serde_json::to_string_pretty(&def).unwrap_or_default().as_bytes()) {
        tracing::error!("persist sync.json failed: {}", e);
    }
    let map: HashMap<u16, SyncState> = st.sync_ports.read().await.clone();
    for (port, s) in map {
        let path = st.data_dir.join(format!("sync-{}.json", port));
        if let Err(e) = crate::util::write_atomic(&path, serde_json::to_string_pretty(&s).unwrap_or_default().as_bytes()) {
            tracing::error!("persist {} failed: {}", path.display(), e);
        }
    }
}

pub async fn init_port_state(st: &Arc<AppState>, port: u16, dbs: Vec<String>) {
    let mut s = SyncState::default();
    s.db = dbs.first().cloned().unwrap_or_default();
    s.databases = dbs.clone();
    s.channel = CHANNEL.into();
    s.running = !dbs.is_empty();
    s.is_primary = false;
    s.items = dbs.iter().map(|d| SyncItem { db: d.clone(), ..Default::default() }).collect();
    put_state(st, port, s).await;
}

pub async fn sync_into_cluster(st: &Arc<AppState>) {
    refresh_state(st).await;
}

pub async fn current(st: &Arc<AppState>) -> SyncState {
    current_at(st, None).await
}

pub async fn current_at(st: &Arc<AppState>, port: Option<u16>) -> SyncState {
    let port = match port { Some(p) if p != 0 => p, _ => local_port(st).await };
    let mut s = state_for(st, port).await;
    s.channel = CHANNEL.into();
    if s.databases.is_empty() && !s.db.is_empty() {
        s.databases = s.db.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect();
    }
    if s.db.is_empty() { s.db = s.databases.first().cloned().unwrap_or_default(); }
    // 每库实时延迟：正常追平时滞后由 wait_apply_all 按「应用到的日志年龄」给出，不再随时间虚增；
    // 只有同步异常（拿不到主节点日志）时才按停摆时长累加，让告警能反映真实落后
    for it in s.items.iter_mut() {
        if s.running && !s.is_primary && it.initialized && it.last_restore_at > 0 && !it.last_error.is_empty() {
            let idle = (now() - it.last_restore_at).max(0) as u64;
            it.lag_sec = it.lag_at_restore.saturating_add(idle);
        }
    }
    let meta = load_meta(st);
    s.log_sec = if meta.log_sec == 0 { 5 } else { meta.log_sec.clamp(1, 300) };
    s.log_sec_by_db = meta.log_sec_by_db.clone();
    s.lag_sec = s.items.iter().map(|i| i.lag_sec).max().unwrap_or(0);
    s.initialized = !s.databases.is_empty() && s.databases.iter().all(|d| s.items.iter().any(|i| i.db == *d && i.initialized));
    s.last_error = s.items.iter().map(|i| i.last_error.clone()).filter(|e| !e.is_empty()).collect::<Vec<_>>().join(" ; ");
    if let Some(first) = s.items.first() {
        s.seq = first.seq;
        s.full_file = first.full_file.clone();
        s.last_file = first.last_file.clone();
        s.last_restore_at = s.items.iter().map(|i| i.last_restore_at).max().unwrap_or(0);
        s.last_backup_at = s.items.iter().map(|i| i.last_backup_at).max().unwrap_or(0);
        s.lag_at_restore = first.lag_at_restore;
    }
    s
}

pub async fn start_port(st: &Arc<AppState>, dbs: Option<Vec<String>>, port: Option<u16>) -> Result<SyncState, String> {
    let port = match port { Some(p) if p != 0 => p, _ => local_port(st).await };
    reset_track_port(port);
    let mut meta = load_meta(st);
    let mut want: Vec<String> = dbs.unwrap_or_default().into_iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    if want.is_empty() {
        let cur = state_for(st, port).await;
        want = cur.databases.into_iter().filter(|s| !s.trim().is_empty()).collect();
    }
    if want.is_empty() {
        want = meta.sync_dbs.clone().into_iter().filter(|s| !s.trim().is_empty()).collect();
    }
    if want.is_empty() && !meta.sync_db.trim().is_empty() {
        want = vec![meta.sync_db.trim().to_string()];
    }
    if want.is_empty() {
        want = user_databases_port(st, port).await?;
    }
    if want.is_empty() { return Err("没有可同步的用户数据库（可先建库或指定库名）".into()); }
    if want.iter().any(|d| !crate::util::valid_db_name(d)) { return Err("数据库名称非法".into()); }
    if meta.log_sec == 0 { meta.log_sec = 5; }
    if meta.sync_dbs.is_empty() {
        meta.sync_dbs = want.clone();
        meta.sync_db = want.first().cloned().unwrap_or_default();
        save_meta(st, &meta);
    }

    let leader_is_self = leader_for_port(st, port).await;
    {
        let mut s = state_for(st, port).await;
        s.db = want.first().cloned().unwrap_or_default();
        s.databases = want.clone();
        s.channel = CHANNEL.into();
        s.running = true;
        s.is_primary = leader_is_self;
        s.items.retain(|i| want.contains(&i.db));
        for db in &want {
            if !s.items.iter().any(|i| &i.db == db) {
                s.items.push(SyncItem { db: db.clone(), ..Default::default() });
            }
        }
        put_state(st, port, s).await;
    }
    let _ = st.push_log("info", "sync", format!(
        "启动日志同步：实例端口 {}，数据库 {}，角色 {}，日志间隔 {} 秒",
        port, want.join(","), if leader_is_self { "主库" } else { "只读副库" }, meta.log_sec)).await;

    if leader_is_self {
        for db in &want {
            let r: Result<(), String> = async {
                sql(st, port, &format!("ALTER DATABASE {} SET RECOVERY FULL;", ident(db))).await?;
                let full_name = format!("full_{}.bak", now_ms());
                let p = paths(st, port, db, &full_name).await?;
                sql(st, port, &format!("BACKUP DATABASE {} TO DISK = N'{}' WITH INIT, CHECKSUM;", ident(db), q(&p.sql))).await?;
                publish_to_host(port, &p).await?;
                clean_old_files(st, port, db, Some(&full_name), 0);
                remove_all_logs(st, port, db).await;
                mutate(st, port, |s| update_item(s, db, |it| {
                    it.last_backup_at = now();
                    it.seq = 0;
                    it.full_file = full_name.clone();
                    it.initialized = true;
                    it.last_error.clear();
                    it.last_restore_at = 0;
                    it.lag_sec = 0;
                })).await;
                let _ = st.push_log("info", "sync", format!("生成全量基线：实例端口 {} 数据库 {}（{}）", port, db, full_name)).await;
                Ok(())
            }.await;
            if let Err(e) = r {
                let _ = st.push_log("error", "sync", format!("同步初始化失败（实例端口 {}，数据库 {}）：{}", port, db, e)).await;
                mutate(st, port, |s| update_item(s, db, |it| it.last_error = e)).await;
            }
        }
    } else {
        mutate(st, port, |s| {
            for db in &want {
                update_item(s, db, |it| { it.initialized = false; it.full_file.clear(); it.seq = 0; it.last_error.clear(); });
            }
        }).await;
    }

    sync_into_cluster(st).await;
    persist(st).await;
    Ok(current_at(st, Some(port)).await)
}

/// 主节点为单个库重建全量基线（用于 30 天自动全量）：重置日志链并清理旧链文件，
/// 从节点检测到新 full_file 后重新拉取全量基线。
pub async fn rebaseline_db(st: &Arc<AppState>, port: u16, db: &str) -> Result<(), String> {
    if !leader_for_port(st, port).await {
        return Err(format!("实例端口 {} 当前不是主节点，不能重建全量基线", port));
    }
    sql(st, port, &format!("ALTER DATABASE {} SET RECOVERY FULL;", ident(db))).await?;
    let full_name = format!("full_{}.bak", now_ms());
    let p = paths(st, port, db, &full_name).await?;
    sql(st, port, &format!("BACKUP DATABASE {} TO DISK = N'{}' WITH INIT, CHECKSUM;", ident(db), q(&p.sql))).await?;
    publish_to_host(port, &p).await?;
    clean_old_files(st, port, db, Some(&full_name), 0);
    remove_all_logs(st, port, db).await;
    mutate(st, port, |s| update_item(s, db, |it| {
        it.last_backup_at = now();
        it.seq = 0;
        it.full_file = full_name.clone();
        it.initialized = true;
        it.last_error.clear();
        it.last_restore_at = 0;
        it.lag_sec = 0;
    })).await;
    let _ = st.push_log("info", "sync", format!("重建全量基线：实例端口 {} 数据库 {}（{}）", port, db, full_name)).await;
    sync_into_cluster(st).await;
    persist(st).await;
    Ok(())
}

pub async fn start_all(st: &Arc<AppState>, dbs: Option<Vec<String>>) -> Result<(), String> {
    let ports = local_ports(st).await;
    let mut first_err: Option<String> = None;
    for p in ports {
        if let Err(e) = start_port(st, dbs.clone(), Some(p)).await {
            if first_err.is_none() { first_err = Some(e); }
        }
    }
    match first_err { Some(e) => Err(e), None => Ok(()) }
}

pub async fn reseed_port(st: &Arc<AppState>, port: Option<u16>) -> Result<SyncState, String> {
    let p = match port { Some(p) if p != 0 => p, _ => local_port(st).await };
    let dbs = { let s = state_for(st, p).await; if s.databases.is_empty() { vec![] } else { s.databases.clone() } };
    if dbs.is_empty() { return Err("尚未设置同步数据库".into()); }
    start_port(st, Some(dbs), Some(p)).await
}

pub async fn stop_port(st: &Arc<AppState>, port: Option<u16>) -> SyncState {
    let p = match port { Some(p) if p != 0 => p, _ => local_port(st).await };
    mutate(st, p, |s| {
        s.running = false;
        for it in s.items.iter_mut() { it.last_error.clear(); }
    }).await;
    let _ = st.push_log("warn", "sync", format!("停止日志同步：实例端口 {}", p)).await;
    sync_into_cluster(st).await;
    persist(st).await;
    current_at(st, Some(p)).await
}

/// 失去多数派时立即把本机纳管数据库设为只读并终止写事务，防止旧主继续写入。
pub async fn fence(st: &Arc<AppState>, port: u16) {
    let dbs = { let s = state_for(st, port).await; s.databases.clone() };
    if dbs.is_empty() { return; }
    let _ = st.push_log("warn", "sync", format!("分区保护：实例端口 {} 数据库 {} 设为 READ_ONLY 并回滚写事务", port, dbs.join(","))).await;
    for db in &dbs {
        if !crate::util::valid_db_name(db) { continue; }
        match sql(st, port, &format!("ALTER DATABASE {} SET READ_ONLY WITH ROLLBACK IMMEDIATE;", ident(db))).await {
            Ok(_) => {
                let _ = st.push_log("warn", "sync", format!("分区保护：数据库 {} 已设为只读", db)).await;
            }
            Err(e) => {
                let _ = st.push_log("error", "sync", format!("分区保护：数据库 {} 设为只读失败：{}", db, e)).await;
            }
        }
    }
}

/// 升主：把某实例所有库从 RESTORE/STANDBY 转为可写，并立即生成新的全量基线
pub async fn promote(st: &Arc<AppState>, port: u16) {
    let dbs = { let s = state_for(st, port).await; s.databases.clone() };
    if dbs.is_empty() { return; }
    let _ = st.push_log("warn", "sync", format!("故障切换：实例端口 {} 提升为主库并重建全量基线（数据库 {}）", port, dbs.join(","))).await;
    for db in &dbs {
        let _ = sql(st, port, &format!("RESTORE DATABASE {} WITH RECOVERY;", ident(db))).await;
    }
    for db in &dbs {
        let r: Result<(), String> = async {
            sql(st, port, &format!("ALTER DATABASE {} SET READ_WRITE WITH ROLLBACK IMMEDIATE;", ident(db))).await
                .map_err(|e| format!("设置 READ_WRITE 失败：{}", e))?;
            sql(st, port, &format!("ALTER DATABASE {} SET RECOVERY FULL;", ident(db))).await?;
            let full_name = format!("full_{}.bak", now_ms());
            let p = paths(st, port, db, &full_name).await?;
            sql(st, port, &format!("BACKUP DATABASE {} TO DISK = N'{}' WITH INIT, CHECKSUM;", ident(db), q(&p.sql))).await?;
            publish_to_host(port, &p).await?;
            clean_old_files(st, port, db, Some(&full_name), 0);
            remove_all_logs(st, port, db).await;
            mutate(st, port, |s| update_item(s, db, |it| {
                it.last_backup_at = now();
                it.seq = 0;
                it.full_file = full_name.clone();
                it.initialized = true;
                it.last_error.clear();
                it.last_restore_at = 0;
                it.lag_sec = 0;
            })).await;
            Ok(())
        }.await;
        if let Err(e) = r {
            let _ = st.push_log("error", "sync", format!("主库全量基线重建失败（实例端口 {}，数据库 {}）：{}", port, db, e)).await;
            mutate(st, port, |s| update_item(s, db, |it| it.last_error = e)).await;
        }
    }
    mutate(st, port, |s| {
        s.is_primary = true;
        s.initialized = s.items.iter().all(|it| it.initialized);
        s.lag_sec = 0;
        // 保留基线重建失败的错误，避免界面误显示为正常
        if s.items.iter().all(|it| it.last_error.is_empty()) {
            s.last_error.clear();
        }
        for it in s.items.iter_mut().filter(|it| it.last_error.is_empty()) {
            it.lag_sec = 0;
        }
    }).await;
    sync_into_cluster(st).await;
    persist(st).await;
}

pub fn save_config(st: &AppState, dbs: Option<Vec<String>>, log_sec: Option<u64>, log_sec_by_db: Option<HashMap<String, u64>>) {
    let mut meta = load_meta(st);
    if let Some(d) = dbs {
        meta.sync_dbs = d.into_iter().map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect();
        meta.sync_db = meta.sync_dbs.first().cloned().unwrap_or_default();
    }
    if let Some(l) = log_sec { if l > 0 { meta.log_sec = l.clamp(1, 300); } }
    if let Some(map) = log_sec_by_db {
        meta.log_sec_by_db.retain(|k, _| meta.sync_dbs.contains(k));
        for (db, sec) in map {
            let key = db.trim().to_string();
            if !key.is_empty() && sec > 0 && (meta.sync_dbs.is_empty() || meta.sync_dbs.contains(&key)) {
                meta.log_sec_by_db.insert(key, sec.clamp(1, 300));
            }
        }
        meta.log_sec_by_db.retain(|k, _| meta.sync_dbs.is_empty() || meta.sync_dbs.contains(k));
    }
    save_meta(st, &meta);
}

/// 保存同步配置（库列表/间隔），不启动；仅写入指定实例状态与全局元数据默认值
pub async fn set_config(st: &Arc<AppState>, port: Option<u16>, dbs: Option<Vec<String>>, log_sec: Option<u64>, log_sec_by_db: Option<HashMap<String, u64>>) {
    save_config(st, dbs.clone(), log_sec, log_sec_by_db);
    let p = match port { Some(p) if p != 0 => p, _ => local_port(st).await };
    reset_track_port(p);
    if let Some(v) = dbs {
        let v: Vec<String> = v.into_iter().map(|x| x.trim().to_string()).filter(|x| !x.is_empty() && crate::util::valid_db_name(x)).collect();
        mutate(st, p, |s| {
            s.databases = v.clone();
            s.db = v.first().cloned().unwrap_or_default();
        }).await;
    }
}

pub fn log_sec(st: &AppState) -> u64 {
    let v = load_meta(st).log_sec;
    if v == 0 { 5 } else { v.clamp(1, 300) }
}

async fn leader_addr(st: &Arc<AppState>) -> Option<(String, u16, u16)> {
    let c = st.cluster.read().await;
    let node = c.leader_id.as_ref().and_then(|lid| c.nodes.iter().find(|n| &n.id == lid))
        .or_else(|| c.nodes.iter().find(|n| n.is_leader))
        .or_else(|| c.nodes.first());
    node.map(|n| {
        let dbp = match node_db_port(n) { 0 => 1433, p => p };
        (n.ip.clone(), if n.agent_port > 0 { n.agent_port } else { 18630 }, dbp)
    })
}

#[allow(dead_code)]
fn is_self_leader(c: &crate::model::ClusterStatus) -> bool {
    let ip = local_ip();
    match c.leader_id.as_ref() {
        Some(lid) => c.nodes.iter().any(|n| &n.id == lid && n.ip == ip),
        None => c.nodes.iter().find(|n| n.ip == ip).map(|n| n.is_leader).unwrap_or(false),
    }
}

#[allow(dead_code)]

fn file_age_sec(p: &Path) -> u64 {
    std::fs::metadata(p).ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.elapsed().ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn file_size(p: &Path) -> u64 {
    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
}

fn file_epoch_sec(p: &Path) -> i64 {
    std::fs::metadata(p).ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 重新全量时清空旧日志链（旧序号与新链路不连续，保留会导致从节点还原失败）
async fn remove_all_logs(st: &Arc<AppState>, port: u16, db: &str) {
    let dir = sync_dir(st, port, db);
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with("log_") && name.ends_with(".trn") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    // 同时清理 SQL Server 可见目录中的旧日志文件：从 Windows 节点切主到 Linux 节点时，
    // 旧 .trn 文件可能由扇区大小 4096 的设备生成，Linux 设备扇区 512 上以同名
    // BACKUP LOG WITH INIT 复用会报 3268（sector size mismatch），导致主库日志备份失败。
    if let Ok(p) = paths(st, port, db, "cleanup.trn").await {
        if p.container {
            if let Some((dir, _)) = p.sql.rsplit_once('/') {
                let cmd = format!("rm -f '{}/log_*.trn'", dir.replace('\'', "'\\''"));
                let _ = crate::mssql::container_shell(port, &cmd).await;
            }
        } else if let Some(parent) = std::path::Path::new(&p.sql).parent() {
            if let Ok(rd) = std::fs::read_dir(parent) {
                for e in rd.flatten() {
                    let name = e.file_name().to_string_lossy().to_string();
                    if name.starts_with("log_") && name.ends_with(".trn") {
                        let _ = std::fs::remove_file(e.path());
                    }
                }
            }
        }
    }
}

fn clean_old_files(st: &AppState, port: u16, db: &str, keep_full: Option<&str>, keep_logs_after: u64) {
    let dir = sync_dir(st, port, db);
    let Ok(rd) = std::fs::read_dir(&dir) else { return };
    let mut logs: Vec<(u64, PathBuf)> = Vec::new();
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if name.starts_with("log_") && name.ends_with(".trn") {
            let seq: u64 = name.trim_start_matches("log_").trim_end_matches(".trn").parse().unwrap_or(0);
            logs.push((seq, e.path()));
        } else if name.starts_with("full_") && keep_full.map(|k| k != name).unwrap_or(true) {
            let _ = std::fs::remove_file(e.path());
        }
    }
    logs.sort_by_key(|(s, _)| *s);
    // 保护当前全量基线之后的全部日志（PITR 链依赖连续日志）；仅清理明确标记为过期的日志。
    // shortcut: 日志按保留策略由备份引擎/清理任务轮转，当前不按固定条数截断，磁盘告警需运维介入。
    for (seq, p) in logs.iter() {
        if *seq <= keep_logs_after { let _ = std::fs::remove_file(p); }
    }
}

async fn open_keepalive(st: &Arc<AppState>, port: u16, db: &str) -> Option<crate::mssql::DbConn> {
    let sys_pw = st.ha_sys.read().await.clone();
    if !sys_pw.is_empty() {
        if let Ok(c) = crate::mssql::DbConn::connect(port, db, "ha_sys", &sys_pw).await { return Some(c); }
    }
    let admin_pw = st.ha_admin_pw.read().await.clone();
    if !admin_pw.is_empty() {
        if let Ok(c) = crate::mssql::DbConn::connect(port, db, "ha_admin", &admin_pw).await { return Some(c); }
    }
    if let Some(sa) = crate::mssql::sa_password(port).await {
        if let Ok(c) = crate::mssql::DbConn::connect(port, db, "sa", &sa).await { return Some(c); }
    }
    crate::mssql::DbConn::connect_integrated(port, db).await.ok()
}

/// 查询「自上次日志备份以来的日志量(MB)」；从默认库(通常是 master)执行，避免查询本身被目标库 Query Store 记录而制造日志
async fn probe_log_mb(st: &Arc<AppState>, port: u16, db: &str) -> Result<Option<f64>, String> {
    let stmt = format!(
        "SET NOCOUNT ON; SELECT ISNULL(CONVERT(varchar(60), CAST(log_since_last_log_backup_mb AS decimal(18,4))), 'NULL') FROM sys.dm_db_log_stats(DB_ID(N'{}'));",
        q(db)
    );
    let out = sql(st, port, &stmt).await?;
    let v = out.lines().next().unwrap_or("").trim();
    if v.is_empty() || v == "NULL" { return Ok(None); }
    v.parse::<f64>().map(Some).map_err(|e| format!("日志增长探针解析失败：{} ({})", e, v))
}

async fn probe_db(st: &Arc<AppState>, port: u16, db: &str) -> Result<Option<f64>, String> {
    let key = (port, db.to_string());
    let has = { probe_keep().lock().await.contains_key(&key) };
    if !has {
        let Some(c) = open_keepalive(st, port, db).await else { return Err("无法建立探针保活连接".into()); };
        probe_keep().lock().await.insert(key.clone(), c);
    }
    match probe_log_mb(st, port, db).await {
        Ok(Some(v)) => Ok(Some(v)),
        Ok(None) => {
            // 保活连接可能已失效（SQL 重启等）导致库被自动关闭，重连一次再探测
            probe_keep().lock().await.remove(&key);
            let Some(c) = open_keepalive(st, port, db).await else { return Ok(None); };
            probe_keep().lock().await.insert(key, c);
            probe_log_mb(st, port, db).await
        }
        Err(e) => Err(e),
    }
}

async fn primary_once(st: &Arc<AppState>, port: u16) -> Result<(), String> {
    let meta = load_meta(st);
    let dbs = { let s = state_for(st, port).await; s.databases.clone() };
    #[derive(PartialEq)]
    enum Probe { Skip, NoWrite, Write, Unknown }
    for db in dbs {
        let base = meta.log_sec_by_db.get(&db).copied().filter(|v| *v > 0)
            .unwrap_or(if meta.log_sec == 0 { 5 } else { meta.log_sec }).clamp(1, 300);
        let cap = base.max(IDLE_MAX_INTERVAL);
        let it = { let s = state_for(st, port).await; item_of(&s, &db) };
        let mut t = log_track_get(port, &db).unwrap_or_default();
        let mut eff = if t.interval > 0 { t.interval } else { base };
        let elapsed = if it.last_backup_at > 0 { now() - it.last_backup_at } else { i64::MAX };
        let due = elapsed >= eff as i64;

        // 空闲期(间隔>base)持续轮询；基础间隔只在到期时探一次
        let mut probe = Probe::Skip;
        let need_probe = eff > base || due;
        let probe_ready = due || now_ms().saturating_sub(t.probe_at_ms) >= PROBE_EVERY_MS;
        if need_probe && probe_ready {
            let prev = t.probe_val;
            let (mut got, mut val) = (false, 0.0f64);
            if let Ok(Some(v)) = probe_db(st, port, &db).await { got = true; val = v; }
            t.probe_at_ms = now_ms();
            if got {
                t.probe_val = Some(val);
                probe = match prev {
                    Some(p) if val > p + PROBE_EPS_MB => Probe::Write,
                    Some(_) => Probe::NoWrite,
                    None => Probe::Unknown,
                };
            } else {
                t.probe_val = None;
                probe = Probe::Unknown;
            }
            log_track_update(port, &db, |x| { x.probe_val = t.probe_val; x.probe_at_ms = t.probe_at_ms; });
        }
        // 空闲期发现写入：立即回到基础间隔（不等 1 小时）
        if probe == Probe::Write && eff > base {
            eff = base;
            log_track_update(port, &db, |x| x.interval = base);
        }
        let due_now = elapsed >= eff as i64;
        match probe {
            Probe::Skip => { if !due_now { continue; } }
            Probe::NoWrite => {
                if !due_now { continue; }
                if eff < cap {
                    // 无写入：不产出空备份，只放大间隔，直到 1 小时上限
                    let next = (eff * 2).min(cap);
                    log_track_update(port, &db, |x| x.interval = next);
                    continue;
                }
            }
            Probe::Unknown => {
                // 探针不可用：回退到基础间隔行为，保证不丢 RPO
                if eff > base { log_track_update(port, &db, |x| x.interval = base); }
                if elapsed < base as i64 { continue; }
            }
            Probe::Write => { if !due_now { continue; } }
        }

        let r: Result<(u64,), String> = async {
            let seq = it.seq + 1;
            let name = format!("log_{:010}.trn", seq);
            let p = paths(st, port, &db, &name).await?;
            // 目标文件若残留旧备份媒体（尤其跨平台/跨扇区大小切换主节点），先删除再写，
            // 避免 SQL Server 报 3268 sector size 不一致。
            if p.container {
                let cmd = format!("rm -f '{}'", p.sql.replace('\'', "'\\''"));
                let _ = crate::mssql::container_shell(port, &cmd).await;
            } else {
                let _ = std::fs::remove_file(&p.sql);
            }
            sql(st, port, &format!("BACKUP LOG {} TO DISK = N'{}' WITH INIT, CHECKSUM;", ident(&db), q(&p.sql))).await?;
            publish_to_host(port, &p).await?;
            let size = std::fs::metadata(&p.host).map(|m| m.len()).unwrap_or(0);
            mutate(st, port, |s| update_item(s, &db, |x| {
                x.seq = seq;
                x.last_backup_at = now();
                x.last_file = name.clone();
                x.last_error.clear();
            })).await;
            clear_logged_error(port, &db);
            clean_old_files(st, port, &db, Some(&it.full_file), 0);
            Ok((size,))
        }.await;
        match r {
            Ok((size,)) => {
                let wrote_by_probe = probe == Probe::Write;
                let t2 = log_track_get(port, &db).unwrap_or_default();
                let old_min = t2.min_size;
                let wrote = wrote_by_probe || (old_min != 0 && size > old_min);
                let new_min = if old_min == 0 || size < old_min { size } else { old_min };
                // 探针明确「无写入」且已到 1 小时上限：这是每小时心跳空备份，下一轮仍保持 1 小时；
                // 其余情况（有写入/基线未建立/探针不可用）回基础间隔，保证有写入时按用户设定频率同步
                let next = if probe == Probe::NoWrite && old_min != 0 && !wrote { cap } else { base };
                log_track_update(port, &db, |x| { x.interval = next; x.min_size = new_min; });
                // 备份会改变 log_since_last_log_backup_mb，立即刷新探针基线，避免下一轮误判
                let at = now_ms();
                match probe_db(st, port, &db).await {
                    Ok(Some(v)) => log_track_update(port, &db, |x| { x.probe_val = Some(v); x.probe_at_ms = at; }),
                    _ => log_track_update(port, &db, |x| { x.probe_val = None; x.probe_at_ms = at; }),
                }
            }
            Err(e) => {
                // 备份失败：保底按基础间隔重试，避免空闲态下长时间不再尝试
                log_track_update(port, &db, |x| x.interval = base);
                if should_log_error(port, &db, &e) {
                    let _ = st.push_log("error", "sync", format!("主库日志备份异常（实例端口 {} 数据库 {}）：{}", port, db, e)).await;
                }
                mutate(st, port, |s| update_item(s, &db, |x| x.last_error = e)).await;
            }
        }
    }
    Ok(())
}

struct Manifest {
    full: Option<(String, u64, u64, i64)>,
    logs: Vec<(String, u64, u64, u64, i64)>,
}

async fn fetch_manifest(ip: &str, agent_port: u16, db: &str, lead_port: u16) -> Result<Manifest, String> {
    let client = crate::security::https_builder().timeout(Duration::from_secs(5)).build().map_err(|e| e.to_string())?;
    let host = if ip == local_ip() { "127.0.0.1" } else { ip };
    let resp = client.post(format!("https://{}:{}/rpc", host, agent_port))
        .json(&json!({"method":"sync.manifest","params":{"db":db,"dbPort":lead_port}}))
        .send().await.map_err(|e| format!("连接主节点失败：{}", e))?;
    let v: Value = resp.json().await.map_err(|e| e.to_string())?;
    if let Some(err) = v.get("error").and_then(|x| x.as_str()) { return Err(err.to_string()); }
    let r = v.get("result").cloned().unwrap_or(v);
    let mut full = None;
    if let Some(f) = r.get("full").filter(|x| !x.is_null()) {
        let age = f.get("ageSec").and_then(|x| x.as_u64()).unwrap_or(0);
        let epoch = f.get("epoch").and_then(|x| x.as_i64()).filter(|e| *e > 0).unwrap_or_else(|| now() - age as i64);
        full = Some((
            f.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            age,
            f.get("size").and_then(|x| x.as_u64()).unwrap_or(0),
            epoch,
        ));
    }
    let mut logs = Vec::new();
    for l in r.get("logs").and_then(|x| x.as_array()).cloned().unwrap_or_default() {
        let age = l.get("ageSec").and_then(|x| x.as_u64()).unwrap_or(0);
        let epoch = l.get("epoch").and_then(|x| x.as_i64()).filter(|e| *e > 0).unwrap_or_else(|| now() - age as i64);
        logs.push((
            l.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            l.get("seq").and_then(|x| x.as_u64()).unwrap_or(0),
            age,
            l.get("size").and_then(|x| x.as_u64()).unwrap_or(0),
            epoch,
        ));
    }
    Ok(Manifest { full, logs })
}

async fn download(ip: &str, agent_port: u16, db: &str, name: &str, dest: &Path, lead_port: u16, epoch: i64) -> Result<(), String> {
    use sha2::{Digest, Sha256};
    use std::io::Write;
    let client = crate::security::https_builder().timeout(Duration::from_secs(60)).build().map_err(|e| e.to_string())?;
    let host = if ip == local_ip() { "127.0.0.1" } else { ip };
    if let Some(p) = dest.parent() { let _ = std::fs::create_dir_all(p); }
    let mut file = std::fs::File::create(dest).map_err(|e| format!("创建 {} 失败：{}", dest.display(), e))?;
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut off = 0u64;
    loop {
        let v: Value = client.post(format!("https://{}:{}/rpc", host, agent_port))
            .json(&json!({"method":"sync.file","params":{"db":db,"dbPort":lead_port,"name":name,"offset":off,"len":CHUNK}}))
            .send().await.map_err(|e| format!("下载 {} 失败：{}", name, e))?
            .json().await.map_err(|e| e.to_string())?;
        if let Some(err) = v.get("error").and_then(|x| x.as_str()) {
            drop(file); let _ = std::fs::remove_file(dest);
            return Err(err.to_string());
        }
        let r = v.get("result").cloned().unwrap_or(v);
        let chunk = crate::util::decode_b64(r.get("data").and_then(|x| x.as_str()).unwrap_or(""))?;
        if chunk.is_empty() { break; }
        file.write_all(&chunk).map_err(|e| format!("写入 {} 失败：{}", dest.display(), e))?;
        hasher.update(&chunk);
        total += chunk.len() as u64;
        off += chunk.len() as u64;
        if r.get("eof").and_then(|x| x.as_bool()).unwrap_or(true) { break; }
    }
    file.flush().map_err(|e| format!("刷新 {} 失败：{}", dest.display(), e))?;
    drop(file);
    if total == 0 {
        let _ = std::fs::remove_file(dest);
        return Err(format!("下载 {} 得到空文件", name));
    }
    let _digest = hasher.finalize();
    if epoch > 0 {
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(epoch as u64);
        if let Ok(f) = std::fs::OpenOptions::new().write(true).open(dest) {
            let _ = f.set_modified(t);
        }
    }
    Ok(())
}

async fn moves_clause(st: &Arc<AppState>, port: u16, sql_path: &str) -> Result<String, String> {
    let out = sql_sep(st, port, &format!("RESTORE FILELISTONLY FROM DISK = N'{}';", q(sql_path)), "|").await?;
    let dir = sql_sep(st, port, "SET NOCOUNT ON; SELECT CONVERT(nvarchar(4000), SERVERPROPERTY('InstanceDefaultDataPath'));", "").await
        .map(|s| s.lines().last().unwrap_or("").trim().to_string())
        .unwrap_or_default();
    if dir.is_empty() { return Ok(String::new()); }
    let sep = if dir.ends_with('/') || dir.ends_with('\\') { "" } else { "\\" };
    let mut moves = String::new();
    for line in out.lines() {
        let cols: Vec<&str> = line.split('|').collect();
        if cols.len() < 3 { continue; }
        let logical = cols[0].trim();
        let kind = cols[2].trim();
        if logical.is_empty() { continue; }
        let ext = match kind { "L" => ".ldf", "D" => ".mdf", _ => continue };
        moves.push_str(&format!(", MOVE N'{}' TO N'{}{}{}{}'", q(logical), q(&dir), sep, q(&safe_name(logical)), ext));
    }
    Ok(moves)
}

async fn restore_full(st: &Arc<AppState>, port: u16, db: &str, sql_path: &str) -> Result<(), String> {
    let moves = moves_clause(st, port, sql_path).await?;
    let stmt = format!(
        "IF EXISTS (SELECT 1 FROM sys.databases WHERE name=N'{0}' AND state_desc=N'ONLINE') ALTER DATABASE {1} SET SINGLE_USER WITH ROLLBACK IMMEDIATE; \
         RESTORE DATABASE {1} FROM DISK = N'{2}' WITH REPLACE, NORECOVERY{3};",
        q(db), ident(db), q(sql_path), moves
    );
    sql(st, port, &stmt).await.map(|_| ())
}

async fn restore_log(st: &Arc<AppState>, port: u16, db: &str, sql_path: &str) -> Result<(), String> {
    let undo_dir = sql_path.rsplit_once('/').map(|(d, _)| d.to_string())
        .or_else(|| sql_path.rsplit_once('\\').map(|(d, _)| d.to_string()))
        .unwrap_or_else(|| ".".into());
    let undo = format!("{}{}undo_{}.bak", undo_dir, if undo_dir.ends_with('/') || undo_dir.ends_with('\\') { "" } else { "/" }, safe_name(db));
    let stmt = format!("RESTORE LOG {} FROM DISK = N'{}' WITH STANDBY = N'{}';", ident(db), q(sql_path), q(&undo));
    let is_upgrade = |e: &str| e.contains("3180") || e.contains("database upgrade") || e.contains("数据库升级");
    let restore_norecovery = format!("RESTORE LOG {} FROM DISK = N'{}' WITH NORECOVERY;", ident(db), q(sql_path));
    match sql(st, port, &stmt).await {
        Ok(_) => {
            mutate(st, port, |s| update_item(s, db, |x| x.undo_file = undo.clone())).await;
        }
        Err(e) if is_upgrade(&e) => {
            // 高版本 SQL Server 作为只读副本时，跨版本升级期间不能用 WITH STANDBY，改用 NORECOVERY 继续追日志
            sql(st, port, &restore_norecovery).await?;
            mutate(st, port, |s| update_item(s, db, |x| x.undo_file.clear())).await;
        }
        Err(e) if e.contains("3101") || e.contains("in use") || e.contains("Exclusive access") => {
            // 只读副本有活跃连接时 RESTORE WITH STANDBY 拿不到独占访问，踢掉连接后重试
            sql(st, port, &format!("ALTER DATABASE {} SET SINGLE_USER WITH ROLLBACK IMMEDIATE;", ident(db))).await?;
            match sql(st, port, &stmt).await {
                Ok(_) => {
                    mutate(st, port, |s| update_item(s, db, |x| x.undo_file = undo.clone())).await;
                }
                Err(e2) if is_upgrade(&e2) => {
                    sql(st, port, &restore_norecovery).await?;
                    mutate(st, port, |s| update_item(s, db, |x| x.undo_file.clear())).await;
                }
                Err(e2) => return Err(e2),
            }
            let _ = sql(st, port, &format!("ALTER DATABASE {} SET MULTI_USER;", ident(db))).await;
        }
        Err(e) => return Err(e),
    }
    Ok(())
}

async fn wait_apply_all(st: &Arc<AppState>, port: u16, ip: &str, agent_port: u16, lead_port: u16, db: &str, man: &Manifest) -> Result<(), String> {
    for _ in 0..30 {
        let seq = { let s = state_for(st, port).await; item_of(&s, db).seq };
        let next = man.logs.iter().filter(|(_, s, _, _, _)| *s > seq).min_by_key(|(_, s, _, _, _)| *s).cloned();
        let Some((name, nseq, age, _size, epoch)) = next else {
            // 已追平：滞后归零（主库空闲不产新日志时不该一直虚增）
            mutate(st, port, |s| update_item(s, db, |x| { x.lag_sec = 0; x.lag_at_restore = 0; })).await;
            return Ok(());
        };
        let p = paths(st, port, db, &name).await?;
        download(ip, agent_port, db, &name, &p.host, lead_port, epoch).await?;
        publish_to_sql(port, &p).await?;
        restore_log(st, port, db, &p.sql).await?;
        let applied = now();
        mutate(st, port, |s| update_item(s, db, |x| {
            x.seq = nseq;
            x.last_file = name.clone();
            x.last_restore_at = applied;
            x.lag_at_restore = age;
            x.lag_sec = age;
            x.initialized = true;
            x.last_error.clear();
        })).await;
    }
    Ok(())
}

async fn request_reseed(st: &Arc<AppState>, port: u16, db: &str, ip: &str, agent_port: u16, lead_port: u16) {
    let host = if ip == local_ip() { "127.0.0.1" } else { ip };
    if let Ok(client) = crate::security::https_builder().timeout(Duration::from_secs(30)).build() {
        let _ = client.post(format!("https://{}:{}/rpc", host, agent_port))
            .json(&json!({"method":"sync.reseed","params":{"dbPort":lead_port}}))
            .send().await;
    }
    mutate(st, port, |s| update_item(s, db, |x| {
        x.full_file.clear();
        x.seq = 0;
        x.initialized = false;
        x.last_error.clear();
    })).await;
}

async fn secondary_once(st: &Arc<AppState>, port: u16) -> Result<(), String> {
    let dbs = { let s = state_for(st, port).await; s.databases.clone() };
    if dbs.is_empty() { return Ok(()); }
    let Some((ip, agent_port, lead_port)) = leader_addr(st).await else { return Ok(()); };
    if ip == local_ip() && lead_port == port { return Ok(()); }
    for db in dbs {
        let r: Result<(), String> = async {
            let man = fetch_manifest(&ip, agent_port, &db, lead_port).await?;
            let it = { let s = state_for(st, port).await; item_of(&s, &db) };
            let need_reseed = match &man.full {
                Some((name, _, _, _)) => name != &it.full_file,
                None => it.full_file.is_empty(),
            };
            if need_reseed {
                let Some((name, _age, _size, epoch)) = man.full.clone() else {
                    return Err("等待主节点全量备份".into());
                };
                let p = paths(st, port, &db, &name).await?;
                download(&ip, agent_port, &db, &name, &p.host, lead_port, epoch).await?;
                publish_to_sql(port, &p).await?;
                restore_full(st, port, &db, &p.sql).await?;
                // 保留本节点副本（完整备份+日志）供备份目录/PITR 使用；新完整基线生效后清理旧链残留
                let dir = sync_dir(st, port, &db);
                if let Ok(rd) = std::fs::read_dir(&dir) {
                    for e in rd.flatten() {
                        let n = e.file_name().to_string_lossy().to_string();
                        let is_old_log = n.starts_with("log_") && n.ends_with(".trn");
                        let is_old_full = n.starts_with("full_") && n.ends_with(".bak") && n != name;
                        if is_old_log || is_old_full { let _ = std::fs::remove_file(e.path()); }
                    }
                }
                mutate(st, port, |s| update_item(s, &db, |x| {
                    x.full_file = name.clone();
                    x.seq = 0;
                    x.initialized = false;
                    x.undo_file.clear();
                    x.last_error.clear();
                })).await;
                let _ = st.push_log("info", "sync", format!("完成全量恢复：实例端口 {} 数据库 {}（{}）", port, db, name)).await;
            }
            // 日志链断了（从节点落后超过主节点保留的日志窗口，或旧状态残留）：请求主节点重新做全量基线
            let cur_seq = { let s = state_for(st, port).await; item_of(&s, &db).seq };
            if let Some(next_seq) = man.logs.iter().map(|(_, seq, _, _, _)| *seq).filter(|s| *s > cur_seq).min() {
                if next_seq > cur_seq + 1 {
                    request_reseed(st, port, &db, &ip, agent_port, lead_port).await;
                    let _ = st.push_log("warn", "sync", format!(
                        "日志链不连续（实例端口 {} 数据库 {}：期望 seq {}，主节点最早 {}），请求重新全量",
                        port, db, cur_seq + 1, next_seq)).await;
                    return Ok(());
                }
            }
            if let Err(e) = wait_apply_all(st, port, &ip, agent_port, lead_port, &db, &man).await {
                // 日志链 LSN 不连续（主节点重做全量或链被覆盖）：清空基线，下轮重新拉全量
                if e.contains("too early") || e.contains("4326") || e.contains("LSN") {
                    request_reseed(st, port, &db, &ip, agent_port, lead_port).await;
                    let _ = st.push_log("warn", "sync", format!("日志 LSN 不一致（实例端口 {} 数据库 {}），重新拉取全量基线：{}", port, db, e)).await;
                    return Ok(());
                }
                return Err(e);
            }
            Ok(())
        }.await;
        match r {
            Ok(()) => {
                let old_err = { let s = state_for(st, port).await; item_of(&s, &db).last_error };
                clear_logged_error(port, &db);
                if !old_err.is_empty() {
                    mutate(st, port, |s| update_item(s, &db, |x| x.last_error.clear())).await;
                    let _ = st.push_log("info", "sync", format!("日志同步恢复正常：实例端口 {} 数据库 {}", port, db)).await;
                }
                // 滞后告警：跨过阈值才记一次，回落后复位
                let lag = { let s = state_for(st, port).await; item_of(&s, &db).lag_sec };
                let lagged = lag > LAG_WARN_SEC;
                let was = log_track_get(port, &db).map(|t| t.lagged).unwrap_or(false);
                if lagged && !was {
                    let _ = st.push_log("warn", "sync", format!("日志同步滞后 {} 秒（实例端口 {} 数据库 {}），请检查主节点日志备份与网络", lag, port, db)).await;
                }
                log_track_update(port, &db, |t| t.lagged = lagged);
            }
            Err(e) => {
                if should_log_error(port, &db, &e) {
                    let _ = st.push_log("error", "sync", format!("日志同步异常（实例端口 {} 数据库 {}）：{}", port, db, e)).await;
                }
                mutate(st, port, |s| update_item(s, &db, |x| x.last_error = e)).await;
            }
        }
    }
    Ok(())
}

pub async fn spawn_sync(st: Arc<AppState>) {
    let mut interval = tokio::time::interval(Duration::from_millis(1000));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let ports = local_ports(&st).await;
        let mut handles = Vec::new();
        for port in ports {
            if !st.sync_ports.read().await.contains_key(&port) {
                let dbs = load_meta(&st).sync_dbs;
                if !dbs.is_empty() { init_port_state(&st, port, dbs).await; persist(&st).await; }
            }
            let st = st.clone();
            handles.push(tokio::spawn(async move {
                let (running, running_dbs, prev_primary) = {
                    let s = state_for(&st, port).await;
                    (s.running, s.databases.clone(), s.is_primary)
                };
                if !running || running_dbs.is_empty() { return; }
                let self_leader = leader_for_port(&st, port).await;
                if prev_primary && !self_leader {
                    let _ = st.push_log("warn", "sync", format!("实例端口 {} 从主库降为只读副库，重新跟随新主节点同步", port)).await;
                    mutate(&st, port, |s| {
                        s.is_primary = false;
                        for it in s.items.iter_mut() { it.initialized = false; it.full_file.clear(); it.seq = 0; it.last_error.clear(); }
                    }).await;
                    for db in &running_dbs { clear_logged_error(port, db); }
                    persist(&st).await;
                }
                if !db_alive(port).await { return; }
                if self_leader && !prev_primary {
                    promote(&st, port).await;
                }
                if self_leader {
                    let _ = primary_once(&st, port).await;
                } else {
                    let _ = secondary_once(&st, port).await;
                }
            }));
        }
        for h in handles { let _ = h.await; }
        sync_into_cluster(&st).await;
        persist(&st).await;
    }
}

async fn db_alive(port: u16) -> bool {
    tokio::time::timeout(Duration::from_millis(800), tokio::net::TcpStream::connect(("127.0.0.1", port)))
        .await.ok().and_then(|r| r.ok()).is_some()
}

pub fn file_path(st: &AppState, port: u16, db: &str, name: &str) -> PathBuf {
    sync_dir(st, port, db).join(name)
}

pub fn manifest(st: &AppState, db: &str, port: u16) -> Value {
    let dir = sync_dir(st, port, db);
    let mut fulls: Vec<(u64, String, u64)> = Vec::new();
    let mut logs: Vec<(u64, String, u64, u64, i64)> = Vec::new();
    for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let p = e.path();
        let size = file_size(&p);
        if name.starts_with("full_") && name.ends_with(".bak") {
            let t = std::fs::metadata(&p).ok().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
            fulls.push((t, name, size));
        } else if name.starts_with("log_") && name.ends_with(".trn") {
            let seq: u64 = name.trim_start_matches("log_").trim_end_matches(".trn").parse().unwrap_or(0);
            let epoch = file_epoch_sec(&p);
            let age = (now() - epoch).max(0) as u64;
            logs.push((seq, name, age, size, epoch));
        }
    }
    fulls.sort_by_key(|(t, _, _)| *t);
    logs.sort_by_key(|(s, _, _, _, _)| *s);
    let full = fulls.last().map(|(t, name, size)| {
        let age = now() - *t as i64;
        json!({"name": name, "size": size, "ageSec": age.max(0) as u64, "epoch": t})
    });
    let logs_json: Vec<Value> = logs.iter().map(|(seq, name, age, size, epoch)| {
        json!({"seq": seq, "name": name, "ageSec": age, "size": size, "epoch": epoch})
    }).collect();
    let meta = load_meta(st);
    json!({
        "db": db,
        "logSec": if meta.log_sec == 0 { 5 } else { meta.log_sec },
        "full": full,
        "logs": logs_json,
    })
}

#[allow(dead_code)]
fn check_valid_file(name: &str) -> bool { valid_file(name) }
