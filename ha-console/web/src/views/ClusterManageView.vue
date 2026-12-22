<script setup lang="ts">
import { computed, onMounted, onUnmounted, reactive, ref, watch } from 'vue';
import { MessagePlugin } from 'tdesign-vue-next';
import { api, callAt } from '@/api/bridge';
import { enterCluster, navigate, removeDraft, saveKnown, state } from '@/stores/app';
import { RefreshIcon } from 'tdesign-icons-vue-next';
import { EditIcon } from 'tdesign-icons-vue-next';
import type { ClusterAccount, ClusterBrief, ClusterStatus, DbInstance, HaNode } from '@/types';

/** 草稿集群：只有控制端本地信息，还没有任何节点承载 */
const isDraft = computed(() => !!state.draft && !state.selectedIp);

const busy = ref(false);
const loading = ref(false);
const refreshing = ref(false);
// 加入节点（发现只返回未入集群的节点，已入集群的不再对外发布）
const showJoin = ref(false);
const showInit = ref(false);
const joinTarget = ref('');
// 当前集群已加入设备上的实例：RPC 直接发给该设备自身 agent，ip 传 loopback 命中本地 join 分支
let directJoin: { target: string; localAddr: string } | null = null;
// 加入时数据库由 agent 自动初始化（建 ha_admin，密码=集群密码）；容器版没 SA 凭证时这里补填一次
const needSa = ref(false);
const saUser = ref('sa');
const saPass = ref('');
const discovering = ref(false);
const online = ref<ClusterBrief[]>([]);
const joinableDevices = ref<ClusterBrief[]>([]);
const joinableItems = computed(() => {
  const cur = state.cluster?.clusterId || '';
  const out: Array<{ dev: ClusterBrief; inst: any }> = [];
  for (const dev of joinableDevices.value) {
    for (const inst of dev.instances ?? []) {
      if (inst.joined) continue;
      if (inst.ownerClusterId && inst.ownerClusterId !== cur) continue;
      out.push({ dev, inst });
    }
  }
  return out;
});
const hostOnly = (s: string) => (s || '').split(':')[0];
/** 旧版 agent 首次启动残留的空占位节点：同 IP 已有真实实例时不应显示 */
function isPlaceholderNodeRow(n: HaNode): boolean {
  return !(n.instanceKey || '').trim() && !(nodePort(n) || 0) && !(n.mssql?.length);
}
function dropPlaceholderNodes(list: HaNode[]): HaNode[] {
  const validIps = new Set(list.filter((n) => !isPlaceholderNodeRow(n)).map((n) => n.ip));
  return list.filter((n) => !(isPlaceholderNodeRow(n) && validIps.has(n.ip)));
}
const selfRaw = computed(() => state.selectedIp || '');
const selfHost = computed(() => hostOnly(selfRaw.value));
function nodeTarget(n: HaNode): string {
  if (hostOnly(n.ip) === selfHost.value && selfRaw.value) return selfRaw.value;
  return `${n.ip}:${n.agentPort || 18630}`;
}
function ipTarget(ip: string): string {
  if (ip === selfHost.value && selfRaw.value) return selfRaw.value;
  const n = (state.cluster?.nodes ?? []).find((x) => x.ip === ip && x.agentPort);
  return `${ip}:${n?.agentPort || 18630}`;
}
const dbInstances = ref<DbInstance[]>([]);
const dbLoading = ref(false);
const selectedDbPort = ref<number | undefined>(undefined);
type DetailInstance = DbInstance & { instanceKey?: string; missing?: boolean };
const detailInstances = ref<DetailInstance[]>([]);
const detailAgentInfo = ref<{ port?: number; version?: string; os?: string } | null>(null);
const detailLoading = ref(false);
const targetOs = ref('');
const title = computed(() => state.draft?.name || state.cluster?.clusterName || state.selectedName || state.cluster?.clusterId || '未命名集群');
const nodeCount = computed(() => state.cluster?.nodes.length ?? 0);
const selectedKeys = ref<Array<string | number>>([]);
const tableNodes = computed(() => {
  const seen = new Set();
  const filtered = dropPlaceholderNodes(state.cluster?.nodes ?? []).filter((n) => {
    const k = `${n.ip}:${nodePort(n) || 0}`;
    if (seen.has(k)) return false;
    seen.add(k);
    return true;
  });
  const sorted = [...filtered].sort((a, b) => {
    if (a.role === 'primary' && b.role !== 'primary') return -1;
    if (a.role !== 'primary' && b.role === 'primary') return 1;
    if (a.ip !== b.ip) return a.ip.localeCompare(b.ip);
    return nodePort(a) - nodePort(b);
  });
  return sorted.map((n) => ({ ...n, _key: `${n.ip}:${nodePort(n) || 0}` }));
});

const selectedNode = computed<HaNode | null>(() => {
  const nodes = state.cluster?.nodes ?? [];
  const key = selectedKeys.value[0];
  return nodes.find((n) => `${n.ip}:${nodePort(n) || 0}` === key) ?? (nodes.length ? nodes[0] : null);
});
function onSelectChange(keys: Array<string | number>) { selectedKeys.value = keys.slice(0, 1); }

type NodeHealth = 'online' | 'ready' | 'undeployed' | 'dbdown' | 'offline' | 'sync_error' | 'sync_lag';
const SYNC_LAG_WARN_SEC = 30;
// 优先判 agent 存活，再看数据库进程，最后看 Ha 用户验证结果；主状态只表达节点可用性，
// 普通同步中不提升为主状态，同步异常/延迟持续超阈值才在主状态提示
function nodeDeployed(n?: HaNode | null): boolean {
  if (!n) return false;
  return !!n.mssqlDeployed || (n.dbRunning !== false && (n.mssql ?? []).some((c) => c.ok));
}
function health(n: HaNode): NodeHealth {
  if (!n.online) return 'offline';
  if (n.dbRunning === false) return 'dbdown';
  if (!nodeDeployed(n)) return 'undeployed';
  if (state.cluster?.phase !== 'operational') return 'ready';
  if (n.syncState === 'error') return 'sync_error';
  if (n.syncState === 'syncing' && (n.syncLagSec ?? 0) > SYNC_LAG_WARN_SEC) return 'sync_lag';
  return 'online';
}
const healthText = { online: '在线', ready: '已就绪', undeployed: '未就绪', dbdown: '数据库未运行', offline: '离线', sync_error: '同步异常', sync_lag: '同步延迟高' } as const;
const healthTheme = { online: 'success', ready: 'warning', undeployed: 'warning', dbdown: 'danger', offline: 'danger', sync_error: 'danger', sync_lag: 'warning' } as const;
function syncStateTheme(s?: string): 'default' | 'primary' | 'success' | 'warning' | 'danger' {
  if (s === 'primary') return 'primary';
  if (s === 'syncing') return 'success';
  if (s === 'init') return 'warning';
  if (s === 'error') return 'danger';
  return 'default';
}
function syncLagColor(n?: HaNode): string {
  if (n?.syncState === 'error') return '#d54941';
  if (n?.syncState === 'syncing' && (n.syncLagSec ?? 0) > SYNC_LAG_WARN_SEC) return '#b26a00';
  return '#666';
}

/** 数据同步（日志传送/复制）相关文案 */
const showSyncDialog = ref(false);
const syncDbs = ref<string[]>([]);
const syncDbOptions = ref<string[]>([]);
const syncLogSec = ref(5);
const syncDbSecs = ref<Record<string, number>>({});
const syncBusy = ref(false);
watch(syncDbs, (dbs) => {
  for (const d of dbs) if (syncDbSecs.value[d] == null) syncDbSecs.value[d] = syncLogSec.value || 5;
}, { deep: true });
function syncChannelLabel(ch?: string): string {
  if (ch === 'logship') return '日志传送';
  if (ch === 'replication') return '事务复制';
  return ch || '未启用';
}
function syncStateLabel(n?: HaNode): string {
  if (!n || n.online === false || n.dbRunning === false) return '已停止';
  const s = n?.syncState;
  if (!s || s === 'off') return '未启用';
  if (s === 'primary') return '主库';
  if (s === 'syncing') return '同步中';
  if (s === 'init') return '初始化中';
  if (s === 'error') return '同步异常';
  return s;
}
function syncLagText(n?: HaNode): string {
  if (!n || n.online === false || n.dbRunning === false || !nodeDeployed(n)) return '-';
  if (!n.syncState || n.syncState === 'off') return '-';
  if (n.syncState === 'error') return '异常';
  if (n.syncState === 'init') return '初始化中';
  if (n.syncState === 'primary') return '0 s';
  return `${n.syncLagSec ?? 0} s`;
}
async function openSyncDialog() {
  syncDbs.value = [...(state.cluster?.sync?.databases ?? [])];
  syncLogSec.value = 5;
  syncDbSecs.value = {};
  // 同步库列表来自当前选中实例（同 agent 多实例按 dbPort 隔离）
  try {
    const n = selectedNode.value ?? (state.cluster?.nodes ?? [])[0];
    if (n) {
      await api.setTarget(nodeTarget(n));
      const p = nodePort(n) || undefined;
      const r = await api.syncDatabases(p);
      syncDbOptions.value = r.databases ?? [];
      const cur = await api.syncStatus(p).catch(() => null);
      const def = Number(cur?.logSec ?? 5) || 5;
      syncLogSec.value = def;
      const m: Record<string, number> = {};
      for (const d of syncDbOptions.value) m[d] = cur?.logSecByDb?.[d] ?? def;
      if (cur?.databases?.length) syncDbs.value = [...cur.databases];
      for (const d of syncDbs.value) if (m[d] == null) m[d] = cur?.logSecByDb?.[d] ?? def;
      syncDbSecs.value = m;
    }
  } catch { syncDbOptions.value = []; }
  showSyncDialog.value = true;
}
async function forEachNodeAgent(fn: (node: HaNode) => Promise<void>): Promise<{ ok: number; err: string }> {
  let ok = 0; let err = '';
  for (const n of tableNodes.value) {
    try { await api.setTarget(nodeTarget(n)); await fn(n); ok += 1; }
    catch (e) { err = e instanceof Error ? e.message : String(e); }
  }
  if (selfRaw.value) { try { await api.setTarget(selfRaw.value); } catch {} }
  return { ok, err };
}
async function startSyncAll() {
  const dbs = [...syncDbs.value];
  if (!dbs.length) { MessagePlugin.warning('请至少选择一个同步数据库'); return; }
  const logSecByDb: Record<string, number> = {};
  for (const d of dbs) logSecByDb[d] = Number(syncDbSecs.value[d] ?? syncLogSec.value) || 5;
  syncBusy.value = true;
  try {
    const { ok, err } = await forEachNodeAgent(async (n) => {
      const p = nodePort(n) || undefined;
      await api.syncSet(dbs, syncLogSec.value, p, logSecByDb);
      await api.syncStart(dbs, p);
    });
    if (ok) MessagePlugin.success(`同步已启动（${ok} 个实例，${dbs.length} 个库）${err ? '；部分节点失败：' + err : ''}`);
    else MessagePlugin.error(err || '没有可达节点');
    showSyncDialog.value = false;
    await refresh(false);
  } finally { syncBusy.value = false; }
}
async function stopSyncAll() {
  syncBusy.value = true;
  try {
    const { ok, err } = await forEachNodeAgent(async (n) => { await api.syncStop(nodePort(n) || undefined); });
    if (ok) MessagePlugin.success('同步已暂停'); else MessagePlugin.error(err || '没有可达节点');
    await refresh(false);
  } finally { syncBusy.value = false; }
}
async function reseedAll() {
  syncBusy.value = true;
  try {
    const { ok, err } = await forEachNodeAgent(async (n) => { await api.syncReseed(nodePort(n) || undefined); });
    if (ok) MessagePlugin.success('已触发重新全量'); else MessagePlugin.error(err || '没有可达节点');
    await refresh(false);
  } finally { syncBusy.value = false; }
}

// ---- 账号管理 ----
const showAccounts = ref(false);
const accounts = ref<ClusterAccount[]>([]);
const accountsLoading = ref(false);
const accountDbOptions = ref<string[]>([]);
const accountBusy = ref(false);
const showAccountAdd = ref(false);
const addForm = reactive({ account: '', databases: [] as string[], permission: 'ro', password: '' });
const showAccountEdit = ref(false);
const editForm = reactive({ account: '', databases: [] as string[], permission: 'ro', enabled: true, password: '' });
const showAccountReset = ref(false);
const resetForm = reactive({ account: '', databases: [] as string[], permission: 'ro', password: '', kind: 'user' as 'user' | 'ha_sys' | 'ha_admin' });
const adminCurrentPw = ref('');
const showAdminPw = ref(false);
function permLabel(p?: string) { return p === 'rw' ? '读写' : '只读'; }
function genPassword(len = 16) {
  const chars = 'ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789!@#$%';
  let out = '';
  try {
    const c = (globalThis as any).crypto;
    if (c && typeof c.getRandomValues === 'function') {
      const arr = new Uint32Array(len);
      c.getRandomValues(arr);
      for (let i = 0; i < len; i++) out += chars[arr[i] % chars.length];
      return out;
    }
  } catch { /* fallback below */ }
  for (let i = 0; i < len; i++) out += chars[Math.floor(Math.random() * chars.length)];
  return out;
}
function accountDbLabel(a: ClusterAccount) {
  if (a.builtIn) return '全部数据库';
  return (a.databases ?? []).join('、') || '-';
}
async function loadAccounts() {
  accountsLoading.value = true;
  try {
    if (state.selectedIp) { try { await api.setTarget(state.selectedIp); } catch {} }
    const r = await api.accountList();
    accounts.value = r.accounts ?? [];
    const d = await api.syncDatabases().catch(() => ({ databases: [] as string[] }));
    accountDbOptions.value = d.databases ?? [];
  } catch (e) { MessagePlugin.error(e instanceof Error ? e.message : String(e)); }
  finally { accountsLoading.value = false; }
}
async function openAccounts() {
  showAccounts.value = true;
  await loadAccounts();
}
async function openAccountAdd() {
  addForm.account = ''; addForm.databases = []; addForm.permission = 'ro'; addForm.password = '';
  if (!accountDbOptions.value.length) {
    try {
      if (state.selectedIp) await api.setTarget(state.selectedIp);
      const d = await api.syncDatabases();
      accountDbOptions.value = d.databases ?? [];
    } catch {}
  }
  showAccountAdd.value = true;
}
function resultSummary(results: Record<string, { ok: boolean; message: string }> | undefined): string {
  if (!results) return '';
  const okN = Object.values(results).filter((r) => r.ok).length;
  const fails = Object.entries(results).filter(([, r]) => !r.ok).map(([ip, r]) => `${ip}:${r.message}`);
  return fails.length ? `成功 ${okN} 个节点；失败：${fails.join('；')}` : `已同步 ${okN} 个节点`;
}
async function submitAccountAdd() {
  const f = addForm;
  if (!f.account.trim()) { MessagePlugin.warning('请输入账户'); return; }
  if (!f.databases.length) { MessagePlugin.warning('请选择数据库'); return; }
  if (!f.password) { MessagePlugin.warning('请输入密码'); return; }
  accountBusy.value = true;
  try {
    if (state.selectedIp) await api.setTarget(state.selectedIp);
    const r = await api.accountCreate(f.account.trim(), f.databases, f.permission, f.password);
    MessagePlugin.success(resultSummary(r.results));
    f.password = '';
    showAccountAdd.value = false;
    await loadAccounts();
  } catch (e) { MessagePlugin.error(e instanceof Error ? e.message : String(e)); }
  finally { accountBusy.value = false; }
}
async function copyAdminPw() {
  const text = adminCurrentPw.value;
  if (!text) { MessagePlugin.warning('暂无可复制的密码'); return; }
  try {
    if (navigator.clipboard?.writeText) {
      await navigator.clipboard.writeText(text);
    } else {
      const ta = document.createElement('textarea');
      ta.value = text;
      ta.style.position = 'fixed';
      ta.style.opacity = '0';
      document.body.appendChild(ta);
      ta.select();
      const ok = document.execCommand('copy');
      document.body.removeChild(ta);
      if (!ok) throw new Error('copy failed');
    }
    MessagePlugin.success('当前密码已复制');
  } catch { MessagePlugin.error('复制失败，请手动选择密码复制'); }
}
async function openAccountReset(a: ClusterAccount) {
  resetForm.account = a.account;
  resetForm.databases = a.builtIn ? [] : [...(a.databases ?? [])];
  resetForm.permission = a.permission || 'ro';
  resetForm.password = '';
  resetForm.kind = a.builtIn === 'ha_sys' ? 'ha_sys' : (a.builtIn === 'ha_admin' ? 'ha_admin' : 'user');
  adminCurrentPw.value = '';
  showAdminPw.value = false;
  showAccountReset.value = true;
  if (resetForm.kind === 'ha_admin') {
    try {
      if (state.selectedIp) await api.setTarget(state.selectedIp);
      const r = await api.accountViewPassword('ha_admin');
      adminCurrentPw.value = r.password || '';
    } catch { adminCurrentPw.value = ''; }
  }
}
async function submitAccountReset() {
  const f = resetForm;
  accountBusy.value = true;
  try {
    if (state.selectedIp) await api.setTarget(state.selectedIp);
    if (f.kind === 'ha_sys') {
      const r = await api.accountResetHaSys();
      MessagePlugin.success(`ha_sys 密码已重置：${resultSummary(r.results)}`);
    } else if (f.kind === 'ha_admin') {
      if (!f.password) { MessagePlugin.warning('请输入新密码'); return; }
      const r = await api.accountResetAdminPassword(f.password);
      MessagePlugin.success(`ha_admin 密码已重置：${resultSummary(r.results)}`);
    } else {
      if (!f.password) { MessagePlugin.warning('请输入新密码'); return; }
      if (!f.databases.length) { MessagePlugin.warning('请选择数据库'); return; }
      const r = await api.accountResetPassword(f.account, f.password, f.databases, f.permission);
      MessagePlugin.success(resultSummary(r.results));
    }
    f.password = '';
    showAccountReset.value = false;
    await loadAccounts();
  } catch (e) { MessagePlugin.error(e instanceof Error ? e.message : String(e)); }
  finally { accountBusy.value = false; }
}

function openAccountEdit(a: ClusterAccount) {
  editForm.account = a.account;
  editForm.databases = [...(a.databases ?? [])];
  editForm.permission = a.permission || 'ro';
  editForm.enabled = a.enabled !== false;
  editForm.password = '';
  showAccountEdit.value = true;
}
async function submitAccountEdit() {
  const f = editForm;
  if (!f.databases.length) { MessagePlugin.warning('请至少选择一个数据库'); return; }
  accountBusy.value = true;
  try {
    if (state.selectedIp) await api.setTarget(state.selectedIp);
    const r = await api.accountUpdate(f.account, f.databases, f.permission, f.enabled, f.password || '');
    MessagePlugin.success(`账户已更新：${resultSummary(r.results)}`);
    f.password = '';
    showAccountEdit.value = false;
    await loadAccounts();
  } catch (e) { MessagePlugin.error(e instanceof Error ? e.message : String(e)); }
  finally { accountBusy.value = false; }
}
async function deleteAccount() {
  const f = editForm;
  if (!f.account) return;
  accountBusy.value = true;
  try {
    if (state.selectedIp) await api.setTarget(state.selectedIp);
    const r = await api.accountDelete(f.account);
    MessagePlugin.success(`账户已删除：${resultSummary(r.results)}`);
    showAccountEdit.value = false;
    await loadAccounts();
  } catch (e) { MessagePlugin.error(e instanceof Error ? e.message : String(e)); }
  finally { accountBusy.value = false; }
}

/** 集群阶段中文名：unpaired 未配对 / paired 已配对（橙） / operational 运行中（绿） */
const phaseText = computed(() => {
  const p = state.cluster?.phase ?? '';
  const map: Record<string, string> = { unpaired: '未配对', paired: '已配对', operational: '运行中' };
  return map[p] ?? (p || '-');
});

function osDisplay(os?: string, n?: HaNode): string {
  const o = (os || '').toLowerCase();
  if (o.includes('win')) return 'Windows';
  if (o.includes('linux')) return 'Linux';
  if (o.includes('podman')) return 'Podman';
  if (o.includes('docker')) return 'Docker';
  // 容器化节点：mssql 验证记录了容器名，按运行时显示
  if (n?.mssql?.some((c) => c.container)) return 'Podman';
  return os || '-';
}
function nodePort(n: HaNode): number {
  const ok = n.mssql?.find((c) => c.ok);
  return (ok ?? n.mssql?.[0])?.port ?? 0;
}
function roleLabel(role?: string): string {
  return role === 'primary' ? '主节点' : '从节点';
}
function isJoinedInstance(inst: DbInstance): boolean {
  return (state.cluster?.nodes ?? []).some((n) => n.ip === inst.ip && nodePort(n) === inst.hostPort);
}
function isOtherCluster(inst: DbInstance): boolean {
  const cur = state.cluster?.clusterId || '';
  return !!inst.ownerClusterId && inst.ownerClusterId !== cur;
}
function osLabel(kind: string, os?: string): string {
  if (kind === 'podman') return 'Podman';
  if (kind === 'docker') return 'Docker';
  return osDisplay(os);
}
async function joinInstance(ip: string, port: number) {
  joinTarget.value = ip;
  selectedDbPort.value = port;
  await doJoin();
}

const nodeCols = [
  { colKey: 'row-select', type: 'single' as const, width: 48 },
  { colKey: 'ip', title: 'IP', width: 160 },
  { colKey: 'port', title: '端口' },
  { colKey: 'os', title: '系统' },
  { colKey: 'role', title: '角色' },
  { colKey: 'health', title: '状态' },
  { colKey: 'lagMs', title: '延迟' },
];

// 节点表完全以 agent 上报为准；清掉旧版本地缓存的幽灵节点
try {
  if (localStorage.getItem('mssqlha.storageVersion') !== '5') {
    localStorage.removeItem('mssqlha.globalNodes');
    for (let i = localStorage.length - 1; i >= 0; i--) {
      const k = localStorage.key(i);
      if (k && k.startsWith('mssqlha.extraNodes.')) localStorage.removeItem(k);
    }
    localStorage.setItem('mssqlha.storageVersion', '5');
  }
} catch {}
// 成员表互通：记录上次推给 agent 的节点表签名与时间，避免每 2 秒重复推
let lastSyncSig = '';
let lastSyncAt = 0;

const dbInstCache = new Map<string, { at: number; list: DbInstance[] }>();
// 节点在线探测：单次失败不立即置离线，保留上次成功结果，连续 2 次失败才判离线
const agentProbeCache = new Map<string, ClusterStatus>();
const agentProbeFails = new Map<string, number>();
let refreshInFlight = false;
let suppressPollRefresh = false;
let refreshEpoch = 0;
async function refresh(showLoading = true) {
  if (isDraft.value) return; // 草稿集群没有 agent 可连
  // 移除实例期间暂停轮询刷新，避免用旧节点表覆盖正在同步删除结果的各 agent
  if (suppressPollRefresh) return;
  if (refreshInFlight) return;
  refreshInFlight = true;
  const epoch = refreshEpoch;
  const isStale = () => suppressPollRefresh || epoch !== refreshEpoch;
  if (showLoading) loading.value = true;
  try {
    const selfIp = state.selectedIp || '';
    // 选中 agent 的状态；连不上时 st 为 null，后面统一按 IP 置离线
    let st: ClusterStatus | null = null;
    let rtt = 0;
    if (selfIp) {
      try {
        await api.setTarget(selfIp);
        const t0 = performance.now();
        st = await api.status(5000);
        rtt = Math.round(performance.now() - t0);
      } catch { st = null; }
    }
    if (st?.nodes?.length) { for (const n of st.nodes) n.lagMs = rtt; }
    // 汇总节点：以当前 agent 上报为准，离线时保留上次视图（按 ip+端口去重）
    const nodes: HaNode[] = [];
    const srcNodes = st?.nodes?.length ? st.nodes : (state.cluster?.nodes ?? []);
    for (const n of [...srcNodes]) {
      if (!n?.ip) continue;
      if (nodes.some((x) => x.ip === n.ip && nodePort(x) === nodePort(n))) continue;
      const copy = { ...n };
      nodes.push(copy);
    }
    {
      const cleaned = dropPlaceholderNodes(nodes);
      nodes.length = 0;
      nodes.push(...cleaned);
    }
    // 每个 IP 只探测一次 agent：同一台机器的所有端口共享同一份存活结论
    const agentState = new Map<string, ClusterStatus | null>();
    for (const ip of [...new Set(nodes.map((n) => n.ip))]) {
      if (st && ip === selfHost.value) {
        agentState.set(ip, st);
        agentProbeCache.set(ip, st);
        agentProbeFails.delete(ip);
        // 同一台设备的多个实例共享同一份存活结论
        for (const n of nodes) { if (n.ip === ip) n.lagMs = rtt; }
        continue;
      }
      try {
        const t1 = performance.now();
        await api.setTarget(ipTarget(ip));
        const s = await api.status(5000);
        if (!s) throw new Error('empty status');
        const cost = Math.round(performance.now() - t1);
        for (const n of nodes) { if (n.ip === ip) n.lagMs = cost; }
        agentState.set(ip, s);
        agentProbeCache.set(ip, s);
        agentProbeFails.delete(ip);
      } catch {
        const fails = (agentProbeFails.get(ip) ?? 0) + 1;
        agentProbeFails.set(ip, fails);
        const cached = agentProbeCache.get(ip);
        if (fails < 2 && cached) agentState.set(ip, cached);
        else agentState.set(ip, null);
      }
    }
    // agent 连不上 → 该 IP 下所有节点统一“离线”，不再区分数据库状态
    const needDbCheck: HaNode[] = [];
    for (const n of nodes) {
      const s = agentState.get(n.ip) ?? null;
      if (!s) { n.online = false; continue; }
      n.online = true;
      const sn = (s.nodes ?? []).find((x) => x.ip === n.ip && nodePort(x) === nodePort(n));
      if (sn) {
        n.dbRunning = sn.dbRunning ?? true;
        n.mssqlDeployed = sn.mssqlDeployed ?? n.mssqlDeployed;
        if (sn.mssql?.length) n.mssql = sn.mssql;
        n.mssqlDeployed = nodeDeployed(n);
        n.phase = sn.phase ?? n.phase;
        if (sn.os) n.os = sn.os;
        if (sn.role) n.role = sn.role;
        if (sn.isLeader !== undefined) n.isLeader = sn.isLeader;
        if (sn.syncDb !== undefined) n.syncDb = sn.syncDb;
        if (sn.syncChannel) n.syncChannel = sn.syncChannel;
        if (sn.syncState) n.syncState = sn.syncState;
        if (sn.syncLagSec !== undefined) n.syncLagSec = sn.syncLagSec;
        if (sn.deviceId) n.deviceId = sn.deviceId;
        if (sn.instanceKey) n.instanceKey = sn.instanceKey;
        if (sn.agentPort) n.agentPort = sn.agentPort;
      } else {
        // agent 只登记了集群内的一个端口，多实例节点靠 dbInstances 判定
        const anyNode = (s.nodes ?? [])[0];
        if (anyNode?.os) n.os = anyNode.os;
        if (anyNode?.phase) n.phase = anyNode.phase;
        if (anyNode?.mssqlDeployed) n.mssqlDeployed = true;
        if (anyNode?.agentPort) n.agentPort = anyNode.agentPort;
        needDbCheck.push(n);
      }
    }
    // 主副角色：从任一可达 agent 的 leader 信息推导（不依赖本机 agent 是否在线）
    let leaderKey = '';
    for (const s of agentState.values()) {
      if (!s) continue;
      const snodes = s.nodes ?? [];
      const leader = snodes.find((x) => s.leaderId && x.id === s.leaderId) ?? snodes.find((x) => x.isLeader);
      if (leader?.ip) {
        const lp = (leader.mssql?.find?.((c: any) => c.ok) ?? leader.mssql?.[0])?.port ?? leader.mssql?.[0]?.port ?? 0;
        leaderKey = `${leader.ip}:${lp || 0}`;
        break;
      }
    }
    if (leaderKey) {
      let assigned = false;
      for (const n of nodes) {
        const k = `${n.ip}:${nodePort(n) || 0}`;
        const isPrimary = !assigned && k === leaderKey;
        if (isPrimary) assigned = true;
        n.role = isPrimary ? 'primary' : 'secondary';
        n.isLeader = isPrimary;
      }
    }
    // 可达但未在 status 登记的端口，用 dbInstances 校验真实运行状态（按 IP 缓存 60s，避免轮询反复查开销大）
    for (const ip of [...new Set(needDbCheck.map((n) => n.ip))]) {
      const rows = needDbCheck.filter((n) => n.ip === ip);
      try {
        let list: DbInstance[] = [];
        const cached = dbInstCache.get(ip);
        if (cached && Date.now() - cached.at < 60000) {
          list = cached.list;
        } else {
          await api.setTarget(ipTarget(ip));
          list = (await api.dbInstances())?.instances ?? [];
          dbInstCache.set(ip, { at: Date.now(), list });
        }
        for (const m of rows) {
          const inst = list.find((x: any) => x.ip === m.ip && x.hostPort === nodePort(m));
          if (inst) m.dbRunning = !!inst.running;
          else if (list.some((x: any) => x.ip === m.ip)) {
            m.dbRunning = list.some((x: any) => x.ip === m.ip && x.running);
          }
          if (list.length) {
            m.mssqlDeployed = true;
            // 只有容器化实例才用运行时覆盖系统类型；native 实例保留 agent 上报的 windows/linux
            const any = list.find((x: any) => x.running) ?? list[0];
            const rt = String(any?.runtime || any?.kind || '').toLowerCase();
            if (rt === 'podman' || rt === 'docker') m.os = rt;
          }
        }
      } catch {
        // dbInstances 不可用时保留 status 结论，避免误报“数据库未运行”
      }
    }
    // VIP 汇总：老 agent 可能仍返回 192.168.1.100/101 默认值，优先取任意 agent 的非默认值
    const isDefaultVip = (v?: string) => !v || v === '192.168.1.100' || v === '192.168.1.101';
    let vipPick: { rw: string; ro: string; mask: string; gateway: string } | null = null;
    for (const s of agentState.values()) {
      if (s && !isDefaultVip(s.vipRw)) {
        vipPick = { rw: s.vipRw, ro: s.vipRo, mask: (s as any).vipMask || '', gateway: (s as any).vipGateway || '' };
        break;
      }
    }
    if (!vipPick && state.cluster && !isDefaultVip(state.cluster.vipRw)) {
      vipPick = { rw: state.cluster.vipRw, ro: state.cluster.vipRo || '', mask: (state.cluster as any).vipMask || '', gateway: (state.cluster as any).vipGateway || '' };
    }
    if (!vipPick) {
      // 控制端本地缓存兜底（agent 重启/换节点后仍显示正确 VIP）
      try {
        const cid = state.cluster?.clusterId || state.cluster?.clusterName || '';
        const raw = cid ? localStorage.getItem(`mssqlha.vip.${cid}`) : null;
        if (raw) { const c = JSON.parse(raw); if (!isDefaultVip(c.rw)) vipPick = { rw: c.rw, ro: c.ro || '', mask: c.mask || '', gateway: c.gateway || '' }; }
      } catch {}
    }
    const applyVip = (target: any) => {
      if (!target || !vipPick) return;
      target.vipRw = vipPick.rw;
      if (vipPick.ro) target.vipRo = vipPick.ro;
      if (vipPick.mask) target.vipMask = vipPick.mask;
      if (vipPick.gateway) target.vipGateway = vipPick.gateway;
    };
    if (selfRaw.value) { try { await api.setTarget(selfRaw.value); } catch {} }
    if (isStale()) return;
    // 成员表互通：控制台持有全量视图，定期推给各 agent（自动选主 / 只读 VIP 需要各节点认识彼此）
    {
      const sig = nodes.map((n) => `${n.ip}:${nodePort(n)}:${n.id}`).sort().join('|');
      const now = Date.now();
      if (nodes.length > 1 && (sig !== lastSyncSig || now - lastSyncAt > 20000)) {
        lastSyncSig = sig;
        lastSyncAt = now;
        for (const ip of [...new Set(nodes.map((n) => n.ip))]) {
          if (!agentState.get(ip)) continue;
          if (isStale()) return;
          try {
            await api.setTarget(ipTarget(ip));
            await api.syncNodes(nodes);
          } catch { /* 旧版 agent 没有 cluster.syncNodes */ }
        }
        if (selfRaw.value) { try { await api.setTarget(selfRaw.value); } catch {} }
      }
    }
    if (isStale()) return;
    if (st) {
      applyVip(st);
      if (!st.vipRw && state.cluster?.vipRw) st.vipRw = state.cluster.vipRw;
      if (!st.vipRo && state.cluster?.vipRo) st.vipRo = state.cluster.vipRo;
      if (!st.sync && state.cluster?.sync) st.sync = state.cluster.sync;
      st.nodes = nodes;
      state.cluster = st;
    } else if (state.cluster) {
      // agent 不可达：保留集群元信息，只把节点状态改成离线
      const next = { ...state.cluster, nodes };
      applyVip(next);
      state.cluster = next;
    }
    // 头部展示用：跟随最近一次刷新结果
    if (state.cluster?.vipRw) vipRw.value = state.cluster.vipRw;
    if (state.cluster?.vipRo) vipRo.value = state.cluster.vipRo;
    // 缓存到控制端，避免下次被老 agent 的默认 VIP 覆盖
    try {
      const cid = state.cluster?.clusterId || state.cluster?.clusterName || '';
      if (cid && state.cluster?.vipRw && !isDefaultVip(state.cluster.vipRw)) {
        localStorage.setItem(`mssqlha.vip.${cid}`, JSON.stringify({
          rw: state.cluster.vipRw, ro: state.cluster.vipRo,
          mask: (state.cluster as any).vipMask, gateway: (state.cluster as any).vipGateway,
        }));
      }
    } catch {}
  } catch { /* 保持旧状态 */ } finally { refreshInFlight = false; if (showLoading) loading.value = false; }
}

// 标题旁刷新图标：手动重拉集群状态
async function doRefresh() {
  if (refreshing.value) return;
  refreshing.value = true;
  try {
    await refresh(false);
  } finally {
    refreshing.value = false;
  }
}

async function openJoin() {
  joinTarget.value = '';
  needSa.value = false;
  saUser.value = 'sa';
  saPass.value = '';
  dbInstances.value = [];
  selectedDbPort.value = undefined;
  joinableDevices.value = [];
  directJoin = null;
  showJoin.value = true;
  await discover();
}
async function discover() {
  discovering.value = true;
  try {
    // factory 未入集群设备走原有发现；当前集群已加入设备上的未加入实例走带集群 ID 的授权发现
    const [found, joinable] = await Promise.all([
      api.scanOnline().catch(() => [] as ClusterBrief[]),
      api.scanJoinable(state.cluster?.clusterId || '').catch(() => [] as ClusterBrief[]),
    ]);
    online.value = found.filter((b) => b.factory);
    joinableDevices.value = joinable;
    if (!online.value.length && !joinableItems.value.length) MessagePlugin.info('未发现可加入的新节点或未加入实例，可手动输入 host[:port] 加入');
  } catch (e) { MessagePlugin.error(e instanceof Error ? e.message : String(e)); }
  finally { discovering.value = false; }
}
function pickTarget(ip: string, agentPort?: number, isSelf?: boolean) {
  const raw = ip.trim();
  if (!raw) return;
  if (raw.includes(':')) joinTarget.value = raw;
  else if (isSelf) joinTarget.value = `127.0.0.1:${agentPort || 18630}`;
  else joinTarget.value = `${raw}:${agentPort || 18630}`;
  void loadDbInstances();
}
function pickDeviceInstance(dev: ClusterBrief, inst: any) {
  const port = dev.agentPort || 18630;
  const host = dev.isSelf ? '127.0.0.1' : dev.ip;
  directJoin = { target: `${host}:${port}`, localAddr: `127.0.0.1:${port}` };
  joinTarget.value = `${host}:${port}`;
  selectedDbPort.value = inst.dbPort;
  void doJoin();
}
function confirmManual() { joinTarget.value = joinTarget.value.trim(); void loadDbInstances(); }
async function loadDbInstances() {
  const ip = joinTarget.value.trim();
  if (!ip) { dbInstances.value = []; return; }
  dbLoading.value = true;
  targetOs.value = '';
  try {
    const st = await api.statusAt(ip).catch(() => null);
    targetOs.value = st?.nodes?.[0]?.os || '';
    const r = await api.dbInstancesAt(ip);
    dbInstances.value = r.instances ?? [];
    // 默认选中第一个可选实例
    const first = dbInstances.value.find((x) => x.selectable) ?? dbInstances.value[0];
    selectedDbPort.value = first?.hostPort;
  } catch (e) {
    dbInstances.value = [];
    MessagePlugin.error(e instanceof Error ? e.message : String(e));
  } finally {
    dbLoading.value = false;
  }
}
async function doJoin() {
  const ip = joinTarget.value.trim();
  const direct = directJoin;
  directJoin = null;
  if (!ip) { MessagePlugin.warning('请输入节点IP或点选发现的新节点'); return; }
  const pass = state.draft?.pass || state.clusterPass;
  if (!pass) { MessagePlugin.warning('缺少集群密码，请重新进入集群后再加入节点'); return; }
  busy.value = true;
  try {
    if (isDraft.value) {
      // 草稿集群：第一台节点就是集群的落地点，名称/密码在这里同步给 agent
      const draft = state.draft!;
      await api.setTarget(ip);
      const st = await api.create(draft.name, pass, needSa.value ? saUser.value.trim() : '', needSa.value ? saPass.value : '', selectedDbPort.value);
      // create 后集群已设置密码，必须重新认证拿 token，否则紧接着的 cluster.status 会未授权
      await api.quickConnect(ip, draft.pass);
      removeDraft(draft.name);
      saveKnown(ip, st.clusterName || draft.name, st.vipRw || '');
      showJoin.value = false;
      needSa.value = false;
      saPass.value = '';
      await enterCluster(ip, st.clusterName || draft.name, draft.pass);
      MessagePlugin.success(`集群已同步到节点 ${ip}，可继续加入更多节点`);
      return;
    }
    // 当前集群已加入设备的未加入实例：请求直接发给该设备自身 agent（ip=loopback 进入本地 join 分支），
    // 不受当前选中 agent / 并发刷新切换目标影响；普通新节点仍经当前集群 agent 远程调用 accept
    let joinedCluster: ClusterStatus;
    if (direct) {
      joinedCluster = await api.joinAt(
        direct.target,
        direct.localAddr,
        state.clusterPass,
        needSa.value ? saUser.value.trim() : '',
        needSa.value ? saPass.value : '',
        selectedDbPort.value,
      );
    } else if (state.selectedIp) {
      joinedCluster = await api.joinAt(
        state.selectedIp,
        ip,
        state.clusterPass,
        needSa.value ? saUser.value.trim() : '',
        needSa.value ? saPass.value : '',
        selectedDbPort.value,
      );
    } else {
      await api.setTarget(ip);
      joinedCluster = await api.join(
        ip,
        state.clusterPass,
        needSa.value ? saUser.value.trim() : '',
        needSa.value ? saPass.value : '',
        selectedDbPort.value,
      );
    }
    // 合并节点，避免只保留新节点而清空已有节点
    if (state.cluster && joinedCluster) {
      const merged = [...state.cluster.nodes];
      for (const n of joinedCluster.nodes ?? []) {
        const idx = merged.findIndex((x) => x.ip === n.ip && nodePort(x) === nodePort(n));
        if (idx >= 0) merged[idx] = { ...merged[idx], ...n };
        else merged.push(n);
      }
      state.cluster = { ...state.cluster, ...joinedCluster, nodes: merged };
      // 立即把合并后的全量节点表推给当前选中的 agent，避免轮询旧状态把新节点冲掉
      if (direct && state.selectedIp) {
        try { await callAt(state.selectedIp, 'cluster.syncNodes', { nodes: merged }, 10000); } catch {}
      }
    } else {
      state.cluster = joinedCluster;
    }
    sessionStorage.setItem(`mssqlha-authed-${state.selectedIp}`, '1');
    showJoin.value = false;
    needSa.value = false;
    saPass.value = '';
    const ipHost = hostOnly(ip);
    const joined = state.cluster.nodes.find((n) => hostOnly(n.ip) === ipHost
      && (!selectedDbPort.value || nodePort(n) === selectedDbPort.value))?.mssql ?? [];
    const done = joined.find((m) => m.ok);
    MessagePlugin.success(done
      ? `已加入集群，数据库已就绪：${done.login || 'ha_admin'}${done.version ? `（${done.version}）` : ''}`
      : '已加入集群');
  } catch (e) {
    const msg = e instanceof Error ? e.message : String(e);
    if (msg.startsWith('NEED_SA|')) {
      // agent 自动建 ha_admin 缺少 SA 凭证：展开 SA 输入，填一次即可重试
      needSa.value = true;
      MessagePlugin.warning(msg.slice('NEED_SA|'.length));
    } else {
      MessagePlugin.error(msg);
    }
  } finally { busy.value = false; }
}

async function startCluster() { busy.value=true; try { state.cluster = await api.start(); MessagePlugin.success("集群已启动"); await refresh(); } catch(e){ MessagePlugin.error(e instanceof Error?e.message:String(e)); } finally { busy.value=false; } }
async function stopCluster() { busy.value=true; try { state.cluster = await api.stop(); MessagePlugin.success("集群已停止"); await refresh(); } catch(e){ MessagePlugin.error(e instanceof Error?e.message:String(e)); } finally { busy.value=false; } }
const vipRw = ref(state.cluster?.vipRw || "192.168.1.100");
const vipRo = ref(state.cluster?.vipRo || "192.168.1.101");
const showVipDialog = ref(false);
const editVipRw = ref('');
const editVipRo = ref('');
const editMask = ref('255.255.0.0');
const editGateway = ref('');
const editClusterName = ref('');
function openVipDialog() {
  editVipRw.value = vipRw.value;
  editVipRo.value = vipRo.value;
  editMask.value = (state.cluster as any)?.vipMask || '255.255.0.0';
  editGateway.value = (state.cluster as any)?.vipGateway || '';
  editClusterName.value = (state.cluster as any)?.clusterName || title.value || '';
  showVipDialog.value = true;
}
async function saveVipDialog() {
  busy.value = true;
  const rw = editVipRw.value.trim();
  const ro = editVipRo.value.trim();
  const mask = editMask.value.trim();
  const gateway = editGateway.value.trim();
  try {
    // 先落到控制端状态，保证界面立刻生效
    vipRw.value = rw;
    vipRo.value = ro;
    if (state.cluster) {
      state.cluster = { ...state.cluster, vipRw: rw, vipRo: ro, vipMask: mask, vipGateway: gateway } as any;
    }
    // 再尽量同步给每台可达 agent（老版本 agent 没有 cluster.setVip，忽略即可）
    const targets = [...new Set((state.cluster?.nodes ?? []).map((n) => ipTarget(n.ip)))];
    const newName = editClusterName.value.trim();
    const renamed = !!newName && newName !== (state.cluster as any)?.clusterName;
    let pushed = 0;
    for (const target of targets) {
      try {
        await api.setTarget(target);
        await api.setVip(rw, ro, mask, gateway);
        pushed += 1;
      } catch { /* 该节点 agent 不支持在线修改 VIP */ }
    }
    if (selfRaw.value) { try { await api.setTarget(selfRaw.value); } catch {} }
    // 改名只在当前目标执行一次，由该节点把名称广播给其余节点（逐节点改会反复互相覆盖名称）
    let namePushed = 0;
    if (renamed) {
      try {
        await api.rename(newName);
        namePushed = 1;
      } catch { /* 老版本 agent 没有 cluster.rename */ }
    }
    if (renamed && state.cluster) {
      state.cluster = { ...state.cluster, clusterName: newName } as any;
    }
    showVipDialog.value = false;
    MessagePlugin.success(
      `${renamed ? `集群名称已改为「${newName}」` : ''}${renamed && pushed ? '；' : ''}${pushed ? `VIP 已更新（已同步 ${pushed} 个节点）` : 'VIP 已保存，节点 agent 升级后自动生效'}`
    );
    await refresh();
  } finally { busy.value = false; }
}
async function failover(id: string) {
  try { state.cluster = await api.failover(id); MessagePlugin.success('已切换主节点'); }
  catch (e) { MessagePlugin.error(e instanceof Error ? e.message : String(e)); }
}

// 初始化节点：先自动（agent 建/修 Ha 用户，密码=集群密码）；自动失败再让用户填数据库账号密码重试
const initRow = ref<HaNode | null>(null);
const initBusy = ref(false);
const initUser = ref('sa');
const initPass = ref('');
const initNote = ref('');
const showDetail = ref(false);
const showRemove = ref(false);

async function initNode(row: HaNode, cred?: { user: string; pass: string }, dbPort?: number) {
  initRow.value = row;
  initBusy.value = true;
  let result: any;
  try {
    const port = row.agentPort || detailAgentInfo.value?.port || 18630;
    const vAddr = hostOnly(row.ip) === selfHost.value ? `127.0.0.1:${port}` : `${row.ip}:${port}`;
    await api.setTarget(selfRaw.value || vAddr);
    result = await api.verifyNode(vAddr, state.clusterPass, cred?.user ?? '', cred?.pass ?? '', dbPort);
    showInit.value = false;
    initPass.value = '';
    const ver = result?.mssql?.find((m: any) => m.ok)?.version;
    MessagePlugin.success(`节点 ${row.ip} 数据库已就绪${ver ? `（${ver}）` : ''}`);
  } catch (e) {
    const msg = e instanceof Error ? e.message : String(e);
    initRow.value = row;
    initNote.value = msg.startsWith('NEED_SA|') ? msg.slice('NEED_SA|'.length) : msg;
    if (msg.includes('数据库未运行') || msg.includes('无法连接节点')) {
      // 库没起来 / agent 不在线，填账号密码也没用
      MessagePlugin.error(initNote.value);
    } else {
      initUser.value = 'sa';
      initPass.value = '';
      showInit.value = true;
    }
  } finally {
    initBusy.value = false;
    const updated = result?.node as HaNode | undefined;
    if (updated && state.cluster) {
      const upPort = nodePort(updated) || dbPort || 0;
      const idx = state.cluster.nodes.findIndex((n) => n.ip === updated.ip && nodePort(n) === upPort);
      if (idx >= 0) state.cluster.nodes[idx] = { ...state.cluster.nodes[idx], ...updated };
      else state.cluster.nodes.push(updated);
    }
  }
}

async function doInitAuto(row: HaNode) {
  if (!state.clusterPass) { MessagePlugin.warning('缺少集群密码，请重新进入集群后再初始化节点'); return; }
  await initNode(row);
}
async function doInitWithCred() {
  if (!initRow.value) return;
  await initNode(initRow.value, { user: initUser.value.trim() || 'sa', pass: initPass.value });
}

// 初始化本机库：给当前连接的 agent 本机 SQL 做自动配置（混合验证+TCP+重启+防火墙，按Ha用户设密码/建账户）
const showSetup = ref(false);
const setupPort = ref(1433);
const setupLogin = ref('ha_admin');
const setupPw = ref('');
const setupSa = ref('');
const settingUp = ref(false);
function openSetup() { setupPort.value = 1433; setupLogin.value = 'ha_admin'; setupPw.value = state.clusterPass; setupSa.value = ''; showSetup.value = true; }
async function doSetup() {
  if (!Number.isInteger(setupPort.value) || setupPort.value < 1 || setupPort.value > 65535) { MessagePlugin.warning('端口须在 1-65535 之间'); return; }
  setupLogin.value = setupLogin.value.trim() || 'ha_admin';
  if (setupPw.value.length < 8) { MessagePlugin.warning('Ha密码至少8位'); return; }
  settingUp.value = true;
  try {
    const rep = await api.setup(setupLogin.value, setupPw.value, setupPort.value, setupSa.value || undefined);
    showSetup.value = false; setupPw.value = ''; setupSa.value = '';
    if (rep.ok) {
      MessagePlugin.success(`MSSQL 配置成功，${rep.login?.login || setupLogin.value} 登录验证通过${rep.login?.version ? `（${rep.login.version}）` : ''}`);
    } else {
      const bad = rep.steps.filter((s) => !s.ok).map((s) => `${s.id}：${s.message}`).join('；');
      MessagePlugin.error(`配置未完成：${bad || '登录验证未通过'}`);
    }
    await refresh();
  } catch (e) {
    MessagePlugin.error(e instanceof Error ? e.message : String(e));
  } finally { settingUp.value = false; }
}

function instanceRole(inst: DbInstance): string {
  const n = (state.cluster?.nodes ?? []).find((x) => x.ip === inst.ip && nodePort(x) === inst.hostPort);
  return n?.role || 'secondary';
}
/** 已登记实例：即使 agent 离线/实例已不在也要显示，否则残留节点无法移除 */
function instanceKindFromKey(instanceKey: string, fallbackKind: string): string {
  const head = (instanceKey || '').split(':')[0].toLowerCase();
  if (head === 'docker' || head === 'podman' || head === 'native') return head;
  return fallbackKind;
}
function registeredInstances(node: HaNode | null): DetailInstance[] {
  if (!node) return [];
  return (state.cluster?.nodes ?? [])
    .filter((n) => n.ip === node.ip)
    .map((n) => {
      const p = nodePort(n) || 0;
      const fallbackKind = n.mssql?.some((c) => c.container === 'podman') ? 'podman' : n.mssql?.some((c) => c.container) ? 'docker' : 'native';
      return {
        id: `registered:${n.ip}:${p}`,
        ip: n.ip,
        hostPort: p,
        dbPort: p,
        kind: instanceKindFromKey(n.instanceKey || '', fallbackKind),
        // 不直接用原始 instanceKey 当显示名，统一交给 instanceDisplayName 解析成友好名称
        name: '',
        instanceKey: n.instanceKey || '',
        running: n.dbRunning !== false,
        joined: true,
        selectable: false,
      } as DetailInstance;
    })
    .filter((x) => x.hostPort > 0);
}
function instanceDisplayName(inst: DetailInstance): string {
  if (inst.missing) return '不存在';
  const name = (inst.name || '').trim();
  if (name) return name;
  const key = (inst.instanceKey || '').trim();
  if (key) {
    const parts = key.split(':');
    // docker:<容器名>:<端口> / podman:<容器名>:<端口> / native:default:<端口>
    if (parts.length >= 3) {
      const kind = parts[0].toLowerCase();
      const inner = parts.slice(1, -1).join(':').trim();
      if (inner && inner.toLowerCase() !== 'default') return inner;
      if (kind === 'native') return '默认实例';
    }
    if (parts[0] === 'native' && parts[1] && parts[1] !== 'default') return parts[1];
  }
  return '已登记实例';
}
function mergeDetailInstances(discovered: DbInstance[], checked = false): DetailInstance[] {
  const node = selectedNode.value;
  const merged: DetailInstance[] = discovered.map((x) => ({ ...x }));
  const seen = new Set(discovered.map((x) => `${x.ip}:${x.hostPort}`));
  for (const reg of registeredInstances(node)) {
    const key = `${reg.ip}:${reg.hostPort}`;
    if (seen.has(key)) continue;
    seen.add(key);
    merged.push(checked ? { ...reg, name: '不存在', missing: true } : reg);
  }
  return merged.sort((a, b) => a.hostPort - b.hostPort);
}
async function loadDetailInstances() {
  const node = selectedNode.value;
  if (!node) { detailInstances.value = []; detailLoading.value = false; return; }
  detailLoading.value = true;
  if (node.online === false) {
    // 离线节点无法自动发现，只能显示已登记实例（用于移除残留节点）
    detailInstances.value = mergeDetailInstances([], false);
    detailLoading.value = false;
    return;
  }
  // 在线节点先不渲染占位行，避免先闪出 instanceKey 原始值/错误的系统类型；
  // 等 dbInstances 返回后一次性显示正确的实例名称与系统类型。
  detailInstances.value = [];
  try {
    await api.setTarget(nodeTarget(node));
    const info = await api.info().catch(() => null);
    detailAgentInfo.value = info;
    const r = await api.dbInstances();
    detailInstances.value = mergeDetailInstances(r.instances ?? [], true);
  } catch (e) {
    detailInstances.value = mergeDetailInstances([], false);
    const msg = e instanceof Error ? e.message : String(e);
    if (msg.includes('未知方法') || msg.toLowerCase().includes('unknown method')) {
      MessagePlugin.info('该节点 agent 版本过旧，无法列出新增实例；已登记实例仍可移除');
    } else {
      MessagePlugin.error(msg);
    }
  } finally {
    detailLoading.value = false;
  }
}
function openNodeDetail() {
  detailInstances.value = [];
  detailAgentInfo.value = null;
  detailLoading.value = true;
  showDetail.value = true;
  void loadDetailInstances();
}
const removeTarget = ref<{ ip: string; port?: number } | null>(null);
const removingInstanceKey = ref('');
function instanceRowKey(row: { ip: string; hostPort?: number }) {
  return `${row.ip}:${Number(row.hostPort) || 0}`;
}
function isRemovingInstance(row: { ip: string; hostPort?: number }) {
  return !!removingInstanceKey.value && removingInstanceKey.value === instanceRowKey(row);
}
function askRemoveInstance(row: DbInstance) {
  if (busy.value || removingInstanceKey.value) return;
  selectedKeys.value = [`${row.ip}:${row.hostPort}`];
  removeTarget.value = { ip: row.ip, port: row.hostPort || undefined };
  showRemove.value = true;
}

async function removeNode() {
  const node = removeTarget.value
    ? { ip: removeTarget.value.ip, port: removeTarget.value.port || 0 }
    : selectedNode.value
      ? { ip: selectedNode.value.ip, port: nodePort(selectedNode.value) }
      : null;
  if (!node || busy.value) return;
  // 需要通知集群内所有节点各自的 agent 删除该实例，而不是只发给被移除实例所在的 agent
  // 只发给真实节点 agent，不能把控制台当前选中的 VIP/别名再追加进来：
  // VIP 会转发到某个已通知过的节点，重复并行调用会得到“节点不存在”。
  const targets = [...new Set(
    (state.cluster?.nodes ?? [])
      .filter((n) => n?.ip && n.online !== false)
      .map((n) => nodeTarget(n)),
  )];
  if (!targets.length) {
    MessagePlugin.warning('当前没有可连接的节点 agent，无法移除实例');
    return;
  }
  const key = `${node.ip}:${node.port || 0}`;
  busy.value = true;
  removingInstanceKey.value = key;
  suppressPollRefresh = true;
  refreshEpoch += 1; // 使删除开始前已在途的刷新失效，避免它把旧节点表写回/同步给各 agent
  try {
    // 并行通知所有节点；每个请求显式指定 target，全部结束后才结束 loading
    const results = await Promise.all(targets.map(async (target) => {
      try {
        await api.removeNodeAt(target, node.ip, node.port || undefined);
        return { target, ok: true as const };
      } catch (e) {
        const msg = e instanceof Error ? e.message : String(e);
        // 节点已被该 agent 删除（例如上次跨节点移除部分成功后重试）属于幂等成功
        if (msg.includes('不存在')) return { target, ok: true as const, already: true };
        return { target, ok: false as const, error: msg };
      }
    }));
    const failed = results.filter((r) => !r.ok);
    const removedIp = node.ip;
    const removedPort = node.port || 0;
    if (!failed.length) {
      // 本地先按目标实例剔除，随后 refresh 会从各节点重新汇总真正的集群节点表
      if (state.cluster?.nodes) {
        state.cluster.nodes = state.cluster.nodes.filter((n) => !(n.ip === removedIp && (removedPort === 0 || nodePort(n) === removedPort)));
      }
      removeTarget.value = null;
    }
    // 允许 refresh 执行，并保持 loading 直到实例列表和集群节点都刷新完成
    suppressPollRefresh = false;
    // 等可能仍在途的旧刷新退出（它已被 epoch 判定为过期，不会再写状态或 syncNodes）
    for (let i = 0; i < 60 && refreshInFlight; i++) {
      await new Promise((resolve) => setTimeout(resolve, 50));
    }
    await refresh(false);
    if (showDetail.value) {
      const sameIp = (state.cluster?.nodes ?? []).find((n) => n.ip === removedIp);
      if (sameIp) {
        selectedKeys.value = [`${sameIp.ip}:${nodePort(sameIp)}`];
        await loadDetailInstances();
      } else {
        showDetail.value = false;
      }
    }
    if (failed.length) {
      const detail = failed.map((f) => `${f.target}：${f.error}`).join('；');
      MessagePlugin.error(`移除未在所有节点完成，${failed.length}/${targets.length} 个节点失败：${detail}`);
    } else {
      selectedKeys.value = [];
      removeTarget.value = null;
      MessagePlugin.success(`已从全部 ${targets.length} 个节点移除实例 ${node.ip}${node.port ? `:${node.port}` : ''}`);
    }
  } catch (e) {
    MessagePlugin.error(e instanceof Error ? e.message : String(e));
  } finally {
    suppressPollRefresh = false;
    busy.value = false;
    removingInstanceKey.value = '';
    showRemove.value = false;
  }
}

let pollTimer: any = null;
onMounted(() => {
  // 草稿集群：还没绑定节点，不需要连 agent
  if (isDraft.value) return;
  // 未经入口选集群直接进本页时打回 gate
  if (!state.selectedIp || sessionStorage.getItem(`mssqlha-authed-${state.selectedIp}`) !== '1') {
    navigate('select');
    return;
  }
  void refresh();
  pollTimer = setInterval(() => { void refresh(false); }, 2000);
});

onUnmounted(() => { if (pollTimer) clearInterval(pollTimer); });
</script>

<template>
  <section style="display:flex;flex-direction:column;gap:14px;position:relative">
  <div v-if="loading" class="content-loading"><t-loading :loading="true" size="small" /></div>
    <div class="card">
        <div style="display:flex;align-items:center;justify-content:space-between">
          <div style="display:flex;align-items:center;gap:10px">
            <span class="card-title">{{ title }}</span>
            <span v-if="!isDraft" :style="{ fontSize: '12.5px', fontWeight: 500, color: state.cluster?.phase === 'operational' ? '#00a870' : '#e8a13c', margin: '0 20px' }">{{ phaseText }}</span>
            <span v-if="isDraft" style="font-size:12.5px;color:#e8a13c">尚未绑定节点 · 集群信息暂存于控制端</span>
            <span v-else style="font-size:12px;color:#888;display:inline-flex;align-items:center;flex-wrap:wrap">
               <span style="display:inline-flex;align-items:center;gap:6px">
                 <span style="display:inline-flex;flex-direction:column;gap:2px;line-height:1.25">
                   <span style="display:inline-flex;align-items:center;gap:4px;font-size:12px">读写VIP {{ vipRw }}</span>
                   <span style="display:inline-flex;align-items:center;gap:4px;font-size:12px">只读VIP {{ vipRo }}</span>
                 </span>
                 <t-button variant="text" size="small" style="padding:5px;min-width:0;height:auto;line-height:1" @click="openVipDialog" title="修改VIP"><template #icon><EditIcon /></template></t-button>
               </span>
             </span>
           </div>
          <div style="display:flex;gap:8px">
            <t-button theme="primary" @click="openJoin">加入节点</t-button>
            <t-button v-if="!isDraft && state.cluster?.phase !== 'operational' && (state.cluster?.nodes ?? []).every(n => nodeDeployed(n) && n.dbRunning !== false)" theme="success" :loading="busy" @click="startCluster">启动集群</t-button>
            <t-button v-if="!isDraft && state.cluster?.phase === 'operational'" variant="outline" theme="danger" :loading="busy" @click="stopCluster">停止集群</t-button>
            <t-button variant="outline" @click="navigate('select')">切换集群</t-button>
          </div>
        </div>
      </div>

      <div class="card" v-if="!isDraft">
        <div class="card-title" style="display:flex;align-items:center;gap:8px;flex-wrap:wrap;font-size:15px">数据库复制 / 日志传送
          <t-tag size="small" variant="outline" :theme="state.cluster?.sync?.running ? 'success' : 'default'">{{ syncChannelLabel(state.cluster?.sync?.channel) }}</t-tag>
          <t-tag v-if="state.cluster?.sync?.running" size="small" variant="outline" :theme="state.cluster?.sync?.isPrimary ? 'primary' : 'success'">{{ state.cluster?.sync?.isPrimary ? '主库源' : '从库同步' }}</t-tag>
          <t-button size="small" variant="outline" theme="primary" :loading="syncBusy" @click="openSyncDialog">配置同步</t-button>
          <t-button size="small" variant="outline" theme="primary" :loading="syncBusy" @click="reseedAll">重新全量</t-button>
          <t-button v-if="state.cluster?.sync?.running" size="small" variant="outline" theme="danger" :loading="syncBusy" @click="stopSyncAll">暂停同步</t-button>
        </div>
        <div style="font-size:12.5px;color:#666;margin-top:8px;display:flex;gap:18px;flex-wrap:wrap;align-items:center">
          <span>同步库：{{ (state.cluster?.sync?.databases ?? []).join('、') || state.cluster?.sync?.db || '未设置' }}</span>
          <span v-if="!state.cluster?.sync?.isPrimary">延迟：{{ state.cluster?.sync?.running ? `${state.cluster?.sync?.lagSec ?? 0} s` : '-' }}</span>
          <span v-if="state.cluster?.sync?.lastFile">最近文件：{{ state.cluster?.sync?.lastFile }}</span>
          <span v-if="state.cluster?.sync?.lastError" style="color:#e34d59">错误：{{ state.cluster?.sync?.lastError }}</span>
          <span v-if="!state.cluster?.sync?.db" style="color:#8a94a6">点「配置同步」选库并启动，从节点自动拉取日志并按序恢复（只读可查）。</span>
        </div>
      </div>

      <div class="card">
        <div class="card-title" style="display:flex;align-items:center;gap:8px;flex-wrap:wrap;font-size:15px">集群节点（{{ nodeCount }} 台）
          <t-button size="small" variant="outline" theme="primary" :disabled="isDraft" @click="openAccounts">账号管理</t-button>
          <template v-if="!isDraft">
            <t-button shape="circle" variant="text" theme="primary" size="small" :loading="refreshing" @click="doRefresh" title="刷新节点状态"><template #icon><RefreshIcon /></template></t-button>
            <t-button size="small" variant="outline" :disabled="!selectedNode || selectedNode?.role==='primary' || !nodeDeployed(selectedNode) || state.cluster?.phase!=='operational'" @click="selectedNode && failover(selectedNode.id)">切换为主</t-button>
            <t-button size="small" variant="outline" :disabled="!selectedNode" @click="openNodeDetail">节点详情</t-button>
          </template>
        </div>
        <div v-if="isDraft && !nodeCount" class="draft-hint">
          集群还没有节点。点右上「加入节点」，把集群名称和密码同步到第一台节点即可开始使用，后续节点用同样方式扩容。
        </div>
        <t-table :data="tableNodes" :columns="nodeCols" row-key="_key" size="small" class="node-table" style="margin-top:10px" :selected-row-keys="selectedKeys" @select-change="onSelectChange" row-selection-allow-uncheck select-on-row-click>
          <template #ip="{ row }"><span style="font-size:12px">{{ row.ip }}</span></template>
          <template #port="{ row }"><span style="font-size:12px">{{ nodePort(row) || '-' }}</span></template>
          <template #os="{ row }"><span style="font-size:11px">{{ osDisplay(row.os, row) }}</span></template>
          <template #role="{ row }"><t-tag size="small" variant="outline" :theme="row.role==='primary'?'primary':'default'">{{ roleLabel(row.role) }}</t-tag></template>
          <template #health="{ row }">
            <t-tag size="small" variant="outline" :theme="healthTheme[health(row)]" :title="row.mssqlCheckedAt ? `最近验证：${row.mssqlCheckedAt}` : ''">{{ healthText[health(row)] }}</t-tag>
          </template>
          <template #lagMs="{ row }"><span :style="{ fontSize: '11px', color: syncLagColor(row) }" :title="`${syncChannelLabel(row.syncChannel)} · ${syncStateLabel(row)}${row.syncDb ? ' · ' + row.syncDb : ''}`">{{ syncLagText(row) }}</span></template>

        </t-table>
      </div>
    <t-dialog placement="center" v-model:visible="showJoin" header="加入节点" width="580px" :footer="false">
      <div class="join-sec">
        <div class="join-sec-title"><span class="join-step">1</span>选择节点</div>
        <div style="display:flex;gap:8px;align-items:center;margin-bottom:10px">
          <t-button theme="primary" variant="outline" :loading="discovering" @click="discover">发现节点</t-button>
          <t-input-adornment style="flex:1">
            <t-input v-model="joinTarget" placeholder="或手动输入节点IP / host[:port]" @enter="confirmManual" />
          </t-input-adornment>
        </div>
        <div v-for="it in joinableItems" :key="`${it.dev.ip}:${it.inst.dbPort}`" class="join-node-row">
          <b>{{ it.dev.ip }}:{{ it.dev.agentPort || 18630 }}</b>
          <span class="join-node-ip" style="color:#000;font-size:14px">{{ it.inst.name || it.inst.instanceKey }} · {{ it.inst.dbPort }}</span>
          <t-tag size="small" variant="outline" theme="primary">当前集群设备</t-tag>
          <t-tag size="small" variant="outline" theme="warning">未加入实例</t-tag>
          <t-button variant="outline" theme="primary" :disabled="busy" @click="pickDeviceInstance(it.dev, it.inst)">加入</t-button>
        </div>
        <div v-for="b in online" :key="b.ip" class="join-node-row">
          <b>{{ b.clusterName || '新节点' }}</b><span class="join-node-ip" style="color:#000;font-size:16px">{{ b.ip }}:{{ b.agentPort || 18630 }}</span>
          <t-tag size="large" variant="outline" theme="warning">未入集群</t-tag>
          <t-button variant="outline" theme="primary" @click="pickTarget(b.ip, b.agentPort, b.isSelf)">加入</t-button>
        </div>
        <div class="join-hint" style="margin-top:8px">可发现当前集群已加入设备上的未加入实例；其他集群设备不会显示。未入集群的新设备仍可被发现在上方。</div>
      </div>
      <div v-if="joinTarget" class="join-sec">
        <div class="join-sec-title"><span class="join-step">2</span>{{ isDraft ? '同步集群并初始化数据库' : '数据库初始化' }}
          <t-tag size="small" theme="primary">目标 {{ joinTarget }}</t-tag>
          <t-button variant="text" size="small" @click="joinTarget = ''">重选</t-button>
        </div>
        <div class="join-hint">
          <template v-if="isDraft">集群名称与密码会写入该节点，agent 同时在本机 SQL 建 ha_admin（密码=集群密码）。</template>
          <template v-else>加入后 agent 自动在本机 SQL 建 ha_admin（密码=集群密码），无需填 Ha 凭证；容器版取不到 SA 时在下面补一次即可。</template>
        </div>
        <div style="margin-top:8px">
          <div style="display:flex;align-items:center;gap:8px;margin-bottom:6px">
            <b style="font-size:13px">数据库实例</b>
            <t-button variant="text" size="small" :loading="dbLoading" @click="loadDbInstances">刷新</t-button>
          </div>
          <t-table v-if="dbInstances.length" :data="dbInstances" class="inst-table" row-key="id" size="small" :columns="[
            { colKey: 'ip', title: 'IP', width: 130 },
            { colKey: 'hostPort', title: '端口' },
            { colKey: 'system', title: '系统' },
            { colKey: 'name', title: '实例' },
            { colKey: 'op', title: '操作', width: 90 },
          ]" style="margin-bottom:8px">
            <template #ip="{ row }">{{ row.ip }}</template>
            <template #role="{ row }">{{ roleLabel(instanceRole(row)) }}</template>
            <template #system="{ row }">{{ osLabel(row.kind, targetOs) }}</template>
            <template #name="{ row }">{{ row.name }}</template>
            <template #op="{ row }">
              <t-tag v-if="isOtherCluster(row)" size="small" theme="warning" variant="outline" :title="row.ownerClusterName || row.ownerClusterId">{{ row.ownerClusterName ? `${row.ownerClusterName}` : '其他集群' }}</t-tag>
              <t-tag v-else-if="isJoinedInstance(row)" size="small" theme="success" variant="outline">已加入</t-tag>
              <t-button v-else size="small" variant="outline" theme="primary" :loading="busy && selectedDbPort === row.hostPort" :disabled="!row.selectable || busy" @click="selectedDbPort = row.hostPort; doJoin()">加入</t-button>
            </template>
          </t-table>
          <div v-else style="font-size:12.5px;color:#8a94a6;padding:6px 0">
            {{ dbLoading ? '正在发现运行中的数据库实例…' : '未发现运行中的数据库实例' }}
          </div>
        </div>
        <div v-if="needSa" style="display:flex;gap:8px;margin-top:8px;align-items:center">
          <t-input v-model="saUser" placeholder="数据库账号（默认 sa）" style="width:170px;flex:none" />
          <t-input v-model="saPass" type="password" placeholder="数据库密码" style="flex:1" />
        </div>
        <div v-if="needSa" class="join-hint" style="margin-top:6px">填写 SA 凭据后，点击上方对应数据库实例的「加入」重新验证并加入。</div>
      </div>
    </t-dialog>

    <!-- 账号管理 -->
    <t-dialog placement="center" v-model:visible="showAccounts" header="账号管理" width="640px" :footer="false">
      <div style="display:flex;align-items:center;justify-content:space-between;margin-bottom:10px">
        <span style="font-size:12.5px;color:#888">账号创建/重置会同步到所有节点；ha_sys 为集群通信账号，ha_admin 为管理账户。</span>
        <t-button theme="primary" size="small" @click="openAccountAdd">新增账号</t-button>
      </div>
      <t-table :data="accounts" :loading="accountsLoading" row-key="account" size="small" :columns="[
        { colKey: 'account', title: '账户' },
        { colKey: 'databases', title: '数据库' },
        { colKey: 'permission', title: '权限', width: 80 },
        { colKey: 'enabled', title: '状态', width: 80 },
        { colKey: 'op', title: '操作', width: 110 },
      ]">
        <template #account="{ row }"><span>{{ row.account }}<t-tag v-if="row.builtIn==='ha_sys'" size="small" variant="outline" style="margin-left:6px">集群通信</t-tag><t-tag v-else-if="row.builtIn==='ha_admin'" size="small" theme="primary" variant="outline" style="margin-left:6px">管理账户</t-tag></span></template>
        <template #databases="{ row }">{{ accountDbLabel(row) }}</template>
        <template #permission="{ row }">{{ row.builtIn ? '读写' : permLabel(row.permission) }}</template>
        <template #enabled="{ row }"><t-tag size="small" variant="outline" :theme="(row.builtIn || row.enabled !== false) ? 'success' : 'danger'">{{ (row.builtIn || row.enabled !== false) ? '启用' : '禁用' }}</t-tag></template>
        <template #op="{ row }">
          <t-button size="small" variant="outline" theme="primary" @click="row.builtIn ? openAccountReset(row) : openAccountEdit(row)">{{ row.builtIn ? '重置密码' : '修改账户' }}</t-button>
        </template>
      </t-table>
    </t-dialog>

    <!-- 新增账号 -->
    <t-dialog placement="center" v-model:visible="showAccountAdd" header="新增账号" width="460px" :footer="false">
      <div style="display:flex;flex-direction:column;gap:12px;padding:6px 0">
        <div>账户<t-input v-model="addForm.account" placeholder="SQL 登录名，如 app_user" style="margin-top:4px" /></div>
        <div>数据库（可多选）<t-select v-model="addForm.databases" multiple :options="accountDbOptions.map((d) => ({ label: d, value: d }))" placeholder="选择数据库" style="margin-top:4px" /></div>
        <div>权限
          <t-radio-group v-model="addForm.permission" style="margin-top:4px;display:flex;gap:16px">
            <t-radio value="ro">只读</t-radio>
            <t-radio value="rw">读写</t-radio>
          </t-radio-group>
        </div>
        <div>密码
          <t-input-adornment style="margin-top:4px">
            <t-input v-model="addForm.password" type="password" placeholder="账号密码" />
            <template #append><t-button variant="outline" @click="addForm.password = genPassword()">随机生成</t-button></template>
          </t-input-adornment>
        </div>
        <div style="display:flex;justify-content:flex-end;gap:8px">
          <t-button variant="outline" :disabled="accountBusy" @click="showAccountAdd = false">取消</t-button>
          <t-button theme="primary" :loading="accountBusy" @click="submitAccountAdd">提交</t-button>
        </div>
      </div>
    </t-dialog>

    <!-- 修改账户 -->
    <t-dialog placement="center" v-model:visible="showAccountEdit" header="修改账户" width="460px" :footer="false">
      <div style="display:flex;flex-direction:column;gap:12px;padding:6px 0">
        <div>账户：<b>{{ editForm.account }}</b></div>
        <div>数据库（可多选）<t-select v-model="editForm.databases" multiple :options="accountDbOptions.map((d) => ({ label: d, value: d }))" placeholder="选择数据库" style="margin-top:4px" /></div>
        <div>权限
          <t-radio-group v-model="editForm.permission" style="margin-top:4px;display:flex;gap:16px">
            <t-radio value="ro">只读</t-radio>
            <t-radio value="rw">读写</t-radio>
          </t-radio-group>
        </div>
        <div>状态
          <t-radio-group v-model="editForm.enabled" style="margin-top:4px;display:flex;gap:16px">
            <t-radio :value="true">启用</t-radio>
            <t-radio :value="false">禁用</t-radio>
          </t-radio-group>
        </div>
        <div>新密码（留空则不修改）
          <t-input-adornment style="margin-top:4px">
            <t-input v-model="editForm.password" type="password" placeholder="留空则不修改" />
            <template #append><t-button variant="outline" @click="editForm.password = genPassword()">随机生成</t-button></template>
          </t-input-adornment>
        </div>
        <div style="display:flex;align-items:center;gap:8px">
          <t-popconfirm
            content="确定删除该账户？删除后该账号将从所有节点移除。"
            theme="danger"
            confirm-btn="删除"
            cancel-btn="取消"
            @confirm="deleteAccount"
          >
            <t-button theme="danger" variant="outline" :disabled="accountBusy">删除</t-button>
          </t-popconfirm>
          <span style="flex:1"></span>
          <t-button variant="outline" :disabled="accountBusy" @click="showAccountEdit = false">取消</t-button>
          <t-button theme="primary" :loading="accountBusy" @click="submitAccountEdit">提交</t-button>
        </div>
      </div>
    </t-dialog>

    <!-- 重置密码 -->
    <t-dialog placement="center" v-model:visible="showAccountReset" header="重置密码" width="460px" :footer="false">
      <div style="display:flex;flex-direction:column;gap:12px;padding:6px 0">
        <div>账户：<b>{{ resetForm.account }}</b></div>
        <template v-if="resetForm.kind === 'ha_sys'">
          <div style="font-size:12.5px;color:#888">ha_sys 为集群通信内置账号，提交后由系统自动随机生成新密码并同步到所有节点，密码不会在任何界面显示。</div>
        </template>
        <template v-else-if="resetForm.kind === 'ha_admin'">
          <div>当前密码：
            <span style="font-family:monospace;margin-left:4px">{{ showAdminPw ? (adminCurrentPw || '-') : '••••••••••••' }}</span>
            <t-button v-if="showAdminPw" variant="text" size="small" style="margin-left:6px" @click="copyAdminPw">复制</t-button>
            <t-button variant="text" size="small" :style="showAdminPw ? '' : 'margin-left:6px'" @click="showAdminPw = !showAdminPw">{{ showAdminPw ? '隐藏' : '查看密码' }}</t-button>
          </div>
          <div>新密码
            <t-input-adornment style="margin-top:4px">
              <t-input v-model="resetForm.password" type="password" placeholder="新密码" />
              <template #append><t-button variant="outline" @click="resetForm.password = genPassword()">随机生成</t-button></template>
            </t-input-adornment>
          </div>
          <div style="font-size:12.5px;color:#888">ha_admin 为管理账户，提交后新密码同步到所有节点。</div>
        </template>
        <template v-else>
          <div>数据库（可多选）<t-select v-model="resetForm.databases" multiple :options="accountDbOptions.map((d) => ({ label: d, value: d }))" placeholder="选择数据库" style="margin-top:4px" /></div>
          <div>权限
            <t-radio-group v-model="resetForm.permission" style="margin-top:4px;display:flex;gap:16px">
              <t-radio value="ro">只读</t-radio>
              <t-radio value="rw">读写</t-radio>
            </t-radio-group>
          </div>
          <div>密码
            <t-input-adornment style="margin-top:4px">
              <t-input v-model="resetForm.password" type="password" placeholder="新密码" />
              <template #append><t-button variant="outline" @click="resetForm.password = genPassword()">随机生成</t-button></template>
            </t-input-adornment>
          </div>
        </template>
        <div style="display:flex;justify-content:flex-end;gap:8px">
          <t-button variant="outline" :disabled="accountBusy" @click="showAccountReset = false">取消</t-button>
          <t-button theme="primary" :loading="accountBusy" @click="submitAccountReset">提交</t-button>
        </div>
      </div>
    </t-dialog>
    <!-- 节点详情：MSSQL版本与验证结果移到这里显示 -->
    <t-dialog placement="center" v-model:visible="showDetail" :header="`节点详情 ${selectedNode?.ip ?? ''}`" width="570px" :footer="false">
      <div v-if="selectedNode" style="display:grid;grid-template-columns:1fr 1fr;gap:8px 16px;padding:6px 0;font-size:13px">
        <div><b>IP：</b>{{ selectedNode.ip }}</div>
        <div><b>Agent端口：</b>{{ selectedNode.agentPort || detailAgentInfo?.port || 18630 }}</div>
        <div v-if="selectedNode.deviceId"><b>设备ID：</b>{{ selectedNode.deviceId }}</div>
        <div v-if="selectedNode.instanceKey"><b>实例Key：</b>{{ selectedNode.instanceKey }}</div>
        <div><b>Agent版本：</b>{{ detailAgentInfo?.version || selectedNode.agentVersion || '-' }}</div>
        <div><b>系统：</b>{{ selectedNode.os || '-' }}</div>
        <div><b>状态：</b>{{ healthText[health(selectedNode)] }}</div>
        <div><b>数据库运行：</b>{{ selectedNode.dbRunning === false ? '否' : '是' }}</div>
        <div><b>Ha用户已验证：</b>{{ nodeDeployed(selectedNode) ? '是' : '否' }}</div>
        <div v-if="selectedNode.mssqlCheckedAt"><b>最近验证：</b>{{ selectedNode.mssqlCheckedAt }}</div>
        <div><b>MSSQL验证：</b>
          <span v-if="!nodeDeployed(selectedNode)" style="color:#bbb">{{ selectedNode.mssql?.length ? '待复验' : '未验证' }}</span>
          <span v-for="c in nodeDeployed(selectedNode) ? (selectedNode.mssql ?? []) : []" :key="c.port" :title="c.ok ? (`${c.login || 'sa'} ` + (c.container || '') + ' ' + (c.version || '')) : c.message" :style="{ color: c.ok ? '#00a870' : '#e34d59', marginRight: '8px' }">{{ c.port }}{{ c.ok ? '✓' : '✗' }}</span>
        </div>
        <div><b>延迟：</b>{{ syncLagText(selectedNode) }}</div>
        <div><b>同步通道：</b>{{ syncChannelLabel(selectedNode.syncChannel) }}</div>
        <div><b>同步库：</b>{{ selectedNode.syncDb || '-' }}</div>
        <div><b>同步状态：</b>{{ syncStateLabel(selectedNode) }}</div>
        <div style="grid-column:1/-1"><b>MSSQL版本：</b>{{ selectedNode.mssqlVersion || '-' }}</div>
        <div style="margin-top:8px;grid-column:1/-1;border-top:1px solid #eef0f4;padding-top:8px">
          <div style="display:flex;align-items:center;gap:8px;margin-bottom:6px">
            <b>数据库实例</b>
            <t-button variant="text" size="small" :loading="detailLoading" @click="loadDetailInstances">刷新</t-button>
          </div>
          <t-table v-if="detailInstances.length" :data="detailInstances" class="inst-table" row-key="id" size="small" :columns="[
            { colKey: 'ip', title: 'IP', width: 110 },
            { colKey: 'hostPort', title: '端口', width: 60 },
            { colKey: 'role', title: '角色', width: 70 },
            { colKey: 'system', title: '系统', width: 70 },
            { colKey: 'name', title: '实例', width: 90 },
            { colKey: 'op', title: '操作', width: 80 },
          ]">
            <template #ip="{ row }">{{ row.ip }}</template>
            <template #role="{ row }">{{ roleLabel(instanceRole(row)) }}</template>
            <template #system="{ row }">{{ osLabel(row.kind, selectedNode?.os) }}</template>
            <template #name="{ row }">{{ instanceDisplayName(row) }}</template>
            <template #op="{ row }">
              <t-tag v-if="isOtherCluster(row)" size="small" theme="warning" variant="outline" :title="row.ownerClusterName || row.ownerClusterId">{{ row.ownerClusterName ? `${row.ownerClusterName}` : '其他集群' }}</t-tag>
              <t-button v-else-if="isJoinedInstance(row)" size="small" variant="outline" theme="danger" :loading="isRemovingInstance(row)" :disabled="busy || !!removingInstanceKey" @click="askRemoveInstance(row)">移除</t-button>
              <t-button v-else size="small" variant="outline" theme="primary" :disabled="!row.selectable || busy" @click="initNode(selectedNode!, undefined, row.hostPort)">
                加入
              </t-button>
            </template>
          </t-table>
          <div v-else style="font-size:12.5px;color:#8a94a6;padding:6px 0">
            {{ detailLoading ? '正在发现节点上的数据库实例' : '未发现节点上的数据库实例' }}
          </div>
        </div>
      </div>
    </t-dialog>
    <!-- 同步配置弹窗：数据库复制 / 日志传送 -->
    <t-dialog placement="center" v-model:visible="showSyncDialog" header="配置数据同步" width="440px" :footer="false">
      <div style="display:flex;flex-direction:column;gap:12px;padding:6px 0">
        <div>同步数据库（可多选）<t-select v-model="syncDbs" multiple :options="syncDbOptions.map((d) => ({ label: d, value: d }))" placeholder="选择要同步的数据库" style="margin-top:4px" /></div>
        <div v-if="syncDbs.length" style="border:1px solid #e8ecf3;border-radius:6px;overflow:hidden">
          <div style="display:flex;padding:6px 10px;background:#f7f9fc;font-size:12px;color:#7a8190">
            <span style="flex:1;font-size:14px">数据库</span><span style="width:150px">日志备份间隔（秒）</span>
          </div>
          <div v-for="db in syncDbs" :key="db" style="display:flex;align-items:center;padding:6px 10px;border-top:1px solid #eef0f4;gap:8px">
            <span style="flex:1;font-size:14px;font-weight:600">{{ db }}</span>
            <t-input-number v-model="syncDbSecs[db]" :min="1" :max="300" style="width:150px" />
          </div>
        </div>
        <div style="font-size:12.5px;color:#888">主节点定期备份日志，从节点自动拉取并按顺序 RESTORE WITH STANDBY。保存后会先做一次全量。</div>
        <div style="display:flex;justify-content:flex-end;gap:8px">
          <t-button variant="outline" :disabled="syncBusy" @click="showSyncDialog = false">取消</t-button>
          <t-button theme="primary" :loading="syncBusy" @click="startSyncAll">保存</t-button>
        </div>
      </div>
    </t-dialog>
    <!-- 集群信息修改弹窗 -->
    <t-dialog placement="center" v-model:visible="showVipDialog" header="修改集群" width="420px" :on-confirm="saveVipDialog" confirm-btn="保存" :confirm-loading="busy" :cancel-btn="{ content: '取消', disabled: busy }">
      <div style="display:flex;flex-direction:column;gap:12px;padding:6px 0">
        <div>集群名称<t-input v-model="editClusterName" placeholder="如 prod-mssql" style="margin-top:4px" /></div>
        <div>读写VIP IP<t-input v-model="editVipRw" placeholder="如 192.168.1.100" style="margin-top:4px" /></div>
        <div>只读VIP IP<t-input v-model="editVipRo" placeholder="如 192.168.1.101" style="margin-top:4px" /></div>
        <div>掩码<t-input v-model="editMask" placeholder="如 255.255.0.0" style="margin-top:4px" /></div>
        <div>网关<t-input v-model="editGateway" placeholder="如 192.168.1.1" style="margin-top:4px" /></div>
      </div>
    </t-dialog>
    <!-- 移除节点确认 -->
    <t-dialog v-model:visible="showRemove" header="移除节点" width="420px" placement="center" :on-confirm="removeNode" confirm-btn="移除" :confirm-loading="busy" :cancel-btn="{ content: '取消', disabled: busy }" :close-btn="!busy" :close-on-overlay-click="!busy" :close-on-esc-keydown="!busy">
      <div style="padding:6px 0">确认移除节点 {{ removeTarget?.ip ?? selectedNode?.ip }}:{{ removeTarget?.port || (selectedNode ? nodePort(selectedNode) : '') }}？</div>
      <div v-if="busy" style="font-size:12.5px;color:#8a94a6">正在通知所有节点删除该实例并刷新集群状态，请稍候…</div>
    </t-dialog>
  </section>
</template>
<style scoped>.card-title{font-size:19px;font-weight:600}
/* 操作列收窄：单元格左右内边距压到 4px，按钮本身已是 small */
:deep(.op-cell){padding-left:4px !important;padding-right:4px !important}
/* 加入节点弹窗 */
.join-sec{padding:10px 0 14px;border-bottom:1px dashed #eef0f4}
.join-sec:last-child{border-bottom:none;padding-bottom:0}
.join-foot{display:flex;justify-content:flex-end;padding-top:12px}
.join-sec-title{font-size:13.5px;font-weight:600;display:flex;align-items:center;gap:8px;margin-bottom:10px}
.join-step{width:18px;height:18px;border-radius:50%;background:#2f54eb;color:#fff;font-size:12px;display:inline-flex;align-items:center;justify-content:center;flex:none}
.join-node-row{display:flex;align-items:center;gap:10px;padding:8px 0;border-bottom:1px dashed #eef0f4;font-size:15px}
.join-node-ip{color:#000}
.join-hint{font-size:12.5px;color:#888;margin-bottom:8px}
.init-note{font-size:12.5px;color:#e34d59;background:#fff1f0;border:1px solid #ffccc7;border-radius:6px;padding:8px 10px;line-height:1.6}
.draft-hint{font-size:12.5px;color:#8a94a6;background:#f7f9fc;border:1px dashed #dfe5ef;border-radius:8px;padding:10px 12px;margin-top:10px;line-height:1.7}
.node-table :deep(.t-table__header){background:#f3f4f6}
.inst-table{width:100%}
.inst-table :deep(.t-table__body){font-size:12px}
.page-loading{position:fixed;inset:0;background:rgba(255,255,255,.6);display:flex;align-items:center;justify-content:center;font-size:14px;color:#666;z-index:9999}
.content-loading{position:fixed;left:170px;right:0;top:50px;bottom:0;background:rgba(255,255,255,.5);display:flex;align-items:center;justify-content:center;z-index:10}
.spinner{width:24px;height:24px;border:3px solid #dcdcdc;border-top-color:#165dff;border-radius:50%;animation:spin 0.8s linear infinite}
@keyframes spin{to{transform:rotate(360deg)}}
</style>
