use serde::{Deserialize, Serialize};

pub type NodeId = String;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    Unpaired,
    Paired,
    Deploying,
    Operational,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Primary,
    Secondary,
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HaNode {
    pub id: NodeId,
    pub hostname: String,
    pub ip: String,
    pub os: String,
    pub agent_version: String,
    pub mssql_version: String,
    /// 本机是否已装好 MSSQL（未部署 → 控制台显示“未部署”+部署按钮）
    #[serde(default)]
    pub mssql_deployed: bool,
    pub phase: Phase,
    pub role: Role,
    pub lag_sec: u64,
    pub online: bool,
    #[serde(default)]
    pub is_leader: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClusterStatus {
    pub cluster_id: String,
    /// 创建集群时填写的显示名（同步到全网）
    #[serde(default)]
    pub cluster_name: String,
    /// 是否设置了集群密码（控制台决定是否弹密码门禁）
    #[serde(default)]
    pub has_password: bool,
    pub phase: Phase,
    pub term: u64,
    pub leader_id: Option<NodeId>,
    pub vip_rw: String,
    pub vip_ro: String,
    pub nodes: Vec<HaNode>,
}

/// 磁盘持久化的集群配置（data/cluster.json）：建集群保存，join 时被同步覆盖
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClusterMeta {
    #[serde(default)]
    pub cluster_id: String,
    #[serde(default)]
    pub cluster_name: String,
    #[serde(default)]
    pub password_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupPlan {
    pub plan_id: String,
    pub version: u64,
    pub full_cron: String,
    pub diff_hours: u64,
    pub log_sec: u64,
    pub retain_full: u64,
    pub retain_diff: u64,
    pub retain_log: u64,
    pub bandwidth_mbps: u64,
}

impl Default for BackupPlan {
    fn default() -> Self {
        Self {
            plan_id: "bizdb-01".into(),
            version: 1,
            full_cron: "0 2 * * *".into(),
            diff_hours: 4,
            log_sec: 10,
            retain_full: 7,
            retain_diff: 12,
            retain_log: 288,
            bandwidth_mbps: 200,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupFile {
    pub name: String,
    pub kind: String,
    pub size: u64,
    pub sha256: String,
    /// 备份时间，如 2026-12-12 02:00:00
    #[serde(default)]
    pub mtime: String,
    pub node_presence: std::collections::HashMap<NodeId, bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcRequest {
    pub method: String,
    #[serde(default)]
    pub params: serde_json::Value,
}

/// precheck 单项：ok=false + fatal=true 为硬失败（阻断安装），其余只告警
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrecheckItem {
    pub id: String,
    pub ok: bool,
    pub fatal: bool,
    pub detail: String,
}

/// precheck 报告：deploySelf/联合部署屏障先过此门禁，结果记入运行日志
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrecheckReport {
    pub ok: bool,
    pub items: Vec<PrecheckItem>,
    pub checked_at: String,
}
