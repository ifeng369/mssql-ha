export type PageKey = 'select' | 'cluster' | 'files' | 'maintenance' | 'config' | 'about';
export type Phase = 'unpaired' | 'paired' | 'operational';
export type Role = 'primary' | 'secondary' | 'unknown';

/** 节点状态：在线（集群运行中）/ 已就绪 / 未就绪（库未验证）/ 数据库未运行 / 离线 */
export type NodeHealth = 'online' | 'ready' | 'undeployed' | 'dbdown' | 'offline';

export interface HaNode {
  id: string;
  hostname: string;
  ip: string;
  os: string;
  agentVersion: string;
  mssqlVersion: string;
  mssqlDeployed: boolean;
  /** 加入节点时已验证的 MSSQL 实例（agent 按端口找容器验 SA 登录；密码不回传） */
  mssql?: MssqlCheck[];
  /** 本机 1433 是否在监听（agent 巡检写入；false = 数据库未运行/重装中） */
  dbRunning?: boolean;
  /** 最近一次 Ha 用户验证通过的时间，空 = 从未验证 */
  mssqlCheckedAt?: string;
  phase: Phase;
  role: Role;
  lagMs: number;
  online: boolean;
  isLeader?: boolean;
  /** 本节点数据同步（日志传送/复制）状态 */
  syncDb?: string;
  syncChannel?: string;
  syncState?: string;
  syncLagSec?: number;
  deviceId?: string;
  instanceKey?: string;
  agentPort?: number;
}

export interface SyncState {
  db: string;
  databases: string[];
  items: SyncItemState[];
  channel: string;
  running: boolean;
  isPrimary: boolean;
  lastBackupAt: number;
  lastRestoreAt: number;
  lastFile: string;
  seq: number;
  lagAtRestore: number;
  lagSec: number;
  initialized: boolean;
  fullFile: string;
  lastError: string;
  undoFile: string;
  logSec?: number;
  logSecByDb?: Record<string, number>;
}

/** 加入节点时逐个 MSSQL 的验证结果 */
export interface MssqlCheck {
  port: number;
  container: string;
  login: string;
  ok: boolean;
  message: string;
  version: string;
}

/** 加入节点时填写的 MSSQL 配置（单机单库：端口 + Ha用户 + 密码；默认 ha_admin，密码默认集群密码全网通用） */
export interface MssqlRow {
  port: number;
  login: string;
  password: string;
}

/** MSSQL 自动配置单步结果 */
export interface SetupStep {
  id: string;
  ok: boolean;
  message: string;
}

/** MSSQL 自动配置报告（cluster.mssqlSetup 返回） */
export interface MssqlSetupReport {
  ok: boolean;
  steps: SetupStep[];
  login?: MssqlCheck;
  /** 实际使用的宿主机端口（端口占用时可能与请求端口不同） */
  port?: number;
}

/** 本机发现的运行中数据库实例（原生 / Docker / Podman） */
export interface DbInstance {
  id: string;
  /** native | docker | podman */
  kind: string;
  /** docker | podman | ''（原生） */
  runtime: string;
  name: string;
  ip: string;
  containerId: string;
  image: string;
  hostPort: number;
  containerPort: number;
  running: boolean;
  version: string;
  selectable: boolean;
  note: string;
  ownerClusterId?: string;
  ownerClusterName?: string;
}

export interface SyncItemState {
  db: string;
  seq: number;
  lagSec: number;
  initialized: boolean;
  lastFile: string;
  lastError: string;
}

export interface ClusterAccount {
  account: string;
  databases: string[];
  permission: string;
  updatedAt?: string;
  isHaAdmin?: boolean;
  /** 内置账户：ha_sys / ha_admin */
  builtIn?: string;
  /** 启用状态 */
  enabled?: boolean;
}

export interface ClusterStatus {
  clusterId: string;
  clusterName: string;
  hasPassword: boolean;
  phase: Phase;
  term: number;
  leaderId: string | null;
  vipRw: string;
  vipRo: string;
  vipMask?: string;
  vipGateway?: string;
  nodes: HaNode[];
  sync?: SyncState;
}

export interface BackupPlan {
  planId: string;
  version: number;
  fullCron: string;
  diffHours: number;
  logSec: number;
  bandwidthMbps: number;
}

export interface BackupFile {
  name: string;
  kind: 'FULL' | 'DIFF' | 'LOG';
  size: number;
  sha256: string;
  /** 备份时间，如 2026-12-12 02:00:00 */
  mtime: string;
  nodePresence: Record<string, boolean>;
  db?: string;
  port?: number;
  source?: 'sync' | 'manual' | string;
  chainId?: string;
  protected?: boolean;
  mtimeEpoch?: number;
}

export interface ClusterBrief {
  ip: string;
  clusterName: string;
  hasPassword: boolean;
  phase: Phase | string;
  nodeCount: number;
  isSelf?: boolean;
  /** 出厂态（未加入任何集群）：可被直接认领建集群 */
  factory?: boolean;
  /** 机器指纹（agent node_fp.txt）：扫描去重键 (fp,port)，同机多网卡只显示一条 */
  fp?: string;
  /** 陈旧条目（已知节点记忆：本次扫描未响应，点击后重探）：仅前端本地状态 */
  stale?: boolean;
  /** 集群 VIP（入口页按 VIP 找集群时展示） */
  vip?: string;
  vipRo?: string;
  /** 来源身份：cluster_vip（通过 VIP 代理访问）/ node（节点 agent 直连） */
  identity?: string;
  agentPort?: number;
  deviceId?: string;
  instances?: any[];
  existing?: boolean;
  /** 集群 ID（同一集群经 VIP 与节点地址各探一次时用于去重） */
  clusterId?: string;
}

export interface LogLine {
  time: string;
  level: string;
  category?: string;
  message: string;
}

/** 自更新：latest.json 里的单个包 */
export interface UpdateAsset {
  name: string;
  file?: string;
  url: string;
  size: number;
  sha256: string;
  signature?: string;
}

/** 单个平台（windows/linux）的 agent 与 updater 更新包 */
export interface UpdatePlatformAssets {
  agent: UpdateAsset | null;
  updater: UpdateAsset | null;
}

/** app.update.check 回包 */
export interface UpdateCheck {
  current: string;
  latest: string;
  hasUpdate: boolean;
  notes: string;
  agent: UpdateAsset | null;
  updater: UpdateAsset | null;
  console: UpdateAsset | null;
  agents?: Record<string, UpdatePlatformAssets>;
}

/** app.update.status 回包 */
export interface UpdateStatus {
  current: string;
  phase: string;
  received: number;
  total: number;
  file: string;
  error: string;
}
