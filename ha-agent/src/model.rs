use serde::{Deserialize, Serialize};

pub type NodeId = String;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    Unpaired,
    #[default]
    Paired,
    Operational,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Primary,
    Secondary,
    #[default]
    Unknown,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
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
    /// 本节点数据库同步（日志传送）状态，由控制台合并各 agent 的上报
    #[serde(default)]
    pub sync_db: String,
    #[serde(default)]
    pub sync_channel: String,
    #[serde(default)]
    pub sync_state: String,
    #[serde(rename = "syncLagSec", default)]
    pub sync_lag_sec: u64,
    /// 所属设备 ID（同机单 agent）与实际 agent 端口
    #[serde(default)]
    pub device_id: String,
    #[serde(default)]
    pub instance_key: String,
    #[serde(default)]
    pub agent_port: u16,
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
    #[serde(default = "default_mask")]
    pub vip_mask: String,
    #[serde(default)]
    pub vip_gateway: String,
    pub nodes: Vec<HaNode>,
    /// 本机数据同步状态（日志传送）：从节点看 lag，主节点看最近日志备份
    #[serde(default)]
    pub sync: SyncState,
}

/// 数据同步状态：主节点按间隔做日志备份，从节点拉取并按顺序 RESTORE WITH STANDBY
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncState {
    /// 被同步的用户库（兼容旧字段：取第一个库）
    #[serde(default)]
    pub db: String,
    /// 全部同步库
    #[serde(default)]
    pub databases: Vec<String>,
    /// 各库独立同步状态
    #[serde(default)]
    pub items: Vec<SyncItem>,
    /// 通道：logship（日志传送）；保留 replication 供后续事务复制
    #[serde(default)]
    pub channel: String,
    /// 本机是否在同步链路中
    #[serde(default)]
    pub running: bool,
    /// 本机是否为主（日志源）
    #[serde(default)]
    pub is_primary: bool,
    /// 主节点：最近一次日志备份完成时间（unix 秒）
    #[serde(default)]
    pub last_backup_at: i64,
    /// 从节点：最近一次日志还原完成时间（unix 秒）
    #[serde(default)]
    pub last_restore_at: i64,
    /// 从节点：最近还原的日志文件名
    #[serde(default)]
    pub last_file: String,
    /// 主节点：已生成的日志序号；从节点：已还原的日志序号
    #[serde(rename = "seq", default)]
    pub seq: u64,
    /// 还原时该日志在主节点上已存在多少秒（真正 RPO 口径）
    #[serde(rename = "lagAtRestore", default)]
    pub lag_at_restore: u64,
    /// 当前延迟（秒）：lagAtRestore + 距今未再还原的时间
    #[serde(rename = "lagSec", default)]
    pub lag_sec: u64,
    /// 初始化是否完成（从节点已恢复全量+至少一个日志）
    #[serde(default)]
    pub initialized: bool,
    /// 从节点：已应用的全量备份文件名（主节点重新做全量时会变化，触发重灌）
    #[serde(default)]
    pub full_file: String,
    /// 最近一次错误（空 = 正常）；控制台红色显示
    #[serde(default)]
    pub last_error: String,
    /// 从节点 UNDO 文件（RESTORE ... WITH STANDBY 需要）
    #[serde(default)]
    pub undo_file: String,
    /// 当前默认日志备份间隔（秒）
    #[serde(default)]
    pub log_sec: u64,
    /// 按库单独配置的日志备份间隔（秒）
    #[serde(default)]
    pub log_sec_by_db: std::collections::HashMap<String, u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncItem {
    #[serde(default)]
    pub db: String,
    #[serde(rename = "seq", default)]
    pub seq: u64,
    #[serde(default)]
    pub last_backup_at: i64,
    #[serde(default)]
    pub last_restore_at: i64,
    #[serde(default)]
    pub last_file: String,
    #[serde(rename = "lagAtRestore", default)]
    pub lag_at_restore: u64,
    #[serde(rename = "lagSec", default)]
    pub lag_sec: u64,
    #[serde(default)]
    pub initialized: bool,
    #[serde(default)]
    pub full_file: String,
    #[serde(default)]
    pub last_error: String,
    #[serde(default)]
    pub undo_file: String,
}

/// 集群托管 SQL 账号
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClusterAccount {
    #[serde(default)]
    pub account: String,
    #[serde(default)]
    pub databases: Vec<String>,
    /// ro = 只读(db_datareader)；rw = 读写(db_datareader+db_datawriter)
    #[serde(default = "default_permission")]
    pub permission: String,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub is_ha_admin: bool,
    /// 内置账户标识：ha_sys（集群通信，密码不显示）/ ha_admin（管理账户，支持查看密码）
    #[serde(default)]
    pub built_in: String,
    /// 账户启用/禁用（内置账户始终启用）
    #[serde(default = "default_true")]
    pub enabled: bool,
}

pub fn default_permission() -> String {
    "ro".into()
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

fn default_mask() -> String {
    "255.255.0.0".into()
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
    #[serde(default = "default_mask")]
    pub vip_mask: String,
    #[serde(default)]
    pub vip_gateway: String,
    /// 集群运行态：重启后要恢复 phase/term/leader 与 VIP
    #[serde(default = "default_phase")]
    pub phase: Phase,
    #[serde(default)]
    pub term: u64,
    #[serde(default)]
    pub leader_id: Option<NodeId>,
    /// 数据同步：目标库、日志间隔（秒）、本机 Ha 账号密码（自动重建链路用）
    #[serde(default)]
    pub sync_db: String,
    /// 多库同步列表
    #[serde(default)]
    pub sync_dbs: Vec<String>,
    #[serde(default = "default_log_sec")]
    pub log_sec: u64,
    /// 按数据库单独设置的日志备份间隔（秒）
    #[serde(default)]
    pub log_sec_by_db: std::collections::HashMap<String, u64>,
    #[serde(default)]
    pub sql_password: String,
    /// 管理账户 ha_admin 密码密文（随机生成，支持在账号管理中查看/重置）
    #[serde(default)]
    pub ha_admin_enc: String,
    /// 集群通信账号 ha_sys 密码密文（不对外显示）
    #[serde(default)]
    pub ha_sys_enc: String,
}

fn default_log_sec() -> u64 {
    5
}

fn default_phase() -> Phase {
    Phase::Paired
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupPlan {
    pub plan_id: String,
    pub version: u64,
    pub full_cron: String,
    pub diff_hours: u64,
    pub log_sec: u64,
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
    /// 实例归属集群（共享注册表）
    #[serde(default)]
    pub owner_cluster_id: String,
    #[serde(default)]
    pub owner_cluster_name: String,
}

fn default_container_port() -> u16 {
    1433
}
