import { reactive } from 'vue';
import { api } from '@/api/bridge';
import type { BackupFile, BackupPlan, ClusterStatus, HaNode, LogLine, PageKey } from '@/types';

export const state = reactive({
  ready: false,
  page: 'select' as PageKey,
  /** 入口选定的集群 agent 地址（本机为 127.0.0.1），未选定时管理页不可进 */
  selectedIp: '',
  selectedName: '',
  cluster: null as ClusterStatus | null,
  discovered: [] as HaNode[],
  pairCode: '',
  plan: null as BackupPlan | null,
  files: [] as BackupFile[],
  logs: [] as LogLine[],
  logOpen: false,
  busy: false,
});

/** 地址栏 hash 变化（含手动输入）时同步视图；管理页需已选集群+鉴权，否则打回入口 */
function applyHashGate() {
  const h = window.location.hash.replace(/^#\/?/, '');
  const authedHere = (state.selectedIp && sessionStorage.getItem(`mssqlha-authed-${state.selectedIp}`) === '1');
  if (['cluster', 'files', 'config', 'about'].includes(h) && authedHere) {
    state.page = h as PageKey;
  } else {
    state.page = 'select';
    if (window.location.hash !== '#/select') window.history.replaceState(null, '', '#/select');
  }
}

export async function initApp() {
  try {
    await api.info().catch(() => null);
    // 入口即选集群 gate：只有带已选集群的 hash 才直接进管理，其余一律先选集群
    applyHashGate();
  } finally {
    state.ready = true;
  }
  // 手动改地址栏 hash 也要跟随切换，否则视图冻在旧页
  window.addEventListener('hashchange', applyHashGate);
  // 切回标签页时重对一次路由：旧标签页/HMR 残留导致视图与地址栏脱钩时可自愈
  document.addEventListener('visibilitychange', () => { if (!document.hidden) applyHashGate(); });
}

/** 选定集群进入管理：切换 agent 目标 + 拉取该集群状态 */
export async function enterCluster(ip: string, name: string) {
  await api.setTarget(ip);
  state.selectedIp = ip;
  state.selectedName = name || ip;
  sessionStorage.setItem(`mssqlha-authed-${ip}`, '1');
  state.cluster = await api.status();
  try { state.plan = await api.plan(); } catch { /* 远端无备份计划时保持空 */ }
  try { state.files = await api.files(); } catch { /* 同上 */ }
  try {
    const r = await api.logs(200).catch(() => ({ lines: [] as LogLine[] }));
    state.logs = (r as any).lines ?? [];
  } catch { /* 保持空 */ }
  navigate('cluster');
}

export function navigate(page: PageKey) {
  state.page = page;
  if (window.location.hash !== `#/${page}`) window.history.replaceState(null, '', `#/${page}`);
}

/** 旧版本 hash 兼容：pair/overview→cluster，backup/settings→config；空/未知→select 入口 */
const LEGACY_PAGE: Record<string, PageKey> = {
  pair: 'cluster', overview: 'cluster', backup: 'config', settings: 'config',
  cluster: 'cluster', files: 'files', config: 'config', about: 'about', select: 'select', '': 'select',
  selec: 'select', // 容错：地址栏缺字母的拼写也回到入口
};
export function pageFromHash(): PageKey {
  const h = window.location.hash.replace(/^#\/?/, '');
  return LEGACY_PAGE[h] ?? 'select';
}
