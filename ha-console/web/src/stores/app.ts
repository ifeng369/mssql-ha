import { reactive } from 'vue';
import { api } from '@/api/bridge';
import type { BackupFile, BackupPlan, ClusterStatus, HaNode, LogLine, PageKey } from '@/types';

/** 已知集群记忆：已入集群的节点不再对外发布发现，只能按 VIP / 节点地址连回来 */
export interface KnownCluster { ip: string; vip?: string; name?: string; savedAt: number }
/** 控制端本地草稿集群：还没有任何节点承载，信息先存在控制端，绑定节点时同步过去 */
export interface DraftCluster { name: string; pass: string; createdAt: number }

export const KNOWN_KEY = 'mssqlha.knownClusters';
const DRAFT_KEY = 'mssqlha.drafts';

export function loadKnown(): KnownCluster[] {
  try {
    const v = JSON.parse(localStorage.getItem(KNOWN_KEY) || '[]');
    return Array.isArray(v) ? v : [];
  } catch { return []; }
}
export function saveKnown(ip: string, name: string, vip = '') {
  const known = loadKnown();
  const rec: KnownCluster = { ip, vip, name, savedAt: Date.now() };
  const i = known.findIndex((k) => k.ip === ip);
  if (i >= 0) known[i] = rec; else known.push(rec);
  try { localStorage.setItem(KNOWN_KEY, JSON.stringify(known.slice(-20))); } catch { /* 忽略配额异常 */ }
}
export function dropKnown(ip: string) {
  try { localStorage.setItem(KNOWN_KEY, JSON.stringify(loadKnown().filter((k) => k.ip !== ip))); } catch { /* 忽略 */ }
}

export function loadDrafts(): DraftCluster[] {
  try {
    const v = JSON.parse(localStorage.getItem(DRAFT_KEY) || '[]');
    return Array.isArray(v) ? v : [];
  } catch { return []; }
}
function persistDrafts(list: DraftCluster[]) {
  try { localStorage.setItem(DRAFT_KEY, JSON.stringify(list.slice(-5))); } catch { /* 忽略 */ }
}
export function saveDraft(d: DraftCluster) {
  persistDrafts([...loadDrafts().filter((x) => x.name !== d.name), d]);
}
export function removeDraft(name: string) {
  persistDrafts(loadDrafts().filter((x) => x.name !== name));
}

export const state = reactive({
  ready: false,
  page: 'select' as PageKey,
  /** 入口选定的集群 agent 地址（本机为 127.0.0.1），未选定时管理页不可进 */
  selectedIp: '',
  selectedName: '',
  /** 入口输入的集群密码（存 sessionStorage：HMR/刷新可续用，关窗口即失效；不写 localStorage） */
  clusterPass: '',
  /** 尚未绑定节点的草稿集群（信息只在控制端，加入第一台节点时同步过去） */
  draft: null as DraftCluster | null,
  cluster: null as ClusterStatus | null,
  discovered: [] as HaNode[],
  plan: null as BackupPlan | null,
  files: [] as BackupFile[],
  logs: [] as LogLine[],
  logOpen: false,
  busy: false,
});

/** 地址栏 hash 变化（含手动输入）时同步视图；管理页需已选集群/草稿集群+鉴权，否则打回入口 */
function applyHashGate() {
  const h = window.location.hash.replace(/^#\/?/, '');
  const authedHere = !!state.draft
    || (state.selectedIp && sessionStorage.getItem(`mssqlha-authed-${state.selectedIp}`) === '1');
  if (['cluster', 'files', 'maintenance', 'config', 'about'].includes(h) && authedHere) {
    state.page = h as PageKey;
  } else {
    state.page = 'select';
    if (window.location.hash !== '#/select') window.history.replaceState(null, '', '#/select');
  }
}

export async function initApp() {
  let sel: { ip?: string; name?: string } | null = null;
  try {
    await api.info().catch(() => null);
    // HMR/刷新后恢复已选集群（ip/名称/密码都在会话存储里），否则会被入口门禁打回选择页
    try {
      sel = JSON.parse(sessionStorage.getItem('mssqlha-selected') || 'null');
      if (sel?.ip && sessionStorage.getItem(`mssqlha-authed-${sel.ip}`) === '1') {
        const pass = sessionStorage.getItem(`mssqlha-pass-${sel.ip}`) || '';
        await api.setTarget(sel.ip);
        await api.clearAgentToken();
        // 刷新/HMR 后重新认证：会话标记只能控制路由，不能代替 Bearer token
        const auth = await api.auth<{ ok?: boolean }>(pass, '').catch(() => null);
        if (auth?.ok === false || (!auth && pass)) throw new Error('会话认证已失效，请重新进入集群');
        state.selectedIp = sel.ip;
        state.selectedName = sel.name || sel.ip;
        state.clusterPass = pass;
      }
    } catch {
      // 会话损坏或重新认证失败时清除会话标记，防止门禁误放行
      sessionStorage.removeItem('mssqlha-selected');
      if (sel?.ip) sessionStorage.removeItem(`mssqlha-authed-${sel.ip}`);
    }
    // 草稿集群：会话里记着名字，草稿本体在 localStorage
    const draftName = sessionStorage.getItem('mssqlha-draft') || '';
    const draft = draftName ? loadDrafts().find((d) => d.name === draftName) : null;
    if (draft) {
      state.draft = draft;
      state.selectedIp = '';
      state.selectedName = draft.name;
      state.clusterPass = draft.pass;
    }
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
export async function enterCluster(ip: string, name: string, pass = '') {
  await api.setTarget(ip);
  state.draft = null;
  sessionStorage.removeItem('mssqlha-draft');
  state.selectedIp = ip;
  state.selectedName = name || ip;
  // 密码存会话存储：dev 热重载/刷新后仍能续用（在加入节点、初始化集群时要用明文密码）
  const pass0 = pass || sessionStorage.getItem(`mssqlha-pass-${ip}`) || '';
  state.clusterPass = pass0;
  if (pass0) sessionStorage.setItem(`mssqlha-pass-${ip}`, pass0);
  sessionStorage.setItem(`mssqlha-authed-${ip}`, '1');
  sessionStorage.setItem('mssqlha-selected', JSON.stringify({ ip, name: state.selectedName }));
  state.cluster = await api.status();
  try { state.plan = await api.plan(); } catch { /* 远端无备份计划时保持空 */ }
  try { state.files = await api.files(); } catch { /* 同上 */ }
  try {
    const r = await api.logs(200).catch(() => ({ lines: [] as LogLine[] }));
    state.logs = (r as any).lines ?? [];
  } catch { /* 保持空 */ }
  navigate('cluster');
}

/** 进入尚未绑定节点的草稿集群：不连任何 agent，只带集群信息进管理页等节点加入 */
export function enterDraft(d: DraftCluster) {
  state.draft = d;
  state.selectedIp = '';
  state.selectedName = d.name;
  state.clusterPass = d.pass;
  state.cluster = null;
  state.plan = null;
  state.files = [];
  state.logs = [];
  sessionStorage.setItem('mssqlha-draft', d.name);
  sessionStorage.removeItem('mssqlha-selected');
  navigate('cluster');
}

export function navigate(page: PageKey) {
  state.page = page;
  if (window.location.hash !== `#/${page}`) window.history.replaceState(null, '', `#/${page}`);
}

/** 旧版本 hash 兼容：pair/overview→cluster，backup/settings→config；空/未知→select 入口 */
const LEGACY_PAGE: Record<string, PageKey> = {
  pair: 'cluster', overview: 'cluster', backup: 'config', settings: 'config',
  cluster: 'cluster', files: 'files', maintenance: 'maintenance', config: 'config', about: 'about', select: 'select', '': 'select',
  selec: 'select', // 容错：地址栏缺字母的拼写也回到入口
};
export function pageFromHash(): PageKey {
  const h = window.location.hash.replace(/^#\/?/, '');
  return LEGACY_PAGE[h] ?? 'select';
}
