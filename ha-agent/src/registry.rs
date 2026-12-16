//! 宿主机共享的数据库实例归属注册表（同机多个 agent 共用，防止不同集群争抢/覆盖实例）。
//! Windows: %ProgramData%\MssqlHA\instances
//! Linux:   /var/lib/mssql-ha/instances

use std::fs::{self, OpenOptions};
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstanceOwner {
    pub instance_key: String,
    pub cluster_id: String,
    pub cluster_name: String,
    pub node_ip: String,
    #[serde(default)]
    pub agent_port: u16,
    pub updated_at: String,
}

pub fn registry_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        let base = std::env::var("ProgramData").unwrap_or_else(|_| "C:\\ProgramData".into());
        PathBuf::from(base).join("MssqlHA").join("instances")
    }
    #[cfg(not(target_os = "windows"))]
    {
        PathBuf::from("/var/lib/mssql-ha/instances")
    }
}

/// 实例稳定 key：类型 + 实例/容器名 + 宿主机端口
pub fn instance_key(kind: &str, name: &str, port: u16) -> String {
    let n = if name.trim().is_empty() { "default" } else { name.trim() };
    format!("{}:{}:{}", kind.to_lowercase(), n, port)
}

fn file_for(key: &str) -> PathBuf {
    let safe: String = key.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '_' }).collect();
    let short: String = crate::util::sha256_hex(key).chars().take(10).collect();
    registry_dir().join(format!("{}-{}.json", safe, short))
}

struct LockGuard(PathBuf);
impl Drop for LockGuard {
    fn drop(&mut self) { let _ = fs::remove_file(&self.0); }
}

fn lock() -> Result<LockGuard, String> {
    let dir = registry_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("创建实例注册目录失败：{}", e))?;
    let p = dir.join(".registry.lock");
    for _ in 0..100 {
        if OpenOptions::new().write(true).create_new(true).open(&p).is_ok() {
            return Ok(LockGuard(p));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    // 锁超时（残留锁）直接清理后继续，避免永久阻塞
    let _ = fs::remove_file(&p);
    Ok(LockGuard(p))
}

pub fn get(key: &str) -> Option<InstanceOwner> {
    let p = file_for(key);
    fs::read_to_string(p).ok().and_then(|s| serde_json::from_str(&s).ok())
}

pub fn list() -> Vec<InstanceOwner> {
    let mut out = Vec::new();
    if let Ok(rd) = fs::read_dir(registry_dir()) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) != Some("json") { continue; }
            if let Ok(s) = fs::read_to_string(&p) {
                if let Ok(o) = serde_json::from_str::<InstanceOwner>(&s) { out.push(o); }
            }
        }
    }
    out
}

/// 绑定实例归属到指定集群；已被其他集群占用则拒绝
pub fn claim(key: &str, cluster_id: &str, cluster_name: &str, node_ip: &str, agent_port: u16) -> Result<InstanceOwner, String> {
    if cluster_id.trim().is_empty() { return Err("集群 ID 为空，不能绑定实例".into()); }
    let _g = lock()?;
    if let Some(cur) = get(key) {
        if !cur.cluster_id.is_empty() && cur.cluster_id != cluster_id {
            return Err(format!("该实例已属于集群 {}，不能重复添加", if cur.cluster_name.is_empty() { &cur.cluster_id } else { &cur.cluster_name }));
        }
    }
    let owner = InstanceOwner {
        instance_key: key.to_string(),
        cluster_id: cluster_id.to_string(),
        cluster_name: cluster_name.to_string(),
        node_ip: node_ip.to_string(),
        agent_port,
        updated_at: chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
    };
    let dir = registry_dir();
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let p = file_for(key);
    let tmp = p.with_extension("tmp");
    fs::write(&tmp, serde_json::to_string_pretty(&owner).unwrap_or_default()).map_err(|e| e.to_string())?;
    fs::rename(&tmp, &p).map_err(|e| e.to_string())?;
    Ok(owner)
}

/// 释放实例归属（仅所属集群可释放）
pub fn release(key: &str, cluster_id: &str) -> Result<(), String> {
    let _g = lock()?;
    if let Some(cur) = get(key) {
        if !cur.cluster_id.is_empty() && cur.cluster_id != cluster_id {
            return Err("该实例属于其他集群，不能释放".into());
        }
    }
    let p = file_for(key);
    if p.exists() { fs::remove_file(p).map_err(|e| e.to_string())?; }
    Ok(())
}
