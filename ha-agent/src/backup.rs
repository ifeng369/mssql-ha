//! 备份文件目录与 PITR 恢复到新库。
//! 复用日志传送目录中的 FULL/LOG 备份作为当前可用恢复链；手工备份写入独立 backups 目录，不干扰日志传送链。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{Local, NaiveDateTime, TimeZone};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use crate::rpc::{local_ip, AppState};
use crate::sync::{self, Paths};

fn now_epoch() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}
fn now_ms() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)
}
fn q(s: &str) -> String { s.replace('\'', "''") }
fn ident(s: &str) -> String { format!("[{}]", s.replace(']', "]]")) }
fn safe_part(s: &str) -> String {
    let v: String = s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' }).collect();
    if v.is_empty() { "db".into() } else { v }
}
fn valid_file(name: &str) -> bool {
    (name.starts_with("full_") && name.ends_with(".bak") || name.starts_with("log_") && name.ends_with(".trn"))
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-')
        && !name.contains("..")
}
fn fmt_time(epoch: i64) -> String {
    Local.timestamp_opt(epoch, 0).single().map(|d| d.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_else(|| epoch.to_string())
}
fn parse_time(s: &str) -> Option<i64> {
    let s = s.trim();
    if s.is_empty() { return None; }
    if let Ok(v) = s.parse::<i64>() { return Some(v); }
    for fmt in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M:%S", "%Y-%m-%dT%H:%M", "%Y-%m-%d %H:%M"] {
        if let Ok(nd) = NaiveDateTime::parse_from_str(s, fmt) {
            if let Some(dt) = Local.from_local_datetime(&nd).single() { return Some(dt.timestamp()); }
        }
    }
    None
}
fn file_epoch(p: &Path) -> i64 {
    fs::metadata(p).ok().and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64).unwrap_or(0)
}
fn file_size(p: &Path) -> u64 { fs::metadata(p).map(|m| m.len()).unwrap_or(0) }

fn sha256_cached(p: &Path) -> String {
    static CACHE: OnceLock<std::sync::Mutex<HashMap<String, (u64, i64, String)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let key = p.to_string_lossy().to_string();
    let size = file_size(p);
    let mtime = file_epoch(p);
    if let Ok(g) = cache.lock() {
        if let Some((s, m, h)) = g.get(&key) { if *s == size && *m == mtime { return h.clone(); } }
    }
    let h = crate::util::sha256_file(p).unwrap_or_default();
    if let Ok(mut g) = cache.lock() { g.insert(key, (size, mtime, h.clone())); }
    h
}

fn log_seq(name: &str) -> u64 {
    name.trim_start_matches("log_").trim_end_matches(".trn").parse::<u64>().unwrap_or(0)
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupFileInfo {
    pub name: String,
    pub kind: String,
    pub db: String,
    pub port: u16,
    pub size: u64,
    pub sha256: String,
    pub mtime: String,
    pub mtime_epoch: i64,
    pub node_presence: HashMap<String, bool>,
    pub source: String,
    pub chain_id: String,
    pub protected: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreSource {
    pub port: u16,
    pub db: String,
    pub full_file: String,
    pub earliest: String,
    pub latest: String,
    pub earliest_epoch: i64,
    pub latest_epoch: i64,
    pub log_count: usize,
    pub ready: bool,
    pub reason: String,
}

struct SyncChain {
    port: u16,
    db: String,
    dir: PathBuf,
    fulls: Vec<(String, PathBuf, i64)>,
    logs: Vec<(String, PathBuf, u64, i64)>,
}

fn scan_sync_chains(st: &AppState) -> Vec<SyncChain> {
    let mut out = Vec::new();
    let root = st.data_dir.join("sync");
    let Ok(ports) = fs::read_dir(&root) else { return out };
    for pe in ports.flatten() {
        let pname = pe.file_name().to_string_lossy().to_string();
        let Some(port) = pname.strip_prefix('p').and_then(|s| s.parse::<u16>().ok()) else { continue };
        let Ok(dbs) = fs::read_dir(pe.path()) else { continue };
        for de in dbs.flatten() {
            if !de.path().is_dir() { continue; }
            let db = de.file_name().to_string_lossy().to_string();
            let dir = de.path();
            let mut fulls = Vec::new();
            let mut logs = Vec::new();
            if let Ok(files) = fs::read_dir(&dir) {
                for f in files.flatten() {
                    let name = f.file_name().to_string_lossy().to_string();
                    let path = f.path();
                    let epoch = file_epoch(&path);
                    if name.starts_with("full_") && name.ends_with(".bak") {
                        fulls.push((name, path, epoch));
                    } else if name.starts_with("log_") && name.ends_with(".trn") {
                        let seq = log_seq(&name);
                        logs.push((name, path, seq, epoch));
                    }
                }
            }
            fulls.sort_by(|a, b| b.2.cmp(&a.2).then(b.0.cmp(&a.0)));
            logs.sort_by_key(|x| x.2);
            if !fulls.is_empty() || !logs.is_empty() {
                out.push(SyncChain { port, db, dir, fulls, logs });
            }
        }
    }
    out.sort_by(|a, b| a.port.cmp(&b.port).then(a.db.cmp(&b.db)));
    out
}

fn chain_status(c: &SyncChain) -> RestoreSource {
    let Some(full) = c.fulls.first() else {
        return RestoreSource {
            port: c.port, db: c.db.clone(), full_file: String::new(), earliest: String::new(), latest: String::new(),
            earliest_epoch: 0, latest_epoch: 0, log_count: c.logs.len(), ready: false, reason: "缺少完整备份".into(),
        };
    };
    let mut reason = String::new();
    if !c.logs.is_empty() {
        let mut expect = 1u64;
        for (_, _, seq, _) in &c.logs {
            if *seq != expect {
                reason = format!("日志链不连续：缺少或重复 seq {}（当前 {}）", expect, seq);
                break;
            }
            expect += 1;
        }
    }
    let latest_epoch = c.logs.last().map(|x| x.3).unwrap_or(full.2);
    RestoreSource {
        port: c.port, db: c.db.clone(), full_file: full.0.clone(),
        earliest: fmt_time(full.2), latest: fmt_time(latest_epoch),
        earliest_epoch: full.2, latest_epoch, log_count: c.logs.len(),
        ready: reason.is_empty(), reason,
    }
}

/// 本地可恢复源（按实例端口 + 库）
pub async fn catalog(st: &Arc<AppState>) -> Value {
    let files = list_files(st).await;
    let st2 = Arc::clone(st);
    let sources: Vec<RestoreSource> = tokio::task::spawn_blocking(move || {
        scan_sync_chains(&st2).iter().map(chain_status).collect()
    }).await.unwrap_or_default();
    json!({ "files": files, "sources": sources })
}

pub async fn list_files(st: &Arc<AppState>) -> Vec<BackupFileInfo> {
    let st = Arc::clone(st);
    tokio::task::spawn_blocking(move || list_files_blocking(&st)).await.unwrap_or_default()
}

fn list_files_blocking(st: &Arc<AppState>) -> Vec<BackupFileInfo> {
    let mut out = Vec::new();
    let local = local_ip();
    let mut presence = HashMap::new();
    presence.insert(local, true);

    for c in scan_sync_chains(st) {
        let newest_full = c.fulls.first().map(|x| x.0.clone()).unwrap_or_default();
        let chain_id = format!("{}:{}:{}", c.port, c.db, newest_full);
        for (name, path, epoch) in &c.fulls {
            out.push(BackupFileInfo {
                name: name.clone(), kind: "FULL".into(), db: c.db.clone(), port: c.port,
                size: file_size(path), sha256: sha256_cached(path), mtime: fmt_time(*epoch), mtime_epoch: *epoch,
                node_presence: presence.clone(), source: "sync".into(), chain_id: chain_id.clone(),
                protected: *name == newest_full,
            });
        }
        for (name, path, _, epoch) in &c.logs {
            out.push(BackupFileInfo {
                name: name.clone(), kind: "LOG".into(), db: c.db.clone(), port: c.port,
                size: file_size(path), sha256: sha256_cached(path), mtime: fmt_time(*epoch), mtime_epoch: *epoch,
                node_presence: presence.clone(), source: "sync".into(), chain_id: chain_id.clone(),
                protected: true,
            });
        }
    }

    let broot = st.data_dir.join("backups");
    if let Ok(ports) = fs::read_dir(&broot) {
        for pe in ports.flatten() {
            let pname = pe.file_name().to_string_lossy().to_string();
            let Some(port) = pname.strip_prefix('p').and_then(|s| s.parse::<u16>().ok()) else { continue };
            let Ok(dbs) = fs::read_dir(pe.path()) else { continue };
            for de in dbs.flatten() {
                if !de.path().is_dir() { continue; }
                let db = de.file_name().to_string_lossy().to_string();
                let mut files = Vec::new();
                if let Ok(fsrd) = fs::read_dir(de.path()) {
                    for f in fsrd.flatten() {
                        let name = f.file_name().to_string_lossy().to_string();
                        if name.starts_with("full_") && name.ends_with(".bak") {
                            files.push((name, f.path(), file_epoch(&f.path())));
                        }
                    }
                }
                files.sort_by(|a, b| b.2.cmp(&a.2).then(b.0.cmp(&a.0)));
                let newest = files.first().map(|x| x.0.clone()).unwrap_or_default();
                for (name, path, epoch) in files {
                    out.push(BackupFileInfo {
                        name: name.clone(), kind: "FULL".into(), db: db.clone(), port,
                        size: file_size(&path), sha256: sha256_cached(&path), mtime: fmt_time(epoch), mtime_epoch: epoch,
                        node_presence: presence.clone(), source: "manual".into(), chain_id: format!("manual:{}:{}:{}", port, db, name),
                        protected: name == newest,
                    });
                }
            }
        }
    }
    out.sort_by(|a, b| b.mtime_epoch.cmp(&a.mtime_epoch).then(a.port.cmp(&b.port)).then(a.name.cmp(&b.name)));
    out
}

fn find_file_by_name(st: &AppState, name: &str, port: Option<u16>, db: Option<&str>) -> Option<(PathBuf, BackupFileInfo)> {
    if !valid_file(name) { return None; }
    let mut found: Option<(PathBuf, BackupFileInfo)> = None;
    for c in scan_sync_chains(st) {
        if let Some(p) = port { if c.port != p { continue; } }
        if let Some(d) = db { if c.db != d { continue; } }
        let newest_full = c.fulls.first().map(|x| x.0.clone()).unwrap_or_default();
        let chain_id = format!("{}:{}:{}", c.port, c.db, newest_full);
        let mut presence = HashMap::new();
        presence.insert(local_ip(), true);
        if let Some((n, path, epoch)) = c.fulls.iter().find(|x| x.0 == name) {
            found = Some((path.clone(), BackupFileInfo {
                name: n.clone(), kind: "FULL".into(), db: c.db.clone(), port: c.port, size: file_size(path),
                sha256: sha256_cached(path), mtime: fmt_time(*epoch), mtime_epoch: *epoch,
                node_presence: presence, source: "sync".into(), chain_id: chain_id.clone(), protected: *n == newest_full,
            }));
        } else if let Some((n, path, _, epoch)) = c.logs.iter().find(|x| x.0 == name) {
            found = Some((path.clone(), BackupFileInfo {
                name: n.clone(), kind: "LOG".into(), db: c.db.clone(), port: c.port, size: file_size(path),
                sha256: sha256_cached(path), mtime: fmt_time(*epoch), mtime_epoch: *epoch,
                node_presence: presence, source: "sync".into(), chain_id, protected: true,
            }));
            break;
        }
    }
    if found.is_some() { return found; }

    let broot = st.data_dir.join("backups");
    if let Ok(ports) = fs::read_dir(&broot) {
        for pe in ports.flatten() {
            let pname = pe.file_name().to_string_lossy().to_string();
            let Some(p) = pname.strip_prefix('p').and_then(|s| s.parse::<u16>().ok()) else { continue };
            if let Some(sel) = port { if sel != p { continue; } }
            let Ok(dbs) = fs::read_dir(pe.path()) else { continue };
            for de in dbs.flatten() {
                let d = de.file_name().to_string_lossy().to_string();
                if let Some(sel) = db { if sel != d { continue; } }
                let dir = de.path();
                if !dir.join(name).is_file() { continue; }
                let mut all_full = Vec::new();
                if let Ok(files) = fs::read_dir(&dir) {
                    for f in files.flatten() {
                        let n = f.file_name().to_string_lossy().to_string();
                        if n.starts_with("full_") && n.ends_with(".bak") { all_full.push((n, file_epoch(&f.path()))); }
                    }
                }
                all_full.sort_by(|a, b| b.1.cmp(&a.1).then(b.0.cmp(&a.0)));
                let newest = all_full.first().map(|x| x.0.clone()).unwrap_or_default();
                let path = dir.join(name);
                let epoch = file_epoch(&path);
                let mut presence = HashMap::new();
                presence.insert(local_ip(), true);
                return Some((path.clone(), BackupFileInfo {
                    name: name.to_string(), kind: "FULL".into(), db: d.clone(), port: p, size: file_size(&path),
                    sha256: sha256_cached(&path), mtime: fmt_time(epoch), mtime_epoch: epoch,
                    node_presence: presence, source: "manual".into(), chain_id: format!("manual:{}:{}:{}", p, d, name),
                    protected: name == newest,
                }));
            }
        }
    }
    None
}

pub async fn download(st: &Arc<AppState>, name: &str, port: Option<u16>, db: Option<&str>, offset: Option<u64>, len: Option<u64>) -> Result<Value, String> {
    if let Some(d) = db { if !crate::util::valid_db_name(d) { return Err("数据库名非法".into()); } }
    let Some((path, info)) = find_file_by_name(st, name, port, db) else { return Err(format!("备份文件不存在：{}", name)); };
    use std::io::{Seek, SeekFrom};
    let total = file_size(&path);
    let off = offset.unwrap_or(0).min(total);
    let want = len.unwrap_or(1 << 20).clamp(1, 4 << 20) as usize;
    let mut f = fs::File::open(&path).map_err(|e| format!("读取备份文件失败：{}", e))?;
    f.seek(SeekFrom::Start(off)).map_err(|e| format!("定位备份文件失败：{}", e))?;
    let mut buf = vec![0u8; want];
    let n = f.read(&mut buf).map_err(|e| format!("读取备份文件失败：{}", e))?;
    buf.truncate(n);
    let eof = off + n as u64 >= total;
    Ok(json!({
        "name": info.name, "size": n, "total": total, "sha256": info.sha256,
        "base64": crate::rpc::b64_encode(&buf), "eof": eof,
    }))
}

pub async fn delete_file(st: &Arc<AppState>, name: &str, port: Option<u16>, db: Option<&str>) -> Result<Value, String> {
    if let Some(d) = db { if !crate::util::valid_db_name(d) { return Err("数据库名非法".into()); } }
    let Some((path, info)) = find_file_by_name(st, name, port, db) else { return Err(format!("备份文件不存在：{}", name)); };
    if info.protected { return Err("该文件属于当前可用备份链或最新手工备份，受保护不可删除".into()); }
    if !path.starts_with(&st.data_dir) { return Err("非法文件路径".into()); }
    fs::remove_file(&path).map_err(|e| format!("删除失败：{}", e))?;
    let _ = st.push_log("warn", "backup", format!("删除备份文件 {}（实例端口 {}，库 {}）", name, info.port, info.db)).await;
    Ok(json!({ "ok": true, "name": name }))
}

/// 手工完整备份（COPY_ONLY，不破坏日志传送链），写入独立 backups 目录
pub async fn run_backup(st: &Arc<AppState>, port: u16, db: &str, kind: &str) -> Result<Value, String> {
    if !crate::util::valid_db_name(db) { return Err("数据库名非法".into()); }
    let kind = if kind.trim().is_empty() { "FULL".to_string() } else { kind.trim().to_ascii_uppercase() };
    if kind != "FULL" { return Err("当前备份引擎暂支持 FULL（COPY_ONLY）手工备份".into()); }
    let local = sync::local_ports(st).await;
    if !local.contains(&port) {
        return Err(format!("实例端口 {} 不属于本 agent 纳管的 SQL 实例", port));
    }
    let dbs = sync::user_databases_port(st, port).await?;
    if !dbs.iter().any(|d| d.eq_ignore_ascii_case(db)) { return Err(format!("数据库 {} 不存在或非用户库", db)); }
    let name = format!("full_{}.bak", now_ms());
    let host = st.data_dir.join("backups").join(format!("p{}", port)).join(db).join(&name);
    if let Some(p) = host.parent() { fs::create_dir_all(p).map_err(|e| format!("创建备份目录失败：{}", e))?; }
    let p = if crate::mssql::container_for_port(port).await.is_some() {
        let inner_dir = format!("/var/opt/mssql/hasync-backups/p{}/{}", port, db);
        crate::mssql::container_shell(port, &format!("mkdir -p {}", inner_dir)).await?;
        Paths { host: host.clone(), sql: format!("{}/{}", inner_dir, name), container: true }
    } else {
        let base = sync::sql_sep(st, port, "SET NOCOUNT ON; SELECT CONVERT(nvarchar(4000), SERVERPROPERTY('InstanceDefaultBackupPath'));", "").await
            .ok().map(|s| s.lines().last().unwrap_or("").trim().to_string())
            .filter(|s| !s.is_empty()).unwrap_or_else(|| host.parent().unwrap_or(Path::new(".")).display().to_string());
        let sql_path = PathBuf::from(base).join("hasync-backups").join(format!("p{}", port)).join(db).join(&name);
        if let Some(sp) = sql_path.parent() { fs::create_dir_all(sp).map_err(|e| format!("创建 SQL 备份目录失败：{}", e))?; }
        Paths { host: host.clone(), sql: sql_path.display().to_string(), container: false }
    };
    let stmt = format!("BACKUP DATABASE {} TO DISK = N'{}' WITH COPY_ONLY, CHECKSUM, INIT;", ident(db), q(&p.sql));
    if let Err(e) = sync::sql(st, port, &stmt).await { return Err(format!("完整备份失败：{}", e)); }
    sync::publish_to_host(port, &p).await?;
    let epoch = file_epoch(&host);
    let size = file_size(&host);
    let sha = sha256_cached(&host);
    let _ = st.push_log("info", "backup", format!("手工完整备份完成：库 {}（实例端口 {}），文件 {}，{} 字节", db, port, name, size)).await;
    let mut presence = HashMap::new();
    presence.insert(local_ip(), true);
    // 主节点完成备份后把文件分发到所有在线 agent，使每个节点都有可用的恢复源
    let acked = push_backup_to_peers(st, &host, port, db, &name, &sha).await;
    for a in acked { presence.insert(a, true); }
    let info = BackupFileInfo {
        name: name.clone(), kind: "FULL".into(), db: db.to_string(), port, size, sha256: sha,
        mtime: fmt_time(epoch), mtime_epoch: epoch, node_presence: presence,
        source: "manual".into(), chain_id: format!("manual:{}:{}:{}", port, db, name), protected: true,
    };
    Ok(json!({ "ok": true, "file": info }))
}

/// 接收其它 agent 分片推送的手工备份，落盘到本节点 backups 目录（catalog 读盘自动可见）。
pub async fn backup_push(st: &Arc<AppState>, params: &Value) -> Result<Value, String> {
    let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let db = params.get("db").and_then(|v| v.as_str()).unwrap_or("");
    let port = params.get("port").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
    let index = params.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    let total = params.get("total").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    let sha = params.get("sha256").and_then(|v| v.as_str()).unwrap_or("");
    let upload_id = params.get("uploadId").and_then(|v| v.as_str()).unwrap_or(sha);
    let chunk_b64 = params.get("chunk").and_then(|v| v.as_str()).unwrap_or("");
    let upload_ok = !upload_id.is_empty() && upload_id.len() <= 128 && upload_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if !valid_file(name) || !crate::util::valid_db_name(db) || port == 0 || total == 0 || total > 100_000 || !upload_ok || index >= total {
        return Err("backup.push 参数非法".into());
    }
    let chunk = crate::util::decode_b64(chunk_b64).map_err(|e| format!("分片解码失败：{}", e))?;
    let tmp = st.data_dir.join("backups").join(".incoming").join(safe_part(upload_id));
    fs::create_dir_all(&tmp).map_err(|e| format!("创建临时目录失败：{}", e))?;
    fs::write(tmp.join(format!("{:05}", index)), &chunk).map_err(|e| format!("写入分片失败：{}", e))?;
    if index + 1 < total { return Ok(json!({ "ok": true, "done": false })); }
    let merged = tmp.join("merged.tmp");
    let mut hasher = Sha256::new();
    let mut written = 0u64;
    {
        let out = fs::File::create(&merged).map_err(|e| format!("创建合并文件失败：{}", e))?;
        let mut w = BufWriter::with_capacity(256 * 1024, out);
        let mut buf = vec![0u8; 256 * 1024];
        for i in 0..total {
            let mut f = fs::File::open(tmp.join(format!("{:05}", i))).map_err(|e| format!("读取分片失败：{}", e))?;
            loop {
                let n = f.read(&mut buf).map_err(|e| format!("读取分片失败：{}", e))?;
                if n == 0 { break; }
                hasher.update(&buf[..n]);
                w.write_all(&buf[..n]).map_err(|e| format!("写入备份失败：{}", e))?;
                written += n as u64;
            }
        }
        w.flush().map_err(|e| format!("写入备份失败：{}", e))?;
        w.into_inner().map_err(|e| format!("写入备份失败：{}", e))?.sync_all().ok();
    }
    let digest = format!("{:x}", hasher.finalize());
    if !sha.is_empty() && !digest.eq_ignore_ascii_case(sha) {
        let _ = fs::remove_dir_all(&tmp);
        return Err("备份分片 SHA256 校验失败".into());
    }
    let dest_dir = st.data_dir.join("backups").join(format!("p{}", port)).join(db);
    fs::create_dir_all(&dest_dir).map_err(|e| format!("创建备份目录失败：{}", e))?;
    let dest = dest_dir.join(name);
    fs::rename(&merged, &dest).map_err(|e| format!("写入备份失败：{}", e))?;
    let _ = fs::remove_dir_all(&tmp);
    let _ = st.push_log("info", "backup", format!("接收其它节点分发的备份 {}（库 {}，端口 {}，{} 字节）", name, db, port, written)).await;
    Ok(json!({ "ok": true, "done": true, "file": name, "size": written }))
}

/// 把本机手工备份分片推送到所有在线 agent；返回确认接收的节点集合。
async fn push_backup_to_peers(st: &Arc<AppState>, host: &Path, port: u16, db: &str, name: &str, sha: &str) -> HashSet<String> {
    let mut acked = HashSet::new();
    let peers: Vec<(String, u16)> = {
        let c = st.cluster.read().await;
        let me = local_ip();
        c.nodes.iter().filter(|n| n.online && n.ip != me)
            .map(|n| (n.ip.clone(), if n.agent_port > 0 { n.agent_port } else { 18630 }))
            .collect()
    };
    if peers.is_empty() { return acked; }
    const CHUNK: usize = 1 << 20;
    let file_len = match fs::metadata(host) { Ok(m) => m.len(), Err(_) => return acked };
    let total = (((file_len + CHUNK as u64 - 1) / CHUNK as u64).max(1)) as usize;
    let client = match crate::security::https_builder().build() { Ok(c) => c, Err(_) => return acked };
    for (ip, ap) in peers {
        let url = format!("https://{}:{}/rpc", ip, ap);
        let Ok(mut f) = fs::File::open(host) else { continue; };
        let mut ok = true;
        for i in 0..total {
            let mut part = vec![0u8; CHUNK];
            let mut filled = 0usize;
            while filled < CHUNK {
                match f.read(&mut part[filled..]) {
                    Ok(0) => break,
                    Ok(n) => filled += n,
                    Err(_) => { ok = false; break; }
                }
            }
            if !ok { break; }
            part.truncate(filled);
            let body = json!({ "method": "backup.push", "params": {
                "name": name, "port": port, "db": db, "index": i, "total": total,
                "chunk": crate::util::b64_encode(&part), "sha256": sha, "uploadId": sha
            }});
            match client.post(&url).json(&body).send().await {
                Ok(r) => match r.json::<Value>().await {
                    Ok(v) if v.get("error").is_none() => {},
                    _ => { ok = false; break; }
                },
                Err(_) => { ok = false; break; }
            }
        }
        if ok { acked.insert(format!("{}:{}", ip, ap)); }
    }
    acked
}

/// 时间无关的旧链清理：保留最后一次完整备份及其后的全部日志，之前的旧完整备份/旧日志直接删除。
/// 返回被删除的文件名列表。
pub(crate) fn prune_chain_dir(dir: &Path) -> Vec<String> {
    prune_chain_dir_impl(dir, None)
}

/// 把旧链文件移动到回收目录（保留相对文件名）而不是直接删除；移动失败时保留原文件。
fn prune_chain_dir_move(dir: &Path, trash: &Path) -> Vec<String> {
    prune_chain_dir_impl(dir, Some(trash))
}

fn prune_chain_dir_impl(dir: &Path, trash: Option<&Path>) -> Vec<String> {
    let mut fulls: Vec<(String, PathBuf, i64)> = Vec::new();
    let mut logs: Vec<(String, PathBuf, i64)> = Vec::new();
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            let p = e.path();
            if n.starts_with("full_") && n.ends_with(".bak") {
                let ep = file_epoch(&p);
                fulls.push((n, p, ep));
            } else if n.starts_with("log_") && n.ends_with(".trn") {
                let ep = file_epoch(&p);
                logs.push((n, p, ep));
            }
        }
    }
    if fulls.is_empty() { return Vec::new(); }
    fulls.sort_by(|a, b| b.2.cmp(&a.2).then(b.0.cmp(&a.0)));
    let full_name = fulls[0].0.clone();
    let full_epoch = fulls[0].2;
    let mut removed = Vec::new();
    let mut discard = |name: &str, path: &Path| -> bool {
        if let Some(t) = trash {
            if fs::create_dir_all(t).is_err() { return false; }
            fs::rename(path, t.join(name)).is_ok()
        } else {
            fs::remove_file(path).is_ok()
        }
    };
    for (name, path, _e) in fulls.iter().skip(1) {
        if name == &full_name { continue; }
        if discard(name, path) { removed.push(name.clone()); }
    }
    for (name, path, e) in logs.iter() {
        if *e < full_epoch && discard(name, path) { removed.push(name.clone()); }
    }
    removed
}

/// 只清理日期早于 keep_days 的回收目录。
fn purge_trash(st: &AppState, keep_days: i64) -> Vec<String> {
    let root = st.data_dir.join("backups").join(".trash");
    let days = keep_days.max(1);
    let cutoff = (chrono::Local::now() - chrono::Duration::days(days)).format("%Y%m%d").to_string();
    let mut purged = Vec::new();
    let Ok(rd) = fs::read_dir(&root) else { return purged };
    for e in rd.flatten() {
        if !e.path().is_dir() { continue; }
        let name = e.file_name().to_string_lossy().to_string();
        if name.len() == 8 && name.chars().all(|c| c.is_ascii_digit()) && name < cutoff {
            if fs::remove_dir_all(e.path()).is_ok() { purged.push(name); }
        }
    }
    purged
}

/// 某实例端口/库最新一次同步链完整备份的时间（用于 30 天自动全量判定）。
pub(crate) fn latest_sync_full_epoch(st: &AppState, port: u16, db: &str) -> Option<i64> {
    scan_sync_chains(st).into_iter()
        .find(|c| c.port == port && c.db == db)
        .and_then(|c| c.fulls.first().map(|x| x.2))
}

/// 自动清理：只处理被新链取代的旧同步链，不碰手工备份；手工清理延迟删除的回收站在此按 14 天清理。
pub async fn cleanup_auto(st: &Arc<AppState>) -> Result<Value, String> {
    let mut removed = Vec::new();
    for c in scan_sync_chains(st) {
        removed.extend(prune_chain_dir(&c.dir));
    }
    let purged = purge_trash(st, 14);
    if !removed.is_empty() || !purged.is_empty() {
        let _ = st.push_log("info", "backup", format!("自动清理旧同步链文件 {} 个，清空回收站目录 {} 个：{}", removed.len(), purged.len(), removed.join(", "))).await;
    }
    Ok(json!({ "ok": true, "removed": removed, "purgedTrash": purged }))
}

/// 手工清理：只处理手工备份目录，旧链文件移入 backups/.trash/YYYYMMDD 隔离，回收站保留 keep_days 天后再删除。
pub async fn cleanup(st: &Arc<AppState>, keep_days: i64) -> Result<Value, String> {
    let day = chrono::Local::now().format("%Y%m%d").to_string();
    let trash_root = st.data_dir.join("backups").join(".trash").join(&day);
    let mut removed = Vec::new();
    // 手工备份目录 data_dir/backups/p{port}/{db}
    let broot = st.data_dir.join("backups");
    if let Ok(ports) = fs::read_dir(&broot) {
        for pe in ports.flatten() {
            if !pe.file_name().to_string_lossy().starts_with('p') { continue; }
            let Ok(dbs) = fs::read_dir(pe.path()) else { continue };
            for de in dbs.flatten() {
                if !de.path().is_dir() { continue; }
                let dest = trash_root.join(pe.file_name()).join(de.file_name());
                removed.extend(prune_chain_dir_move(&de.path(), &dest));
            }
        }
    }
    let purged = purge_trash(st, keep_days);
    if !removed.is_empty() || !purged.is_empty() {
        let _ = st.push_log("info", "backup", format!("手工清理：隔离旧手工备份 {} 个（{} 天后自动删除），清空回收站目录 {} 个：{}", removed.len(), keep_days.max(1), purged.len(), removed.join(", "))).await;
    }
    Ok(json!({ "ok": true, "removed": removed, "purgedTrash": purged,
        "note": format!("旧手工备份已移入 backups/.trash/{}，保留 {} 天后自动删除；不触碰当前同步链", day, keep_days.max(1)) }))
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChainLog {
    pub name: String,
    pub seq: u64,
    pub mtime: String,
    pub epoch: i64,
    pub size: u64,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChainPlan {
    pub ready: bool,
    pub port: u16,
    pub db: String,
    pub earliest: String,
    pub latest: String,
    pub earliest_epoch: i64,
    pub latest_epoch: i64,
    pub target_time: String,
    pub actual_time: String,
    pub actual_epoch: i64,
    pub full_file: String,
    pub full_epoch: i64,
    pub full_size: u64,
    pub logs: Vec<ChainLog>,
    pub log_count: usize,
    pub total_logs: usize,
    pub use_stop_at: bool,
    pub reason: String,
}

fn plan_internal(st: &AppState, db: &str, port: Option<u16>, target_time: Option<&str>) -> Result<ChainPlan, String> {
    let chains = scan_sync_chains(st);
    let mut candidates: Vec<SyncChain> = chains.into_iter().filter(|c| c.db.eq_ignore_ascii_case(db)).collect();
    if let Some(sel) = port { candidates.retain(|c| c.port == sel); }
    if candidates.is_empty() { return Err(format!("实例{}未找到数据库 {} 的同步备份链", port.map(|p| format!("端口 {}", p)).unwrap_or_default(), db)); }
    // 选择最新可用链（优先链完整的）
    candidates.sort_by_key(|c| {
        let st = chain_status(c);
        (!st.ready, -st.latest_epoch, c.port)
    });
    let c = candidates.remove(0);
    let Some(full) = c.fulls.first().cloned() else {
        return Err("没有可用完整备份，无法恢复到指定时间点".into());
    };
    let mut expect = 1u64;
    for (_, _, seq, _) in &c.logs {
        if *seq != expect { return Err(format!("日志链不连续：缺少或重复 seq {}（当前 {}）", expect, seq)); }
        expect += 1;
    }
    let earliest = full.2;
    let latest_epoch = c.logs.last().map(|x| x.3).unwrap_or(full.2);
    let target_epoch = match target_time {
        Some(s) if !s.trim().is_empty() => parse_time(s).ok_or_else(|| "目标时间格式不正确，应为 YYYY-MM-DD HH:MM:SS".to_string())?,
        _ => latest_epoch,
    };
    if target_epoch < earliest {
        return Err(format!("目标时间 {} 早于当前可用完整备份完成时间 {}", fmt_time(target_epoch), fmt_time(earliest)));
    }
    if target_epoch > latest_epoch {
        return Err(format!("目标时间 {} 晚于最新可用日志备份时间 {}", fmt_time(target_epoch), fmt_time(latest_epoch)));
    }
    let mut selected_names: Vec<(String, PathBuf, u64, i64)> = Vec::new();
    let (use_stop, actual_epoch) = if c.logs.is_empty() {
        (false, earliest)
    } else if target_epoch >= latest_epoch {
        selected_names = c.logs.clone();
        (false, latest_epoch)
    } else {
        let idx = c.logs.iter().position(|x| x.3 > target_epoch).unwrap_or(c.logs.len() - 1);
        selected_names = c.logs[..=idx].to_vec();
        (true, target_epoch)
    };
    let logs: Vec<ChainLog> = selected_names.iter().map(|(name, path, seq, epoch)| ChainLog {
        name: name.clone(), seq: *seq, mtime: fmt_time(*epoch), epoch: *epoch, size: file_size(path),
    }).collect();
    Ok(ChainPlan {
        ready: true, port: c.port, db: c.db.clone(),
        earliest: fmt_time(earliest), latest: fmt_time(latest_epoch),
        earliest_epoch: earliest, latest_epoch,
        target_time: fmt_time(target_epoch), actual_time: fmt_time(actual_epoch), actual_epoch,
        full_file: full.0.clone(), full_epoch: full.2, full_size: file_size(&full.1),
        logs, log_count: selected_names.len(), total_logs: c.logs.len(),
        use_stop_at: use_stop, reason: String::new(),
    })
}

pub async fn chain_plan(st: &Arc<AppState>, db: &str, port: Option<u16>, target_time: Option<&str>) -> Result<Value, String> {
    if !crate::util::valid_db_name(db) { return Err("数据库名非法".into()); }
    let plan = plan_internal(st, db, port, target_time)?;
    Ok(serde_json::to_value(plan).unwrap_or(json!({})))
}

async fn build_moves(st: &Arc<AppState>, port: u16, new_name: &str, full_sql_path: &str) -> Result<String, String> {
    let out = sync::sql_sep(st, port, &format!("RESTORE FILELISTONLY FROM DISK = N'{}';", q(full_sql_path)), "|").await?;
    let ddir = sync::sql_sep(st, port, "SET NOCOUNT ON; SELECT CONVERT(nvarchar(4000), SERVERPROPERTY('InstanceDefaultDataPath'));", "").await?
        .lines().last().unwrap_or("").trim().to_string();
    let ldir = sync::sql_sep(st, port, "SET NOCOUNT ON; SELECT CONVERT(nvarchar(4000), SERVERPROPERTY('InstanceDefaultLogPath'));", "").await?
        .lines().last().unwrap_or("").trim().to_string();
    if ddir.is_empty() && ldir.is_empty() { return Err("无法获取 SQL 实例默认数据/日志目录".into()); }
    let sep_for = |d: &str| -> &'static str { if d.contains('\\') || cfg!(windows) && d.contains(':') { "\\" } else { "/" } };
    let mut moves = String::new();
    for line in out.lines() {
        let cols: Vec<&str> = line.split('|').collect();
        if cols.len() < 3 { continue; }
        let logical = cols[0].trim();
        let kind = cols[2].trim();
        if logical.is_empty() { continue; }
        let (dir, ext) = match kind {
            "D" => (&ddir, ".mdf"),
            "L" => (&ldir, ".ldf"),
            _ => continue,
        };
        if dir.is_empty() { continue; }
        let file = format!("{}_{}{}", safe_part(new_name), safe_part(logical), ext);
        moves.push_str(&format!(", MOVE N'{}' TO N'{}{}{}'", q(logical), q(dir), sep_for(dir), q(&file)));
    }
    Ok(moves)
}

/// 校验当前恢复链（完整备份 + 选中日志）可读且校验和正确
pub async fn verify_latest(st: &Arc<AppState>, db: &str, port: Option<u16>) -> Result<String, String> {
    if !crate::util::valid_db_name(db) { return Err("数据库名非法".into()); }
    let plan = plan_internal(st, db, port, None)?;
    let p = plan.port;
    let files: Vec<String> = std::iter::once(plan.full_file.clone()).chain(plan.logs.iter().map(|l| l.name.clone())).collect();
    let total = files.len();
    for name in files {
        let fp = sync::paths(st, p, db, &name).await?;
        if !fp.host.is_file() { return Err(format!("校验失败，备份文件缺失：{}", name)); }
        sync::publish_to_sql(p, &fp).await?;
        sync::sql(st, p, &format!("RESTORE VERIFYONLY FROM DISK = N'{}' WITH CHECKSUM;", q(&fp.sql))).await
            .map_err(|e| format!("校验 {} 失败：{}", name, e))?;
    }
    Ok(format!("校验通过：完整备份 {} + 日志 {} 条（共 {} 个文件，实例端口 {}）", plan.full_file, plan.log_count, total, p))
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreHistoryItem {
    pub id: String,
    pub started_at: String,
    pub finished_at: String,
    pub duration_ms: u64,
    pub db: String,
    pub port: u16,
    pub new_name: String,
    pub target_time: String,
    pub actual_time: String,
    pub full_file: String,
    pub log_count: usize,
    pub ok: bool,
    pub error: String,
}

fn history_path(st: &AppState) -> PathBuf { st.data_dir.join("restore_history.json") }
fn load_history(st: &AppState) -> Vec<RestoreHistoryItem> {
    fs::read_to_string(history_path(st)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}
fn save_history(st: &AppState, entry: RestoreHistoryItem) {
    let mut list = load_history(st);
    list.push(entry);
    let len = list.len();
    if len > 100 { list.drain(0..len - 100); }
    if let Err(e) = crate::util::write_atomic(&history_path(st), serde_json::to_string_pretty(&list).unwrap_or_default().as_bytes()) {
        tracing::error!("保存恢复历史失败：{}", e);
    }
}
pub async fn restore_history(st: &Arc<AppState>) -> Value {
    let mut list = load_history(st);
    list.reverse();
    json!({ "items": list })
}

pub async fn restore_to_new_database(
    st: &Arc<AppState>, db: &str, port: Option<u16>, new_name: &str, target_time: Option<&str>,
) -> Result<Value, String> {
    if !crate::util::valid_db_name(db) { return Err("数据库名非法".into()); }
    let new_name = new_name.trim();
    if new_name.is_empty() { return Err("新数据库名不能为空".into()); }
    if new_name.len() > 60 || !new_name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') || !new_name.chars().next().map(|c| c.is_ascii_alphabetic()).unwrap_or(false) {
        return Err("新数据库名只允许字母、数字、下划线，且必须以字母开头（最长 60）".into());
    }
    if new_name.eq_ignore_ascii_case(db) { return Err("恢复到新库禁止使用原数据库名，避免覆盖原库".into()); }
    if ["master", "tempdb", "model", "msdb"].iter().any(|x| x.eq_ignore_ascii_case(new_name)) {
        return Err("新数据库名不能使用系统数据库名".into());
    }
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    let _guard = LOCK.get_or_init(|| Mutex::new(())).lock().await;

    let plan = plan_internal(st, db, port, target_time)?;
    let p = plan.port;
    let dbs_raw = sync::sql_sep(st, p, "SET NOCOUNT ON; SELECT name FROM sys.databases WHERE name IS NOT NULL;", "").await?;
    if dbs_raw.lines().any(|l| l.trim().eq_ignore_ascii_case(new_name)) {
        return Err(format!("目标实例中已存在数据库 {}，恢复到新库禁止覆盖已有数据库", new_name));
    }

    let started_str = fmt_time(now_epoch());
    let started = SystemTime::now();
    let id = format!("rst-{}-{}", now_ms(), crate::util::random_password(4).to_lowercase());
    let _ = st.push_log("info", "restore", format!(
        "开始恢复到新库 {}：源库 {}（实例端口 {}），目标时间 {}，完整备份 {}，选中日志 {} 条",
        new_name, db, p, plan.target_time, plan.full_file, plan.log_count)).await;

    let res: Result<Value, String> = async {
        let full_p = sync::paths(st, p, db, &plan.full_file).await?;
        if !full_p.host.is_file() { return Err(format!("完整备份文件缺失：{}", plan.full_file)); }
        sync::publish_to_sql(p, &full_p).await?;
        let moves = build_moves(st, p, new_name, &full_p.sql).await?;
        let stmt = format!("RESTORE DATABASE {} FROM DISK = N'{}' WITH NORECOVERY, CHECKSUM{};", ident(new_name), q(&full_p.sql), moves);
        sync::sql(st, p, &stmt).await?;

        for (i, log) in plan.logs.iter().enumerate() {
            let lp = sync::paths(st, p, db, &log.name).await?;
            if !lp.host.is_file() { return Err(format!("日志备份文件缺失：{}", log.name)); }
            sync::publish_to_sql(p, &lp).await?;
            let last = i + 1 == plan.logs.len();
            let opts = if last {
                if plan.use_stop_at {
                    format!("STOPAT = N'{}', RECOVERY, CHECKSUM", q(&plan.target_time))
                } else { "RECOVERY, CHECKSUM".into() }
            } else { "NORECOVERY, CHECKSUM".into() };
            let stmt = format!("RESTORE LOG {} FROM DISK = N'{}' WITH {};", ident(new_name), q(&lp.sql), opts);
            sync::sql(st, p, &stmt).await?;
        }
        if plan.logs.is_empty() {
            sync::sql(st, p, &format!("RESTORE DATABASE {} WITH RECOVERY;", ident(new_name))).await?;
        }
        let state = sync::sql_sep(st, p, &format!("SET NOCOUNT ON; SELECT state_desc FROM sys.databases WHERE name=N'{}';", q(new_name)), "").await?;
        if !state.to_ascii_uppercase().contains("ONLINE") {
            return Err(format!("恢复后数据库 {} 状态异常：{}", new_name, state.trim()));
        }
        let elapsed = started.elapsed().map(|d| d.as_millis() as u64).unwrap_or(0);
        let finished = fmt_time(now_epoch());
        let item = RestoreHistoryItem {
            id: id.clone(), started_at: started_str.clone(), finished_at: finished.clone(), duration_ms: elapsed,
            db: db.to_string(), port: p, new_name: new_name.to_string(), target_time: plan.target_time.clone(),
            actual_time: plan.actual_time.clone(), full_file: plan.full_file.clone(), log_count: plan.log_count,
            ok: true, error: String::new(),
        };
        save_history(st, item);
        let _ = st.push_log("info", "restore", format!(
            "恢复到新库完成：{}（实例端口 {}），目标时间 {}，应用日志 {} 条，耗时 {} ms",
            new_name, p, plan.target_time, plan.log_count, elapsed)).await;
        Ok(json!({
            "ok": true, "newDb": new_name, "port": p, "targetTime": plan.target_time,
            "actualTime": plan.actual_time, "fullFile": plan.full_file, "logCount": plan.log_count,
            "durationMs": elapsed, "startedAt": started_str, "finishedAt": finished,
        }))
    }.await;

    match res {
        Ok(v) => Ok(v),
        Err(e) => {
            // 只清理本次尝试创建的新库，绝不触碰原库
            let cleanup = format!(
                "IF DB_ID(N'{n}') IS NOT NULL BEGIN ALTER DATABASE {i} SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE {i}; END",
                n = q(new_name), i = ident(new_name));
            let _ = sync::sql(st, p, &cleanup).await;
            let elapsed = started.elapsed().map(|d| d.as_millis() as u64).unwrap_or(0);
            let finished = fmt_time(now_epoch());
            save_history(st, RestoreHistoryItem {
                id: id.clone(), started_at: started_str, finished_at: finished, duration_ms: elapsed,
                db: db.to_string(), port: p, new_name: new_name.to_string(), target_time: plan.target_time.clone(),
                actual_time: String::new(), full_file: plan.full_file.clone(), log_count: plan.log_count,
                ok: false, error: e.clone(),
            });
            let _ = st.push_log("error", "restore", format!("恢复到新库 {} 失败（原库未改动，已清理临时新库）：{}", new_name, e)).await;
            Err(format!("恢复到新库失败：{}", e))
        }
    }
}
