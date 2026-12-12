export type PageKey = 'select' | 'cluster' | 'files' | 'config' | 'about';
export type Phase = 'unpaired' | 'paired' | 'deploying' | 'operational';
export type Role = 'primary' | 'secondary' | 'unknown';

/** 节点在线状态：在线 / 离线 / 未部署（mssql 未装） */
export type NodeHealth = 'online' | 'offline' | 'undeployed';

export interface HaNode {
  id: string;
  hostname: string;
  ip: string;
  os: string;
  agentVersion: string;
  mssqlVersion: string;
  mssqlDeployed: boolean;
  phase: Phase;
  role: Role;
  lagSec: number;
  online: boolean;
  isLeader?: boolean;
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
  nodes: HaNode[];
}

export interface BackupPlan {
  planId: string;
  version: number;
  fullCron: string;
  diffHours: number;
  logSec: number;
  retainFull: number;
  retainDiff: number;
  retainLog: number;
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
}

export interface ClusterBrief {
  ip: string;
  clusterName: string;
  hasPassword: boolean;
  phase: Phase | string;
  nodeCount: number;
  isSelf?: boolean;
}

export interface LogLine {
  time: string;
  level: string;
  message: string;
}

/** 自更新：latest.json 里的单个包 */
export interface UpdateAsset {
  name: string;
  url: string;
  size: number;
  sha256: string;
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
