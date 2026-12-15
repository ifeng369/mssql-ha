use serde::{Deserialize, Serialize};

pub type NodeId = String;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    Unpaired,
    Paired,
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
    /// 是否具备可用 MSSQL（加入节点时验证通过即置 true；控制台据此显示状态/开放切换）
    #[serde(default)]
    pub mssql_deployed: bool,
    /// 已验证的 MSSQL 实例（加入节点时按端口找到容器并验 SA 登录；密码不落盘不回传）
    #[serde(default)]
    pub mssql: Vec<MssqlCheck>,
    /// 本机 1433 是否在监听（agent 巡检写入；库停了/重装中即为 false，控制台显示“数据库未运行”）
    #[serde(default = "default_true")]
    pub db_running: bool,
    /// 最近一次 Ha 用户验证通过的时间（空 = 从未验证；重装库后需重新“初始化节点”）
    #[serde(default)]
    pub mssql_checked_at: String,
    pub phase: Phase,
    pub role: Role,
    #[serde(rename = "lagMs", default)]
    pub lag_ms: u64,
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

/// 加入节点时逐个验证的 MSSQL 实例：agent 按端口在本地找到容器并验指定Ha用户
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MssqlCheck {
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub container: String,
    #[serde(default = "default_login")]
    pub login: String,
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub version: String,
}

/// Ha用户缺省即 sa（老数据/只填端口密码时保持原行为）
pub fn default_login() -> String {
    "sa".into()
}

/// 老数据没有 dbRunning 字段，默认视为在运行（避免升级后误显示“数据库未运行”）
fn default_true() -> bool {
    true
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
    #[serde(default)]
    pub vip_rw: String,
    #[serde(default)]
    pub vip_ro: String,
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

/// 自动配置单步结果（SA 启用/密码/TCP/服务重启/防火墙逐项上报，密码不进 message）
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupStep {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub message: String,
}

/// MSSQL 自动配置报告：steps 全过且登录验证通过则 ok
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MssqlSetupReport {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub steps: Vec<SetupStep>,
    #[serde(default)]
    pub login: Option<MssqlCheck>,
    /// 实际使用的宿主机端口（端口占用时可能与请求端口不同）
    #[serde(default)]
    pub port: u16,
}

/// 本机发现的运行中数据库实例（原生 / Docker / Podman）
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DbInstance {
    #[serde(default)]
    pub id: String,
    /// native | docker | podman
    #[serde(default)]
    pub kind: String,
    /// docker | podman | ""（原生）
    #[serde(default)]
    pub runtime: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub ip: String,
    #[serde(default)]
    pub container_id: String,
    #[serde(default)]
    pub image: String,
    #[serde(default)]
    pub host_port: u16,
    #[serde(default = "default_container_port")]
    pub container_port: u16,
    #[serde(default)]
    pub running: bool,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub selectable: bool,
    #[serde(default)]
    pub note: String,
}

fn default_container_port() -> u16 {
    1433
}
