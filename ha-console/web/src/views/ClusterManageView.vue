<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref, watch } from 'vue';
import { MessagePlugin } from 'tdesign-vue-next';
import { api } from '@/api/bridge';
import { enterCluster, navigate, removeDraft, saveKnown, state } from '@/stores/app';
import { RefreshIcon } from 'tdesign-icons-vue-next';
import type { ClusterBrief, DbInstance, HaNode } from '@/types';

/** 草稿集群：只有控制端本地信息，还没有任何节点承载 */
const isDraft = computed(() => !!state.draft && !state.selectedIp);

const busy = ref(false);
const loading = ref(false);
const refreshing = ref(false);
// 加入节点（发现只返回未入集群的节点，已入集群的不再对外发布）
const showJoin = ref(false);
const showInit = ref(false);
const joinTarget = ref('');
// 加入时数据库由 agent 自动初始化（建 ha_admin，密码=集群密码）；容器版没 SA 凭证时这里补填一次
const needSa = ref(false);
const saUser = ref('sa');
const saPass = ref('');
const discovering = ref(false);
const online = ref<ClusterBrief[]>([]);
const dbInstances = ref<DbInstance[]>([]);
const dbLoading = ref(false);
const selectedDbPort = ref<number | undefined>(undefined);
const detailInstances = ref<DbInstance[]>([]);
const detailAgentInfo = ref<{ port?: number; version?: string; os?: string } | null>(null);
const detailLoading = ref(false);
const targetOs = ref('');
const title = computed(() => state.draft?.name || state.cluster?.clusterName || state.selectedName || state.cluster?.clusterId || '未命名集群');
const nodeCount = computed(() => state.cluster?.nodes.length ?? 0);
const selectedKeys = ref<Array<string | number>>([]);
const tableNodes = computed(() => {
  const seen = new Set();
  const filtered = (state.cluster?.nodes ?? []).filter((n) => {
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

type NodeHealth = 'online' | 'ready' | 'undeployed' | 'dbdown' | 'offline';
// 优先判 agent 存活，再看数据库进程，最后看 Ha 用户验证结果；只有集群 operational 才叫在线
function health(n: HaNode): NodeHealth {
  if (!n.online) return 'offline';
  if (n.dbRunning === false) return 'dbdown';
  if (!n.mssqlDeployed) return 'undeployed';
  return state.cluster?.phase === 'operational' ? 'online' : 'ready';
}
const healthText = { online: '在线', ready: '已就绪', undeployed: '未就绪', dbdown: '数据库未运行', offline: '离线' } as const;
const healthTheme = { online: 'success', ready: 'primary', undeployed: 'warning', dbdown: 'danger', offline: 'danger' } as const;

function osDisplay(os?: string): string {
  const o = (os || '').toLowerCase();
  if (o.includes('win')) return 'Windows';
  if (o.includes('linux')) return 'Linux';
  return os || '-';
}
function nodePort(n: HaNode): number {
  const ok = n.mssql?.find((c) => c.ok);
  return (ok ?? n.mssql?.[0])?.port ?? 0;
}
function roleLabel(role?: string): string {
  return role === 'primary' ? '主节点' : '副节点';
}
function isJoinedInstance(inst: DbInstance): boolean {
  return (state.cluster?.nodes ?? []).some((n) => n.ip === inst.ip && nodePort(n) === inst.hostPort);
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

const extraNodes = ref<HaNode[]>([]);
// 保留版本标记，但不再清空 globalNodes，避免丢失历史节点
try { localStorage.setItem('mssqlha.storageVersion', '2'); } catch {}
const globalNodes = ref<HaNode[]>([]);
function loadGlobal() {
  try {
    const raw = localStorage.getItem('mssqlha.globalNodes');
    if (raw) { const arr = JSON.parse(raw); const seen=new Set(); globalNodes.value = (arr||[]).filter((n:any)=>{const k=`${n.ip}:${nodePort(n)}`; if(seen.has(k)) return false; seen.add(k); return true;}); }
  } catch { globalNodes.value = []; }
}
function saveGlobal() { try { localStorage.setItem('mssqlha.globalNodes', JSON.stringify(globalNodes.value)); } catch {} }
watch(globalNodes, saveGlobal, { deep: true });
loadGlobal();
// 持久化额外节点（同 IP 多实例）
const extraKey = computed(() => `mssqlha.extraNodes.${state.selectedIp || 'draft'}`);
function loadExtra() {
  try { const raw = localStorage.getItem(extraKey.value); if (raw) { const arr=JSON.parse(raw); const seen=new Set(); extraNodes.value=(arr||[]).filter((n:any)=>{const k=`${n.ip}:${nodePort(n)}`; if(seen.has(k)) return false; seen.add(k); return true;}); } } catch { extraNodes.value = []; }
}
function saveExtra() { try { localStorage.setItem(extraKey.value, JSON.stringify(extraNodes.value)); } catch {} }
watch(extraNodes, saveExtra, { deep: true });
watch(() => state.selectedIp, () => { loadExtra(); }, { immediate: true });

async function refresh(showLoading = true) {
  if (isDraft.value) return; // 草稿集群没有 agent 可连
  if (showLoading) loading.value = true;
  try {
    if (state.selectedIp) { try { await api.setTarget(state.selectedIp); } catch {} }
    const t0 = performance.now();
    const st = await api.status();
    const rtt = Math.round(performance.now() - t0);
    // 同时从本机 agent 拉取节点表，避免切换 agent 时丢失本地节点
    if (state.selectedIp && state.selectedIp !== '127.0.0.1') {
      try {
        await api.setTarget('127.0.0.1');
        const localSt = await api.status();
        if (localSt?.nodes?.length) {
          for (const n of localSt.nodes) {
            if (!globalNodes.value.some((g) => g.ip === n.ip && nodePort(g) === nodePort(n))) {
              globalNodes.value.push({ ...n });
            } else {
              const idx = globalNodes.value.findIndex((g) => g.ip === n.ip && nodePort(g) === nodePort(n));
              if (idx >= 0) globalNodes.value[idx] = { ...globalNodes.value[idx], ...n };
            }
          }
        }
      } catch { /* 本机 agent 未运行 */ }
      try { await api.setTarget(state.selectedIp); } catch {}
    }
    if (st) {
      if (st.nodes?.length) { for (const n of st.nodes) n.lagMs = rtt; }
      // seed globalNodes on first load
      if (!globalNodes.value.length && (state.cluster?.nodes?.length ?? 0) > 0) {
        globalNodes.value = [...(state.cluster?.nodes ?? [])];
      } else if (!globalNodes.value.length && (st.nodes?.length ?? 0) > 0) {
        globalNodes.value = [...(st.nodes ?? [])];
      }
      const merged = [...(st.nodes ?? [])];
      const missing = [];
      for (const n of [...(state.cluster?.nodes ?? []), ...extraNodes.value, ...globalNodes.value]) {
        if (!merged.some((x) => x.ip === n.ip && nodePort(x) === nodePort(n))) {
          const copy = { ...n, online: false, dbRunning: false, role: (n.ip === state.selectedIp ? n.role : 'secondary'), is_leader: (n.ip === state.selectedIp ? n.is_leader : false) };
          merged.push(copy);
          missing.push(copy);
        }
      }
      // 探测缺失节点是否在线
      for (const m of missing) {
        try {
          const t1 = performance.now();
          await api.setTarget(`${m.ip}:18630`);
          const s = await api.status(5000);
          m.lagMs = Math.round(performance.now() - t1);
          if (s) {
            m.online = true;
            const sn = (s.nodes ?? []).find((x) => x.ip === m.ip && nodePort(x) === nodePort(m));
            if (sn) {
              m.dbRunning = sn.dbRunning ?? true;
              m.mssqlDeployed = sn.mssqlDeployed ?? m.mssqlDeployed;
              m.phase = sn.phase ?? m.phase;
            } else {
              // 代理端没有该实例（多实例）：实时查 dbInstances 判断该端口是否在运行
              m.online = true;
              m.dbRunning = false;
              try {
                await api.setTarget(`${m.ip}:18630`);
                const r = await api.dbInstances();
                const inst = (r?.instances ?? []).find((x: any) => x.hostPort === nodePort(m));
                m.dbRunning = !!inst;
              } catch {
                m.dbRunning = false;
              }
            }
          }
        } catch {
          m.online = false;
        }
      }
      try { await api.setTarget(state.selectedIp); } catch {}
      // update globalNodes with fresh data (去重)
      for (const n of merged) {
        const idx = globalNodes.value.findIndex((g) => g.ip === n.ip && nodePort(g) === nodePort(n));
        if (idx >= 0) globalNodes.value[idx] = { ...globalNodes.value[idx], ...n };
        else globalNodes.value.push({ ...n });
      }
      // 去重 globalNodes
      const seen = new Set();
      globalNodes.value = globalNodes.value.filter((n) => {
        const k = `${n.ip}:${nodePort(n)}`;
        if (seen.has(k)) return false;
        seen.add(k);
        return true;
      });
      // 去重 merged（按 ip+端口）
      const mergedSeen = new Set();
      const deduped = merged.filter((n) => {
        const k = `${n.ip}:${nodePort(n)}`;
        if (mergedSeen.has(k)) return false;
        mergedSeen.add(k);
        return true;
      });
      st.nodes = deduped;
    }
    if (st && state.cluster) {
      if (!st.vipRw) st.vipRw = state.cluster.vipRw;
      if (!st.vipRo) st.vipRo = state.cluster.vipRo;
    }
    state.cluster = st;
  } catch { /* 保持旧状态 */ } finally { if (showLoading) loading.value = false; }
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
  showJoin.value = true;
  await discover();
}
async function discover() {
  discovering.value = true;
  try {
    // 只列未入集群的节点：已入集群的 agent 不再应答广播/mDNS，本机端口也会被过滤
    const found = await api.scanOnline().catch(() => [] as ClusterBrief[]);
    online.value = found.filter((b) => b.factory);
    if (!online.value.length) MessagePlugin.info('未发现可加入的新节点，可手动输入 IP 加入');
  } catch (e) { MessagePlugin.error(e instanceof Error ? e.message : String(e)); }
  finally { discovering.value = false; }
}
function pickTarget(ip: string) { joinTarget.value = ip; void loadDbInstances(); }
function confirmManual() { joinTarget.value = joinTarget.value.trim(); void loadDbInstances(); }
async function loadDbInstances() {
  const ip = joinTarget.value.trim();
  if (!ip) { dbInstances.value = []; return; }
  dbLoading.value = true;
  targetOs.value = '';
  try {
    await api.setTarget(ip);
    const st = await api.status().catch(() => null);
    targetOs.value = st?.nodes?.[0]?.os || '';
    const r = await api.dbInstances();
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
      removeDraft(draft.name);
      saveKnown(ip, st.clusterName || draft.name, st.vipRw || '');
      showJoin.value = false;
      needSa.value = false;
      saPass.value = '';
      await enterCluster(ip, st.clusterName || draft.name, draft.pass);
      MessagePlugin.success(`集群已同步到节点 ${ip}，可继续加入更多节点`);
      return;
    }
    const joinedCluster = await api.join(
      ip,
      state.clusterPass,
      needSa.value ? saUser.value.trim() : '',
      needSa.value ? saPass.value : '',
      selectedDbPort.value,
    );
    // 合并节点，避免只保留新节点而清空已有节点
    if (state.cluster && joinedCluster) {
      const merged = [...state.cluster.nodes];
      for (const n of joinedCluster.nodes ?? []) {
        const idx = merged.findIndex((x) => x.ip === n.ip);
        if (idx >= 0) merged[idx] = { ...merged[idx], ...n };
        else merged.push(n);
      }
      state.cluster = { ...state.cluster, ...joinedCluster, nodes: merged };
    } else {
      state.cluster = joinedCluster;
    }
    // 同步到全局节点列表，跨 agent 仍可见
    for (const n of state.cluster?.nodes ?? []) {
      const idx = globalNodes.value.findIndex((g) => g.ip === n.ip && nodePort(g) === nodePort(n));
      if (idx >= 0) globalNodes.value[idx] = { ...globalNodes.value[idx], ...n };
      else globalNodes.value.push({ ...n });
    }
    sessionStorage.setItem(`mssqlha-authed-${state.selectedIp}`, '1');
    showJoin.value = false;
    needSa.value = false;
    saPass.value = '';
    const joined = state.cluster.nodes.find((n) => n.ip === ip)?.mssql ?? [];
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
async function saveVip() { busy.value=true; try { state.cluster = await api.setVip(vipRw.value.trim(), vipRo.value.trim()); MessagePlugin.success("VIP 已更新"); await refresh(); } catch(e){ MessagePlugin.error(e instanceof Error?e.message:String(e)); } finally { busy.value=false; } }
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
    await api.setTarget(row.ip);
    result = await api.verifyNode(row.ip, state.clusterPass, cred?.user ?? '', cred?.pass ?? '', dbPort);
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
    if (dbPort && state.cluster && updated) {
      // 若初始化的是新实例，则在集群节点表新增一行，而不是覆盖原节点
      if (dbPort !== nodePort(updated)) {
        const extra: HaNode = { ...updated, mssql: [{ port: dbPort, container: '', login: 'ha_admin', ok: true, message: '', version: updated.mssqlVersion || '' }] };
        extraNodes.value.push(extra);
        state.cluster.nodes = [...state.cluster.nodes, extra];
      } else {
        const idx = state.cluster.nodes.findIndex((n) => n.ip === updated.ip && nodePort(n) === nodePort(updated));
        if (idx >= 0) state.cluster.nodes[idx] = { ...state.cluster.nodes[idx], ...updated };
        else state.cluster.nodes.push(updated);
      }
    } else if (updated && state.cluster) {
      const idx = state.cluster.nodes.findIndex((n) => n.ip === updated.ip);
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
async function loadDetailInstances() {
  const node = selectedNode.value;
  if (!node) { detailInstances.value = []; return; }
  detailLoading.value = true;
  try {
    await api.setTarget(node.ip);
    const info = await api.info().catch(() => null);
    detailAgentInfo.value = info;
    const r = await api.dbInstances();
    detailInstances.value = r.instances ?? [];
  } catch (e) {
    detailInstances.value = [];
    const msg = e instanceof Error ? e.message : String(e);
    if (msg.includes('未知方法') || msg.toLowerCase().includes('unknown method')) {
      MessagePlugin.info('该节点 agent 版本过旧，无法列出数据库实例，请先升级 agent');
    } else {
      MessagePlugin.error(msg);
    }
  } finally {
    detailLoading.value = false;
  }
}

async function removeNode() {
  const node = selectedNode.value;
  if (!node) return;
  busy.value = true;
  try {
    const isExtra = extraNodes.value.some((n) => n.ip === node.ip && nodePort(n) === nodePort(node));
    if (!isExtra) {
      try {
        await api.setTarget(node.ip);
        state.cluster = await api.removeNode(node.ip, nodePort(node) || undefined);
      } catch (e) {
        // 节点不在代理端（如仅前端额外实例），忽略
      }
    }
    extraNodes.value = extraNodes.value.filter((n) => !(n.ip === node.ip && nodePort(n) === nodePort(node)));
    globalNodes.value = globalNodes.value.filter((n) => !(n.ip === node.ip && nodePort(n) === nodePort(node)));
    if (state.cluster?.nodes) {
      state.cluster.nodes = state.cluster.nodes.filter((n) => !(n.ip === node.ip && nodePort(n) === nodePort(node)));
    }
    selectedKeys.value = [];
    MessagePlugin.success(`已移除节点 ${node.ip}:${nodePort(node)}`);
    await refresh();
  } catch (e) {
    MessagePlugin.error(e instanceof Error ? e.message : String(e));
  } finally {
    busy.value = false;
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
  void loadExtra();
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
          <div>
            <span class="card-title">{{ title }}</span>
            <span v-if="isDraft" style="font-size:12.5px;color:#e8a13c;margin-left:10px">尚未绑定节点 · 集群信息暂存于控制端</span>
            <span v-else style="font-size:12.5px;color:#888;margin-left:10px;display:inline-flex;align-items:center;gap:6px;flex-wrap:wrap">
              {{ state.cluster?.phase }} / term {{ state.cluster?.term }} · 读写VIP <t-input size="small" v-model="vipRw" style="width:120px" /> · 只读VIP <t-input size="small" v-model="vipRo" style="width:120px" /> <t-button size="small" variant="outline" @click="saveVip">保存</t-button>
            </span>
          </div>
          <div style="display:flex;gap:8px">
            <t-button theme="primary" @click="openJoin">加入节点</t-button>
            <t-button v-if="!isDraft && state.cluster?.phase !== 'operational' && (state.cluster?.nodes ?? []).every(n => n.mssqlDeployed && n.dbRunning !== false)" theme="success" :loading="busy" @click="startCluster">启动集群</t-button>
            <t-button v-if="!isDraft && state.cluster?.phase === 'operational'" variant="outline" theme="danger" :loading="busy" @click="stopCluster">停止集群</t-button>
            <t-button variant="outline" @click="navigate('select')">切换集群</t-button>
          </div>
        </div>
      </div>

      <div class="card">
        <div class="card-title" style="display:flex;align-items:center;gap:8px;flex-wrap:wrap">集群节点（{{ nodeCount }} 台）
          <template v-if="!isDraft">
            <t-button shape="circle" variant="text" theme="primary" size="small" :loading="refreshing" @click="doRefresh" title="刷新节点状态"><template #icon><RefreshIcon /></template></t-button>
            <t-button size="small" variant="outline" :disabled="!selectedNode" @click="selectedNode && doInitAuto(selectedNode)">初始化节点</t-button>
            <t-button size="small" variant="outline" :disabled="!selectedNode || selectedNode?.role==='primary' || !selectedNode?.mssqlDeployed || state.cluster?.phase!=='operational'" @click="selectedNode && failover(selectedNode.id)">切换为主</t-button>
            <t-button size="small" variant="outline" :disabled="!selectedNode" @click="showDetail = true; void loadDetailInstances()">节点详情</t-button>
            <t-button size="small" variant="outline" theme="danger" :disabled="!selectedNode" @click="showRemove = true">移除节点</t-button>
            <t-button size="small" theme="primary" variant="outline" @click="openSetup">初始化本机库</t-button>
          </template>
        </div>
        <div v-if="isDraft && !nodeCount" class="draft-hint">
          集群还没有节点。点右上「加入节点」，把集群名称和密码同步到第一台节点即可开始使用，后续节点用同样方式扩容。
        </div>
        <t-table :data="tableNodes" :columns="nodeCols" row-key="_key" size="small" class="node-table" style="margin-top:10px" :selected-row-keys="selectedKeys" @select-change="onSelectChange" row-selection-allow-uncheck select-on-row-click>
          <template #ip="{ row }">{{ row.ip }}</template>
          <template #port="{ row }">{{ nodePort(row) || '-' }}</template>
          <template #os="{ row }">{{ osDisplay(row.os) }}</template>
          <template #role="{ row }"><t-tag size="small" variant="outline" :theme="row.role==='primary'?'primary':'default'">{{ roleLabel(row.role) }}</t-tag></template>
          <template #health="{ row }">
            <t-tag size="small" variant="outline" :theme="healthTheme[health(row)]" :title="row.mssqlCheckedAt ? `最近验证：${row.mssqlCheckedAt}` : ''">{{ healthText[health(row)] }}</t-tag>
          </template>
          <template #lagMs="{ row }"><span style="font-size:11px;color:#666">{{ row.lagMs ?? 0 }} ms</span></template>

        </t-table>
      </div>
    <t-dialog placement="center" v-model:visible="showJoin" header="加入节点" width="580px" :footer="false">
      <div class="join-sec">
        <div class="join-sec-title"><span class="join-step">1</span>选择节点</div>
        <div style="display:flex;gap:8px;align-items:center;margin-bottom:10px">
          <t-button theme="primary" variant="outline" :loading="discovering" @click="discover">发现节点</t-button>
          <t-input-adornment style="flex:1">
            <t-input v-model="joinTarget" placeholder="或手动输入节点IP（单机多开可加端口 :18632）" @enter="confirmManual" />
          </t-input-adornment>
        </div>
        <div v-for="b in online" :key="b.ip" class="join-node-row">
          <b>{{ b.clusterName || '新节点' }}</b><span class="join-node-ip" style="color:#000;font-size:16px">{{ b.ip }}</span>
          <t-tag size="large" variant="outline" theme="warning">未入集群</t-tag>
          <t-button variant="outline" theme="primary" @click="pickTarget(b.ip)">加入</t-button>
        </div>
        <div class="join-hint" style="margin-top:8px">已入集群的节点不再对外发布，也不会出现在发现列表里。</div>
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
              <t-button size="small" variant="outline" theme="primary" :disabled="!row.selectable || busy || isJoinedInstance(row)" @click="selectedDbPort = row.hostPort; doJoin()">
                {{ isJoinedInstance(row) ? '已加入' : '加入' }}
              </t-button>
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
        <div class="join-foot">
          <t-button theme="primary" :loading="busy" @click="doJoin">{{ isDraft ? '同步并加入' : '验证并加入' }}</t-button>
        </div>
      </div>
    </t-dialog>

    <!-- 初始化节点：自动失败后填数据库账号密码再执行 -->
    <t-dialog placement="center" v-model:visible="showInit" :header="`初始化节点 ${initRow?.ip ?? ''}`" width="460px" :on-confirm="doInitWithCred" confirm-btn="再次执行" :confirm-loading="initBusy" :cancel-btn="{ content: '取消', disabled: initBusy }" :close-btn="!initBusy" :close-on-overlay-click="!initBusy" :close-on-esc-keydown="!initBusy">
      <div style="display:flex;flex-direction:column;gap:12px;padding:6px 0">
        <div class="init-note">自动初始化失败：{{ initNote }}</div>
        <div>数据库账号<t-input v-model="initUser" placeholder="默认 sa" style="margin-top:4px" /></div>
        <div>数据库密码<t-input v-model="initPass" type="password" placeholder="该实例的 SA 密码（仅用于建/修 ha_admin）" style="margin-top:4px" /></div>
        <div style="font-size:12.5px;color:#888">密码只进内存、不落盘；成功后节点状态会变回“已就绪”。</div>
      </div>
    </t-dialog>

    <!-- 初始化本机库弹窗：自动配当前 agent 本机的 SQL（只在当前连接的目标上执行） -->
    <t-dialog placement="center" v-model:visible="showSetup" header="初始化本机库" width="480px" :on-confirm="doSetup" confirm-btn="开始配置" :confirm-loading="settingUp" :cancel-btn="{ content: '取消', disabled: settingUp }" :close-btn="!settingUp" :close-on-overlay-click="!settingUp" :close-on-esc-keydown="!settingUp">
      <div style="display:flex;flex-direction:column;gap:12px;padding:6px 0">
        <div>SQL 端口<t-input-number v-model="setupPort" :min="1" :max="65535" style="width:100%;margin-top:4px" /></div>
        <div>Ha用户<t-input v-model="setupLogin" placeholder="默认 ha_admin：全网通用，不存在则新建并授 sysadmin" style="margin-top:4px" /></div>
        <div>Ha密码<t-input v-model="setupPw" type="password" placeholder="默认与集群密码一致（至少8位）" style="margin-top:4px" /></div>
        <div>SA 密码<t-input v-model="setupSa" type="password" placeholder="当前 SA 密码：容器自动建账号时用；Windows 原生 / agent 已配时可空" style="margin-top:4px" /></div>
        <div style="font-size:12.5px;color:#888">自动完成：混合验证、TCP + 固定端口、重启服务、放行防火墙，最后按Ha用户设密码（sa）或建账户并验登录。容器版 SQL 跳过系统配置直接验。密码只进内存，不记日志。</div>
      </div>
    </t-dialog>
    <!-- 节点详情：MSSQL版本与验证结果移到这里显示 -->
    <t-dialog placement="center" v-model:visible="showDetail" :header="`节点详情 ${selectedNode?.ip ?? ''}`" width="570px" :footer="false">
      <div v-if="selectedNode" style="display:grid;grid-template-columns:1fr 1fr;gap:8px 16px;padding:6px 0;font-size:13px">
        <div><b>IP：</b>{{ selectedNode.ip }}</div>
        <div><b>Agent端口：</b>{{ detailAgentInfo?.port ?? 18630 }}</div>
        <div><b>Agent版本：</b>{{ detailAgentInfo?.version || selectedNode.agentVersion || '—' }}</div>
        <div><b>系统：</b>{{ selectedNode.os || '—' }}</div>
        <div><b>角色：</b>{{ roleLabel(selectedNode.role) }}</div>
        <div><b>状态：</b>{{ healthText[health(selectedNode)] }}</div>
        <div><b>数据库运行：</b>{{ selectedNode.dbRunning === false ? '否' : '是' }}</div>
        <div><b>Ha用户已验证：</b>{{ selectedNode.mssqlDeployed ? '是' : '否' }}</div>
        <div v-if="selectedNode.mssqlCheckedAt"><b>最近验证：</b>{{ selectedNode.mssqlCheckedAt }}</div>
        <div><b>MSSQL验证：</b>
          <span v-if="!selectedNode.mssqlDeployed" style="color:#bbb">{{ selectedNode.mssql?.length ? '待复验' : '未验证' }}</span>
          <span v-for="c in selectedNode.mssqlDeployed ? (selectedNode.mssql ?? []) : []" :key="c.port" :title="c.ok ? (`${c.login || 'sa'} ` + (c.container || '') + ' ' + (c.version || '')) : c.message" :style="{ color: c.ok ? '#00a870' : '#e34d59', marginRight: '8px' }">{{ c.port }}{{ c.ok ? '✓' : '✗' }}</span>
        </div>
        <div><b>延迟：</b>{{ selectedNode.lagMs ?? 0 }} ms</div>
        <div style="grid-column:1/-1"><b>MSSQL版本：</b>{{ selectedNode.mssqlVersion || '—' }}</div>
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
            <template #name="{ row }">{{ row.name }}</template>
            <template #op="{ row }">
              <t-tag v-if="isJoinedInstance(row)" size="small" theme="success" variant="outline">已加入</t-tag>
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
    <!-- 移除节点确认 -->
    <t-dialog v-model:visible="showRemove" header="移除节点" width="420px" placement="center" :on-confirm="removeNode" confirm-btn="移除" :confirm-loading="busy" :cancel-btn="{ content: '取消', disabled: busy }" :close-btn="!busy" :close-on-overlay-click="!busy" :close-on-esc-keydown="!busy">
      <div style="padding:6px 0">确认移除节点 {{ selectedNode?.ip }}:{{ selectedNode ? nodePort(selectedNode) : '' }}？</div>
    </t-dialog>
  </section>
</template>
<style scoped>.card-title{font-size:15px;font-weight:600}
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
.content-loading{position:fixed;left:170px;right:0;top:0;bottom:0;background:rgba(255,255,255,.5);display:flex;align-items:center;justify-content:center;z-index:10}
.spinner{width:24px;height:24px;border:3px solid #dcdcdc;border-top-color:#165dff;border-radius:50%;animation:spin 0.8s linear infinite}
@keyframes spin{to{transform:rotate(360deg)}}
</style>
