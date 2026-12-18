//! 维护计划：定时备份、索引维护、日志维护、DBCC、备份校验、清理。
//! 任务只在当前主节点执行；故障切换时不跨节点续跑，新主只接管后续到期任务。

use std::fs;
use std::sync::{Arc, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{Local, TimeZone};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::Mutex;

use crate::rpc::AppState;
use crate::sync;

fn now_epoch() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}
fn fmt_time(epoch: i64) -> String {
    if epoch <= 0 { return String::new(); }
    Local.timestamp_opt(epoch, 0).single().map(|d| d.format("%Y-%m-%d %H:%M:%S").to_string()).unwrap_or_default()
}
fn q(s: &str) -> String { s.replace('\'', "''") }
fn ident(s: &str) -> String { format!("[{}]", s.replace(']', "]]")) }

pub const KINDS: [&str; 6] = ["backup_full", "index", "log", "dbcc", "backup_verify", "cleanup"];

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MaintenancePlan {
    #[serde(default)] pub id: String,
    #[serde(default)] pub name: String,
    #[serde(default)] pub kind: String,
    #[serde(default)] pub enabled: bool,
    #[serde(default)] pub port: u16,
    #[serde(default)] pub db: String,
    #[serde(default = "default_interval")] pub interval_min: u64,
    #[serde(default)] pub options: Value,
    #[serde(default)] pub created_at: String,
    #[serde(default)] pub last_run_at: String,
    #[serde(default)] pub last_run_epoch: i64,
    #[serde(default)] pub last_status: String,
    #[serde(default)] pub last_result: String,
    #[serde(default)] pub last_duration_ms: u64,
}
fn default_interval() -> u64 { 60 }

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MaintHistory {
    pub id: String,
    pub plan_id: String,
    pub plan_name: String,
    pub kind: String,
    pub port: u16,
    pub db: String,
    pub trigger: String,
    pub started_at: String,
    pub finished_at: String,
    pub duration_ms: u64,
    pub ok: bool,
    pub message: String,
}

fn plans_path(st: &AppState) -> std::path::PathBuf { st.data_dir.join("maintenance.json") }
fn history_path(st: &AppState) -> std::path::PathBuf { st.data_dir.join("maintenance_history.json") }

pub fn load_plans(st: &AppState) -> Vec<MaintenancePlan> {
    fs::read_to_string(plans_path(st)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}
fn save_plans(st: &AppState, plans: &[MaintenancePlan]) {
    if let Err(e) = crate::util::write_atomic(&plans_path(st), serde_json::to_string_pretty(plans).unwrap_or_default().as_bytes()) {
        tracing::error!("save maintenance plans failed: {}", e);
    }
}
fn load_history(st: &AppState) -> Vec<MaintHistory> {
    fs::read_to_string(history_path(st)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}
fn save_history(st: &AppState, item: MaintHistory) {
    let mut list = load_history(st);
    list.push(item);
    let len = list.len();
    if len > 200 { list.drain(0..len - 200); }
    if let Err(e) = crate::util::write_atomic(&history_path(st), serde_json::to_string_pretty(&list).unwrap_or_default().as_bytes()) {
        tracing::error!("save maintenance history failed: {}", e);
    }
}

pub fn validate_plan(p: &mut MaintenancePlan) -> Result<(), String> {
    p.name = p.name.trim().to_string();
    p.db = p.db.trim().to_string();
    p.kind = p.kind.trim().to_string();
    if p.name.is_empty() { p.name = format!("{} {}", kind_label(&p.kind), p.db); }
    if !KINDS.contains(&p.kind.as_str()) { return Err(format!("不支持的维护任务类型：{}", p.kind)); }
    if p.db.is_empty() && p.kind != "cleanup" { return Err("缺少数据库名".into()); }
    if !p.db.is_empty() && !crate::util::valid_db_name(&p.db) { return Err("invalid db name".into()); }
    if p.interval_min < 1 { return Err("执行周期至少 1 分钟".into()); }
    if p.interval_min > 60 * 24 * 30 { return Err("执行周期不能超过 30 天".into()); }
    if p.id.is_empty() { p.id = format!("maint-{}-{}", now_epoch(), crate::util::random_password(4).to_lowercase()); }
    if p.created_at.is_empty() { p.created_at = fmt_time(now_epoch()); }
    if p.last_run_epoch == 0 { p.last_run_epoch = now_epoch(); p.last_run_at = fmt_time(p.last_run_epoch); }
    p.last_status = if p.enabled { "idle".into() } else { "disabled".into() };
    Ok(())
}

pub fn kind_label(kind: &str) -> &'static str {
    match kind {
        "backup_full" => "数据备份",
        "index" => "索引维护",
        "log" => "日志维护",
        "dbcc" => "完整性检查",
        "backup_verify" => "备份校验",
        "cleanup" => "过期清理",
        _ => "维护任务",
    }
}

pub fn list(st: &AppState) -> Vec<MaintenancePlan> { load_plans(st) }

pub async fn local_save(st: &Arc<AppState>, mut p: MaintenancePlan) -> Result<MaintenancePlan, String> {
    validate_plan(&mut p)?;
    let mut list = load_plans(st);
    if let Some(existing) = list.iter().find(|x| x.id == p.id) {
        if p.last_run_epoch == 0 || p.last_run_epoch == now_epoch() { p.last_run_epoch = existing.last_run_epoch; p.last_run_at = existing.last_run_at.clone(); }
    }
    if let Some(i) = list.iter().position(|x| x.id == p.id) { list[i] = p.clone(); } else { list.push(p.clone()); }
    save_plans(st, &list);
    let _ = st.push_log("info", "maintenance", format!("保存维护计划「{}」（{}，库 {}，每 {} 分钟）", p.name, kind_label(&p.kind), p.db, p.interval_min)).await;
    Ok(p)
}

pub async fn local_delete(st: &Arc<AppState>, id: &str) -> Result<(), String> {
    let mut list = load_plans(st);
    let before = list.len();
    let removed: Vec<MaintenancePlan> = list.iter().filter(|x| x.id == id).cloned().collect();
    list.retain(|x| x.id != id);
    if list.len() == before { return Err("维护计划不存在".into()); }
    save_plans(st, &list);
    if let Some(p) = removed.first() {
        let _ = st.push_log("warn", "maintenance", format!("删除维护计划「{}」（{}）", p.name, kind_label(&p.kind))).await;
    }
    Ok(())
}

/// 维护计划只绑定集群+数据库，不绑定固定实例端口：
/// 运行时定位当前节点上“是主节点且承载该库”的 SQL 实例端口。旧计划显式填了端口且仍是主节点时继续沿用。
async fn resolve_port(st: &Arc<AppState>, plan: &MaintenancePlan) -> Result<u16, String> {
    if plan.kind == "cleanup" {
        // 清理在任意节点执行，端口仅用于轮转本机 SQL 错误日志
        return Ok(if plan.port != 0 { plan.port } else { sync::local_port(st).await });
    }
    if plan.port != 0 && sync::leader_for_port(st, plan.port).await {
        return Ok(plan.port);
    }
    for p in sync::local_ports(st).await {
        if !sync::leader_for_port(st, p).await { continue; }
        if plan.db.is_empty() { return Ok(p); }
        if let Ok(dbs) = sync::user_databases_port(st, p).await {
            if dbs.iter().any(|d| d.eq_ignore_ascii_case(&plan.db)) { return Ok(p); }
        }
    }
    Err(format!("当前节点没有承载数据库 {} 的主实例，跳过维护任务（不主动切主）", plan.db))
}

async fn exec_task(st: &Arc<AppState>, plan: &MaintenancePlan, port: u16) -> Result<String, String> {
    let db = plan.db.as_str();
    match plan.kind.as_str() {
        "backup_full" => {
            let r = crate::backup::run_backup(st, port, db, "FULL").await?;
            let name = r.get("file").and_then(|f| f.get("name")).and_then(|x| x.as_str()).unwrap_or("");
            Ok(format!("完整备份完成：{}", name))
        }
        "index" => {
            if !sync::leader_for_port(st, port).await { return Err("当前实例不是主节点，跳过索引维护".into()); }
            let out = sync::sql_sep(st, port, &format!(
                "USE {}; SET NOCOUNT ON; SELECT TOP 20 CONCAT(OBJECT_SCHEMA_NAME(i.object_id),'|',OBJECT_NAME(i.object_id),'|',i.name,'|',CAST(ROUND(s.avg_fragmentation_in_percent,2) AS varchar(20)),'|',s.page_count) \
                 FROM sys.dm_db_index_physical_stats(DB_ID(), NULL, NULL, NULL, 'LIMITED') s \
                 JOIN sys.indexes i ON i.object_id=s.object_id AND i.index_id=s.index_id \
                 WHERE i.index_id > 0 AND i.name IS NOT NULL AND s.page_count > 32 AND s.avg_fragmentation_in_percent > 10 \
                 ORDER BY s.avg_fragmentation_in_percent DESC;", ident(db)), "|").await?;
            let mut done = 0usize;
            for line in out.lines() {
                let cols: Vec<&str> = line.split('|').collect();
                if cols.len() < 5 { continue; }
                let (schema, table, idx, frag) = (cols[0].trim(), cols[1].trim(), cols[2].trim(), cols[3].trim());
                if schema.is_empty() || table.is_empty() || idx.is_empty() { continue; }
                let f: f64 = frag.parse().unwrap_or(0.0);
                let op = if f >= 30.0 { "REBUILD WITH (MAXDOP = 2)" } else { "REORGANIZE" };
                let stmt = format!("USE {}; ALTER INDEX {} ON {}.{} {}; UPDATE STATISTICS {}.{} WITH SAMPLE 20 PERCENT;",
                    ident(db), ident(idx), ident(schema), ident(table), op, ident(schema), ident(table));
                sync::sql(st, port, &stmt).await?;
                done += 1;
            }
            Ok(format!("索引维护完成：检查到 {} 个碎片索引并处理（阈值 10%，≥30% REBUILD，其余 REORGANIZE；从库不执行）", done))
        }
        "log" => {
            if !sync::leader_for_port(st, port).await { return Err("当前实例不是主节点，跳过日志维护".into()); }
            let usage_out = sync::sql_sep(st, port, &format!(
                "USE {}; SET NOCOUNT ON; SELECT CAST(CAST(used_log_space_in_percent AS decimal(6,2)) AS varchar(20)) \
                 FROM sys.dm_db_log_space_usage;", ident(db)), "").await?;
            let pct: f64 = usage_out.lines().last().unwrap_or("0").trim().parse().unwrap_or(0.0);
            let threshold: f64 = plan.options.get("thresholdPct").and_then(|v| v.as_f64()).unwrap_or(70.0);
            let target_mb: i64 = plan.options.get("targetMb").and_then(|v| v.as_i64()).unwrap_or(64);
            let mut actions = vec![format!("日志使用率 {:.2}%（阈值 {:.0}%）", pct, threshold)];
            if pct >= threshold {
                let recent_backup = {
                    let s = sync::state_for(st, port).await;
                    s.running && s.last_backup_at > 0 && now_epoch() - s.last_backup_at <= 60
                };
                if recent_backup {
                    let logname = sync::sql_sep(st, port, &format!(
                        "USE {}; SET NOCOUNT ON; SELECT TOP 1 name FROM sys.database_files WHERE type_desc='LOG';", ident(db)), "").await?;
                    let lg = logname.lines().last().unwrap_or("").trim().to_string();
                    if !lg.is_empty() {
                        let stmt = format!("USE {}; CHECKPOINT; DBCC SHRINKFILE (N'{}', {});", ident(db), q(&lg), target_mb.clamp(8, 102400));
                        sync::sql(st, port, &stmt).await?;
                        actions.push(format!("已执行 CHECKPOINT 并收缩日志文件 {} 至 {}MB", lg, target_mb));
                    }
                } else {
                    actions.push("未检测到最近 60 秒内的同步日志备份，跳过日志收缩以保护恢复链".into());
                }
            }
            let _ = sync::sql(st, port, "sp_cycle_errorlog;").await;
            actions.push("SQL 错误日志已轮转".into());
            Ok(actions.join("；"))
        }
        "dbcc" => {
            if !sync::leader_for_port(st, port).await { return Err("当前实例不是主节点，跳过完整性检查".into()); }
            sync::sql(st, port, &format!("DBCC CHECKDB ({}) WITH NO_INFOMSGS, PHYSICAL_ONLY;", ident(db))).await?;
            Ok("DBCC CHECKDB（PHYSICAL_ONLY）完成，未报告错误".into())
        }
        "backup_verify" => {
            let msg = crate::backup::verify_latest(st, db, Some(port)).await?;
            Ok(msg)
        }
        "cleanup" => {
            let r = crate::backup::cleanup(st, 0).await?;
            let removed = r.get("removed").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0);
            let _ = sync::sql(st, port, "sp_cycle_errorlog;").await;
            Ok(format!("清理旧链文件 {} 个（保留最后一次完整备份及其后的全部日志）；SQL 错误日志已轮转", removed))
        }
        _ => Err("不支持的维护任务类型".into()),
    }
}

/// 串行化维护任务与自动全量，避免并发触发。
static RUN_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

/// 超过 30 天未产生新的全量基线则自动重建全量（仅当前主节点、仅同步库）。
const AUTO_FULL_MAX_AGE_SEC: i64 = 30 * 24 * 3600;

async fn auto_full_guard(st: &Arc<AppState>) {
    let _guard = RUN_LOCK.get_or_init(|| Mutex::new(())).lock().await;
    let ports = sync::local_ports(st).await;
    for port in ports {
        if !sync::leader_for_port(st, port).await { continue; }
        let dbs = match sync::user_databases_port(st, port).await { Ok(v) => v, Err(_) => continue };
        let synced: Vec<String> = sync::current_at(st, Some(port)).await.databases;
        for db in dbs {
            if !synced.iter().any(|d| d.eq_ignore_ascii_case(&db)) { continue; }
            let latest = crate::backup::latest_sync_full_epoch(st, port, &db);
            let need = match latest { None => true, Some(e) => now_epoch() - e >= AUTO_FULL_MAX_AGE_SEC };
            if !need { continue; }
            match sync::rebaseline_db(st, port, &db).await {
                Ok(()) => { let _ = st.push_log("info", "maintenance", format!("自动全量备份：实例端口 {} 数据库 {} 已重建全量基线（30 天周期）", port, db)).await; }
                Err(e) => { let _ = st.push_log("warn", "maintenance", format!("自动全量备份失败：实例端口 {} 数据库 {}：{}", port, db, e)).await; }
            }
        }
    }
}

pub async fn run_plan(st: &Arc<AppState>, id: &str, trigger: &str) -> Result<Value, String> {
    let _guard = RUN_LOCK.get_or_init(|| Mutex::new(())).lock().await;
    let mut list = load_plans(st);
    let Some(idx) = list.iter().position(|x| x.id == id) else { return Err("维护计划不存在".into()); };
    let mut plan = list[idx].clone();
    let port = resolve_port(st, &plan).await?;
    let started_epoch = now_epoch();
    let started = SystemTime::now();
    let started_str = fmt_time(started_epoch);
    let _ = st.push_log("info", "maintenance", format!("开始维护计划「{}」（{}，实例端口 {}，库 {}）", plan.name, kind_label(&plan.kind), port, plan.db)).await;
    let (ok, msg) = match exec_task(st, &plan, port).await {
        Ok(m) => (true, m),
        Err(e) => (false, e),
    };
    let elapsed = started.elapsed().map(|d| d.as_millis() as u64).unwrap_or(0);
    let finished = fmt_time(now_epoch());
    plan.last_run_epoch = started_epoch;
    plan.last_run_at = started_str.clone();
    plan.last_status = if ok { "success".into() } else { "error".into() };
    plan.last_result = msg.clone();
    plan.last_duration_ms = elapsed;
    list[idx] = plan.clone();
    save_plans(st, &list);
    save_history(st, MaintHistory {
        id: format!("mh-{}-{}", now_epoch(), crate::util::random_password(3).to_lowercase()),
        plan_id: plan.id.clone(), plan_name: plan.name.clone(), kind: plan.kind.clone(), port, db: plan.db.clone(),
        trigger: trigger.to_string(), started_at: started_str, finished_at: finished, duration_ms: elapsed, ok, message: msg.clone(),
    });
    let _ = st.push_log(if ok { "info" } else { "error" }, "maintenance", format!(
        "维护计划「{}」执行{}（{} ms）：{}", plan.name, if ok { "成功" } else { "失败" }, elapsed, msg)).await;
    Ok(json!({ "ok": ok, "message": msg, "plan": plan, "durationMs": elapsed }))
}

pub async fn history(st: &AppState) -> Value {
    let mut list = load_history(st);
    list.reverse();
    json!({ "items": list })
}

pub async fn spawn_scheduler(st: Arc<AppState>) {
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(10));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_auto = 0i64;
    let mut last_cleanup = 0i64;
    loop {
        interval.tick().await;
        let c = st.cluster.read().await;
        if c.phase != crate::model::Phase::Operational { continue; }
        drop(c);
        // 自动全量：主节点每 5 分钟巡检一次，最新全量超过 30 天（或缺失）则重建基线，控制 PITR 日志链长度
        let now = now_epoch();
        if now - last_auto >= 300 {
            last_auto = now;
            auto_full_guard(&st).await;
        }
        if now - last_cleanup >= 86400 {
            last_cleanup = now;
            match crate::backup::cleanup_auto(&st).await {
                Ok(_) => {}
                Err(e) => { tracing::warn!("auto backup cleanup failed: {}", e); }
            }
        }
        let plans = load_plans(&st);
        for p in plans {
            if !p.enabled { continue; }
            if now_epoch() - p.last_run_epoch < (p.interval_min * 60) as i64 { continue; }
            if p.kind != "cleanup" && resolve_port(&st, &p).await.is_err() { continue; }
            if let Err(e) = run_plan(&st, &p.id, "schedule").await {
                let _ = st.push_log("warn", "maintenance", format!("计划「{}」未执行：{}", p.name, e)).await;
            }
        }
    }
}
