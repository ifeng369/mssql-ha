import type { BackupFile, BackupPlan, ClusterBrief, ClusterStatus, DbInstance, HaNode, LogLine, MssqlSetupReport, UpdateCheck, UpdateStatus } from '@/types';
import { mockCall } from './mock';
import { emit, on as onEvent } from './events';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';

const tauriInternals = (window as any).__TAURI_INTERNALS__;
export const isTauri = !!tauriInternals;
export const isNative = isTauri;

if (isTauri) {
  void listen<{ name: string; data: any }>('bridge-event', (e) => {
    if (e.payload?.name) emit(e.payload.name, e.payload.data);
  });
}

let activeTarget = '';

function tauriCall<T>(method: string, params: any, timeoutMs = 30000, target = activeTarget): Promise<T> {
  const req = invoke<T>('rpc', { method, params, target });
  if (timeoutMs <= 0) return req;
  return new Promise<T>((resolve, reject) => {
    let done = false;
    const t = window.setTimeout(() => {
      if (!done) { done = true; reject(new Error('请求超时（后端操作可能仍在执行，请稍后刷新状态再重试）')); }
    }, timeoutMs);
    req.then((v) => { if (!done) { done = true; window.clearTimeout(t); resolve(v); } },
      (e) => { if (!done) { done = true; window.clearTimeout(t); reject(e instanceof Error ? e : new Error(String(e))); } });
  });
}

export function call<T = any>(method: string, params: any = {}, timeoutMs = 30000): Promise<T> {
  if (!isNative) return mockCall(method, params) as Promise<T>;
  return tauriCall<T>(method, params, timeoutMs);
}

export function callAt<T = any>(target: string, method: string, params: any = {}, timeoutMs = 30000): Promise<T> {
  if (!isNative) return mockCall(method, params) as Promise<T>;
  return tauriCall<T>(method, params, timeoutMs, target);
}

export function notify(method: string, params: any = {}): Promise<void> {
  if (!isNative) return Promise.resolve();
  return invoke('rpc', { method, params, target: activeTarget }).then(() => undefined);
}

export function on(name: string, h: (d: any) => void) {
  return onEvent(name, h);
}

export const api = {
  info: (timeoutMs = 3000) => call('app.info', {}, timeoutMs),
  /** 直接询问指定节点 agent 自身版本，不依赖集群成员表跨节点同步 */
  infoAt: (target: string, timeoutMs = 3000) => callAt(target, 'app.info', {}, timeoutMs),
  status: (timeoutMs?: number) => call<ClusterStatus>('cluster.status', {}, timeoutMs ?? 30000),
  statusAt: (target: string, timeoutMs = 30000) => callAt<ClusterStatus>(target, 'cluster.status', {}, timeoutMs),
  /** 直接查询指定节点 agent 的数据库实例列表，避免并发刷新切换当前目标导致串台 */
  dbInstancesAt: (target: string) => callAt<{ instances: DbInstance[] }>(target, 'cluster.dbInstances', {}, 30000),
  discover: () => call<HaNode[]>('cluster.discover'),
  /** 把控制台合并后的全量成员表推给 agent，保证各节点成员表互通（自动选主依赖它） */
  syncNodes: (nodes: HaNode[]) => call<ClusterStatus>('cluster.syncNodes', { nodes }, 15000),
  scanLan: () => call<ClusterBrief[]>('cluster.scanLan', {}, 60000),
  /** 控制端独立扫描：Tauri 直扫本机各网段 :18630，不经任何 agent 中转；浏览器演示走 mock */
  scanOnline: () => isNative ? invoke<ClusterBrief[]>('scan_online') : mockCall<ClusterBrief[]>('cluster.scanLan'),
  /** 控制端独立扫描局域网已有集群（广播 CLUSTER 请求，不依赖本机 agent） */
  scanClusters: () => isNative ? invoke<ClusterBrief[]>('scan_clusters') : mockCall<ClusterBrief[]>('cluster.scanLan'),
  /** 当前集群内发现未加入实例的设备（按集群 ID 限定，仅同集群应答） */
  scanJoinable: (clusterId: string) => isNative ? invoke<ClusterBrief[]>('scan_joinable', { clusterId }) : Promise.resolve([] as ClusterBrief[]),
  probe: (ip: string) => call<ClusterBrief>('cluster.probe', { ip }, 15000),
  join: (ip: string, password: string, saUser = '', saPassword = '', dbPort?: number) =>
    call<ClusterStatus>('cluster.join', { ip, password, ...(saUser ? { saUser } : {}), ...(saPassword ? { saPassword } : {}), ...(dbPort ? { dbPort } : {}) }, 180000),
  /** 指定请求发给某台 agent（不依赖/不修改当前选中目标）；ip 为传给该 agent 的目标节点地址 */
  joinAt: (target: string, ip: string, password: string, saUser = '', saPassword = '', dbPort?: number) =>
    callAt<ClusterStatus>(target, 'cluster.join', { ip, password, ...(saUser ? { saUser } : {}), ...(saPassword ? { saPassword } : {}), ...(dbPort ? { dbPort } : {}) }, 180000),
  create: (name: string, password: string, saUser = '', saPassword = '', dbPort?: number) =>
    call<ClusterStatus>('cluster.create', { name, password, ...(saUser ? { saUser } : {}), ...(saPassword ? { saPassword } : {}), ...(dbPort ? { dbPort } : {}) }, 180000),
  /** 初始化/复检节点数据库：agent 自动建 Ha 用户，失败再带 SA 账号密码重试 */
  removeNode: (ip: string, dbPort?: number) => call<ClusterStatus>('cluster.removeNode', { ip, dbPort }, 30000),
  /** 直接向指定 agent 发移除实例请求，避免并行更新多个节点时互相覆盖全局 target */
  removeNodeAt: (target: string, ip: string, dbPort?: number) =>
    callAt<ClusterStatus>(target, 'cluster.removeNode', { ip, ...(dbPort ? { dbPort } : {}) }, 15000),
  verifyNode: (ip: string, password: string, saUser = '', saPassword = '', dbPort?: number) =>
    call<{ node: HaNode; mssql: any[]; dbRunning: boolean }>('cluster.verifyNode', { ip, password, ...(saUser ? { saUser } : {}), ...(saPassword ? { saPassword } : {}), ...(dbPort ? { dbPort } : {}) }, 180000),
  /** 发现本机运行中的数据库实例（原生 / Docker / Podman） */
  dbInstances: () => call<{ instances: DbInstance[] }>('cluster.dbInstances', {}, 30000),
  auth: (password: string, ip = '') => call<{ ok: boolean }>('cluster.auth', { password, ip }),
  failover: (toId: string) => call<ClusterStatus>('cluster.failover', { toId }, 60000),
  start: () => call<ClusterStatus>('cluster.start', {}, 30000),
  stop: () => call<ClusterStatus>('cluster.stop', {}, 30000),
  setVip: (vipRw: string, vipRo: string, mask = '', gateway = '') => call<ClusterStatus>('cluster.setVip', { vipRw, vipRo, ...(mask ? { mask } : {}), ...(gateway ? { gateway } : {}) }, 30000),
  rename: (clusterName: string) => call<{ ok: boolean; clusterName: string }>('cluster.rename', { clusterName }, 15000),
  /** 数据同步（日志传送，多库） */
  syncStatus: (dbPort?: number) => call<any>('sync.status', { ...(dbPort ? { dbPort } : {}) }),
  syncDatabases: (dbPort?: number) => call<{ databases: string[] }>('sync.databases', { ...(dbPort ? { dbPort } : {}) }, 30000),
  syncSet: (databases: string[], logSec: number, dbPort?: number, logSecByDb?: Record<string, number>) =>
    call<{ ok: boolean }>('sync.set', { databases, logSec, ...(dbPort ? { dbPort } : {}), ...(logSecByDb ? { logSecByDb } : {}) }),
  syncStart: (databases?: string[], dbPort?: number) => call<any>('sync.start', { ...(databases?.length ? { databases } : {}), ...(dbPort ? { dbPort } : {}) }, 180000),
  syncStop: (dbPort?: number) => call<any>('sync.stop', { ...(dbPort ? { dbPort } : {}) }),
  syncReseed: (dbPort?: number) => call<any>('sync.reseed', { ...(dbPort ? { dbPort } : {}) }, 180000),
  /** 账号管理 */
  accountList: () => call<{ accounts: import('@/types').ClusterAccount[] }>('account.list'),
  accountCreate: (account: string, databases: string[], permission: string, password: string) =>
    call<{ ok: boolean; results: Record<string, { ok: boolean; message: string }> }>('account.create', { account, databases, permission, password }, 120000),
  accountResetPassword: (account: string, password: string, databases?: string[], permission?: string) =>
    call<{ ok: boolean; results: Record<string, { ok: boolean; message: string }> }>('account.resetPassword', { account, password, ...(databases ? { databases } : {}), ...(permission ? { permission } : {}) }, 120000),
  accountUpdate: (account: string, databases: string[], permission: string, enabled: boolean, password = '') =>
    call<{ ok: boolean; results: Record<string, { ok: boolean; message: string }> }>('account.update', { account, databases, permission, enabled, ...(password ? { password } : {}) }, 120000),
  accountDelete: (account: string) =>
    call<{ ok: boolean; results: Record<string, { ok: boolean; message: string }> }>('account.delete', { account }, 120000),
  accountResetHaSys: () =>
    call<{ ok: boolean; results: Record<string, { ok: boolean; message: string }> }>('account.resetHaSys', {}, 120000),
  accountViewPassword: (account: string) =>
    call<{ account: string; password: string }>('account.viewPassword', { account }),
  accountResetAdminPassword: (password = '') =>
    call<{ ok: boolean; results: Record<string, { ok: boolean; message: string }> }>('account.resetAdminPassword', { ...(password ? { password } : {}) }, 120000),
  /** MSSQL 自动配置：在当前连接的 agent 本机执行（SA 启用+密码、TCP、重启、防火墙、验登录） */
  setup: (login: string, password: string, port: number, saPassword?: string) => call<MssqlSetupReport>('cluster.mssqlSetup', { login, password, port, ...(saPassword ? { saPassword } : {}) }, 180000),
  plan: () => call<BackupPlan>('backup.plan'),
  savePlan: (plan: BackupPlan) => call<BackupPlan>('backup.savePlan', plan),
  files: () => call<BackupFile[]>('backup.files'),
  backupCatalog: () => call<{ files: BackupFile[]; sources: any[] }>('backup.catalog'),
  download: (name: string, db?: string, port?: number, offset?: number, len?: number) =>
    call<{ name: string; size: number; total: number; sha256: string; base64: string; eof: boolean }>('backup.download', { name, ...(db ? { db } : {}), ...(port ? { port } : {}), ...(offset != null ? { offset } : {}), ...(len != null ? { len } : {}) }, 120000),
  downloadSaveStart: (name: string) => {
    if (!isNative) return Promise.resolve({ id: 0, path: '' });
    return invoke<{ id: number; path: string }>('backup_save_start', { name });
  },
  downloadSaveChunk: (id: number, base64: string) => {
    if (!isNative) return Promise.resolve();
    return invoke<void>('backup_save_chunk', { id, base64 });
  },
  downloadSaveFinish: (id: number, ok: boolean) => {
    if (!isNative) return Promise.resolve('');
    return invoke<string>('backup_save_finish', { id, ok });
  },
  downloadCancelAll: () => isNative ? invoke<void>('backup_save_cancel_all') : Promise.resolve(),
  deleteBackup: (name: string, db?: string, port?: number) =>
    call<{ ok: boolean; name: string }>('backup.delete', { name, ...(db ? { db } : {}), ...(port ? { port } : {}) }),
  backupRun: (port: number, db: string, kind = 'FULL') =>
    call<{ ok: boolean; file: BackupFile }>('backup.run', { port, db, kind }, 300000),
  backupCleanup: (keepDays = 14) =>
    call<{ ok: boolean; removed: string[]; keepDays: number }>('backup.cleanup', { keepDays }),
  restoreChainPlan: (db: string, port?: number, targetTime?: string) =>
    call<any>('restore.chainPlan', { db, ...(port ? { port } : {}), ...(targetTime ? { targetTime } : {}) }, 30000),
  restoreNewDatabase: (db: string, newName: string, port?: number, targetTime?: string) =>
    call<any>('restore.toNewDatabase', { db, newName, ...(port ? { port } : {}), ...(targetTime ? { targetTime } : {}) }, 300000),
  restoreHistory: () => call<{ items: any[] }>('restore.history'),
  maintList: () => call<{ plans: any[] }>('maint.list'),
  maintSave: (plan: any) => call<{ ok: boolean; plan: any }>('maint.save', { plan }, 60000),
  maintDelete: (id: string) => call<{ ok: boolean }>('maint.delete', { id }, 60000),
  maintRun: (id: string) => call<{ ok: boolean; message: string; plan: any; durationMs: number }>('maint.run', { id }, 300000),
  maintHistory: () => call<{ items: any[] }>('maint.history'),
  logs: (tail = 300) => call<{ lines: LogLine[]; total?: number }>('logs.read', { tail }),
  logsPaged: (params: { page: number; pageSize: number; category?: string; level?: string; q?: string; from?: string; to?: string }) =>
    call<{ lines: LogLine[]; total: number; page: number; pageSize: number; totalPages: number }>('logs.read', params),
  updateCheck: (proxy = '', proxyType = 'prefix') => {
    if (!isNative) return mockCall<UpdateCheck>('app.update.check', { proxy, proxyType }) as Promise<UpdateCheck>;
    return invoke<UpdateCheck>('update_check', { proxy, proxyType });
  },
  updateStatus: (target = '', timeoutMs = 30000) => target
    ? callAt<UpdateStatus>(target, 'app.update.status', {}, timeoutMs)
    : call<UpdateStatus>('app.update.status', {}, timeoutMs),
  updateDownload: (url: string, name: string, sha256: string, size: number, signature = '') =>
    call<{ file: string; received: number }>('app.update.download', { url, name, sha256, size, signature }, 0),
  updatePush: (id: string, index: number, total: number, base64: string, target = '') =>
    target
      ? callAt<{ received: number; total: number }>(target, 'app.update.push', { id, index, total, base64 }, 30000)
      : call<{ received: number; total: number }>('app.update.push', { id, index, total, base64 }, 30000),
  updateApply: (file: string, sha256: string, version: string, updaterFile = '', updaterSha = '', signature = '', updaterSignature = '', target = '') =>
    target
      ? callAt<{ ok: boolean; log: string }>(target, 'app.update.apply', { file, sha256, version, updaterFile, updaterSha, signature, updaterSignature }, 60000)
      : call<{ ok: boolean; log: string }>('app.update.apply', { file, sha256, version, updaterFile, updaterSha, signature, updaterSignature }, 60000),
  updateFetch: (url: string, name: string, sha256: string, proxy = '', proxyType = 'prefix', signature = '') => {
    if (!isNative) return Promise.resolve({ file: 'mock://update-cache/' + name, name, size: 0, sha256 });
    return invoke<{ file: string; name: string; size: number; sha256: string }>('update_fetch', { url, name, sha256, proxy, proxyType, signature });
  },
  updateReadLocal: (file: string, offset: number, len: number) => {
    if (!isNative) return Promise.resolve({ base64: '', eof: true, size: 0 });
    return invoke<{ base64: string; eof: boolean; size: number }>('update_read_local', { file, offset, len });
  },
  updateRead: (file: string, offset: number, len: number) =>
    call<{ base64: string; eof: boolean; size: number }>('app.update.read', { file, offset, len }, 60000),
  updateConsole: (url: string, sha256: string, name: string, proxy = '', proxyType = 'prefix', signature = '') => {
    if (!isNative) return Promise.resolve('mock://console-update.log');
    return invoke<string>('update_console', { url, sha256, name, proxy, proxyType, signature });
  },
  clearAgentToken: () => {
    if (!isNative) return Promise.resolve();
    return invoke<void>('clear_agent_token');
  },
  /** 切换当前管理的 agent 目标（入口选定集群后调用）；浏览器 mock 环境下为空操作 */
  /** 快速连接：Tauri 端原子完成切换目标、认证、保存 token；浏览器演示为 no-op */
  quickConnect: (target: string, password: string) => {
    if (!isNative) {
      activeTarget = target;
      return Promise.resolve({ ok: true } as { ok: boolean });
    }
    return invoke<{ ok: boolean }>('quick_connect', { target, password }).then((r) => {
      activeTarget = target;
      return r;
    });
  },
  setTarget: (ip: string) => {
    if (!isNative) return Promise.resolve(`mock://${ip}`);
    const prev = activeTarget;
    activeTarget = ip;
    return invoke<string>('set_agent_target', { ip }).catch((e) => { activeTarget = prev; throw e; });
  },
  windowMinimize: () => isNative ? invoke<void>('window_minimize') : Promise.resolve(),
  windowClose: () => isNative ? invoke<void>('window_close') : Promise.resolve(),
};
export { emit };
export { on as onEvent } from './events';
