import type { BackupFile, BackupPlan, ClusterBrief, ClusterStatus, HaNode, LogLine, UpdateCheck, UpdateStatus } from '@/types';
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
  status: () => call<ClusterStatus>('cluster.status'),
  discover: () => call<HaNode[]>('cluster.discover'),
  scanLan: () => call<ClusterBrief[]>('cluster.scanLan', {}, 60000),
  probe: (ip: string) => call<ClusterBrief>('cluster.probe', { ip }, 15000),
  pairCode: () => call<{ code: string; expiresIn: number }>('cluster.pairCode'),
  join: (ip: string, code: string) => call<ClusterStatus>('cluster.join', { ip, code }),
  create: (name: string, password: string) => call<ClusterStatus>('cluster.create', { name, password }),
  auth: (password: string, ip = '') => call<{ ok: boolean }>('cluster.auth', { password, ip }),
  deploy: () => call<{ ok: boolean }>('cluster.deploy', {}, 0),
  deployNode: (id: string) => call<ClusterStatus>('cluster.deployNode', { id }, 60000),
  failover: (toId: string) => call<ClusterStatus>('cluster.failover', { toId }, 60000),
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
  windowMinimize: () => call('window.minimize'),
  windowClose: () => call('window.close'),
};
export { emit };
export { on as onEvent } from './events';
