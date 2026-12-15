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

function tauriCall<T>(method: string, params: any, timeoutMs = 30000): Promise<T> {
  const req = invoke<T>('rpc', { method, params });
  if (timeoutMs <= 0) return req;
  return new Promise<T>((resolve, reject) => {
    let done = false;
    const t = window.setTimeout(() => { if (!done) { done = true; reject(new Error('请求超时')); } }, timeoutMs);
    req.then((v) => { if (!done) { done = true; window.clearTimeout(t); resolve(v); } },
      (e) => { if (!done) { done = true; window.clearTimeout(t); reject(e instanceof Error ? e : new Error(String(e))); } });
  });
}

export function call<T = any>(method: string, params: any = {}, timeoutMs = 30000): Promise<T> {
  if (!isNative) return mockCall(method, params) as Promise<T>;
  return tauriCall<T>(method, params, timeoutMs);
}

export function notify(method: string, params: any = {}) {
  if (!isNative) return;
  void invoke('rpc', { method, params }).catch(() => {});
}

export function on(name: string, h: (d: any) => void) {
  return onEvent(name, h);
}

export const api = {
  info: () => call('app.info'),
  status: (timeoutMs?: number) => call<ClusterStatus>('cluster.status', {}, timeoutMs ?? 30000),
  discover: () => call<HaNode[]>('cluster.discover'),
  scanLan: () => call<ClusterBrief[]>('cluster.scanLan', {}, 60000),
  /** 控制端独立扫描：Tauri 直扫本机各网段 :18630，不经任何 agent 中转；浏览器演示走 mock */
  scanOnline: () => isNative ? invoke<ClusterBrief[]>('scan_online') : mockCall<ClusterBrief[]>('cluster.scanLan'),
  probe: (ip: string) => call<ClusterBrief>('cluster.probe', { ip }, 15000),
  join: (ip: string, password: string, saUser = '', saPassword = '', dbPort?: number) =>
    call<ClusterStatus>('cluster.join', { ip, password, ...(saUser ? { saUser } : {}), ...(saPassword ? { saPassword } : {}), ...(dbPort ? { dbPort } : {}) }, 180000),
  create: (name: string, password: string, saUser = '', saPassword = '', dbPort?: number) =>
    call<ClusterStatus>('cluster.create', { name, password, ...(saUser ? { saUser } : {}), ...(saPassword ? { saPassword } : {}), ...(dbPort ? { dbPort } : {}) }, 180000),
  /** 初始化/复检节点数据库：agent 自动建 Ha 用户，失败再带 SA 账号密码重试 */
  removeNode: (ip: string, dbPort?: number) => call<ClusterStatus>('cluster.removeNode', { ip, dbPort }, 30000),
  verifyNode: (ip: string, password: string, saUser = '', saPassword = '', dbPort?: number) =>
    call<{ node: HaNode; mssql: any[]; dbRunning: boolean }>('cluster.verifyNode', { ip, password, ...(saUser ? { saUser } : {}), ...(saPassword ? { saPassword } : {}), ...(dbPort ? { dbPort } : {}) }, 180000),
  /** 发现本机运行中的数据库实例（原生 / Docker / Podman） */
  dbInstances: () => call<{ instances: DbInstance[] }>('cluster.dbInstances', {}, 30000),
  auth: (password: string, ip = '') => call<{ ok: boolean }>('cluster.auth', { password, ip }),
  failover: (toId: string) => call<ClusterStatus>('cluster.failover', { toId }, 60000),
  start: () => call<ClusterStatus>('cluster.start', {}, 30000),
  stop: () => call<ClusterStatus>('cluster.stop', {}, 30000),
  setVip: (vipRw: string, vipRo: string) => call<ClusterStatus>('cluster.setVip', { vipRw, vipRo }, 30000),
  /** MSSQL 自动配置：在当前连接的 agent 本机执行（SA 启用+密码、TCP、重启、防火墙、验登录） */
  setup: (login: string, password: string, port: number, saPassword?: string) => call<MssqlSetupReport>('cluster.mssqlSetup', { login, password, port, ...(saPassword ? { saPassword } : {}) }, 180000),
  plan: () => call<BackupPlan>('backup.plan'),
  savePlan: (plan: BackupPlan) => call<BackupPlan>('backup.savePlan', plan),
  files: () => call<BackupFile[]>('backup.files'),
  download: (name: string) => call<{ name: string; size: number; sha256: string; base64: string }>('backup.download', { name }),
  logs: (tail = 300) => call<{ lines: LogLine[] }>('logs.read', { tail }),
  updateCheck: () => call<UpdateCheck>('app.update.check', {}, 30000),
  updateStatus: () => call<UpdateStatus>('app.update.status', {}),
  updateDownload: (url: string, name: string, sha256: string, size: number) =>
    call<{ file: string; received: number }>('app.update.download', { url, name, sha256, size }, 0),
  updatePush: (id: string, index: number, total: number, base64: string) =>
    call<{ received: number; total: number }>('app.update.push', { id, index, total, base64 }, 60000),
  updateApply: (file: string, sha256: string, version: string, updaterFile = '', updaterSha = '') =>
    call<{ ok: boolean; log: string }>('app.update.apply', { file, sha256, version, updaterFile, updaterSha }, 60000),
  updateRead: (file: string, offset: number, len: number) =>
    call<{ base64: string; eof: boolean; size: number }>('app.update.read', { file, offset, len }, 60000),
  updateConsole: (url: string, sha256: string, name: string) => {
    if (!isNative) return Promise.resolve('mock://console-update.log');
    return invoke<string>('update_console', { url, sha256, name });
  },
  /** 切换当前管理的 agent 目标（入口选定集群后调用）；浏览器 mock 环境下为空操作 */
  setTarget: (ip: string) => {
    if (!isNative) return Promise.resolve(`mock://${ip}`);
    return invoke<string>('set_agent_target', { ip });
  },
  windowMinimize: () => isNative ? invoke<void>('window_minimize') : Promise.resolve(),
  windowClose: () => isNative ? invoke<void>('window_close') : Promise.resolve(),
};
export { emit };
export { on as onEvent } from './events';
