<script setup lang="ts">
import { computed, onActivated, onMounted, ref, watch } from 'vue';
import { MessagePlugin } from 'tdesign-vue-next';
import { api, isNative } from '@/api/bridge';
import { state } from '@/stores/app';
import type { ClusterStatus, HaNode, UpdateAsset, UpdateCheck, UpdatePlatformAssets, UpdateStatus } from '@/types';

declare const __APP_VERSION__: string;
const consoleVersion = __APP_VERSION__;

type ProxyType = 'prefix' | 'http';
const PROXY_STORAGE_KEY = 'mssqlha.update.proxy.v1';
const proxy = ref('');
const proxyType = ref<ProxyType>('prefix');
const proxyTypeOptions = [
  { label: 'Http代理', value: 'http' },
  { label: '前缀代理', value: 'prefix' },
];
const proxyAddresses: Record<ProxyType, string> = { prefix: '', http: '' };

function saveProxySettings() {
  try {
    localStorage.setItem(PROXY_STORAGE_KEY, JSON.stringify({
      type: proxyType.value,
      prefix: proxyAddresses.prefix,
      http: proxyAddresses.http,
    }));
  } catch {
    /* localStorage 不可用时忽略 */
  }
}

function loadProxySettings() {
  try {
    const raw = localStorage.getItem(PROXY_STORAGE_KEY);
    if (!raw) return;
    const data = JSON.parse(raw) as { type?: string; prefix?: string; http?: string };
    if (typeof data.prefix === 'string') proxyAddresses.prefix = data.prefix;
    if (typeof data.http === 'string') proxyAddresses.http = data.http;
    if (data.type === 'http' || data.type === 'prefix') proxyType.value = data.type;
    proxy.value = proxyAddresses[proxyType.value];
  } catch {
    /* 忽略损坏的本地配置 */
  }
}

loadProxySettings();
watch(proxy, (value) => {
  proxyAddresses[proxyType.value] = value;
  saveProxySettings();
});
watch(proxyType, (next, prev) => {
  if (prev) proxyAddresses[prev] = proxy.value;
  proxy.value = proxyAddresses[next] || '';
  proxyAddresses[next] = proxy.value;
  saveProxySettings();
});
const check = ref<UpdateCheck | null>(null);
const checking = ref(false);
const consoleBusy = ref(false);
const agentBusy = ref(false);
const relayLog = ref<string[]>([]);

function verCmp(a: string, b: string): number {
  const pa = a.split('.').map((x) => parseInt(x, 10) || 0);
  const pb = b.split('.').map((x) => parseInt(x, 10) || 0);
  for (let i = 0; i < Math.max(pa.length, pb.length); i++) {
    const d = (pa[i] ?? 0) - (pb[i] ?? 0);
    if (d !== 0) return d > 0 ? 1 : -1;
  }
  return 0;
}

const nodes = computed<HaNode[]>(() => {
  const list = state.cluster?.nodes ?? [];
  const byIp = new Map<string, HaNode>();
  for (const n of list) {
    const prev = byIp.get(n.ip);
    if (!prev || verCmp(n.agentVersion || '0.0.0', prev.agentVersion || '0.0.0') > 0 || (!prev.online && n.online)) byIp.set(n.ip, n);
  }
  return [...byIp.values()];
});
function needUpdate(n: HaNode): boolean {
  if (!check.value?.latest) return false;
  return verCmp(check.value.latest, n.agentVersion || '0.0.0') > 0;
}

function normalizeAsset(a: UpdateAsset | null | undefined): UpdateAsset | null {
  if (!a) return null;
  return { ...a, name: a.name || a.file || '', size: Number(a.size) || 0, signature: a.signature || '' };
}

function normalizeCheck(raw: UpdateCheck): UpdateCheck {
  const agents: Record<string, UpdatePlatformAssets> = {};
  for (const [platform, p] of Object.entries(raw.agents || {})) {
    agents[platform] = {
      agent: normalizeAsset(p?.agent),
      updater: normalizeAsset(p?.updater),
    };
  }
  let agent = normalizeAsset(raw.agent);
  let updater = normalizeAsset(raw.updater);
  if (!agent) agent = agents.windows?.agent ?? null;
  if (!updater) updater = agents.windows?.updater ?? null;
  if (!agents.windows && (agent || updater)) agents.windows = { agent, updater };
  return {
    ...raw,
    agent,
    updater,
    console: normalizeAsset(raw.console),
    agents,
  };
}

const hasAgentAssets = computed(() => {
  const agents = check.value?.agents || {};
  return Object.values(agents).some((p) => !!p?.agent && !!p?.updater);
});
const consoleNeedsUpdate = computed(() => {
  const c = check.value;
  return !!c && !!c.console && verCmp(c.latest, consoleVersion) > 0;
});
const agentNeedsUpdate = computed(() => {
  const c = check.value;
  // 更新按钮只按在线 agent 的实际版本判断；后端 hasUpdate 表示控制端当前版本，不能用于 agent 节点
  if (!c || !hasAgentAssets.value) return false;
  return nodes.value.some((n) => n.online && needUpdate(n));
});
const hasAnyUpdate = computed(() => consoleNeedsUpdate.value || agentNeedsUpdate.value);
const agentCurrentVersion = computed(() => {
  const versions = [...new Set(nodes.value.filter((n) => n.online && n.agentVersion).map((n) => n.agentVersion))].sort(verCmp);
  if (versions.length) return versions.map((v) => `v${v}`).join(' / ');
  return check.value?.current ? `v${check.value.current}` : '-';
});

async function refreshClusterStatus() {
  let st: ClusterStatus | null = null;
  try {
    st = await api.status();
  } catch {
    /* 当前选中节点可能在重启或离线：先用已有节点列表逐节点探测版本 */
  }
  const baseNodes = st?.nodes ?? state.cluster?.nodes ?? [];
  // cluster.status 里的 agentVersion 来自各节点本地缓存的成员表，另一节点刚重启升级后
  // 可能还保留旧版本；这里直接向每台在线 agent 询问自身 app.info 校正版本和在线状态。
  const targets = [...new Set(baseNodes.filter((n) => n?.ip).map((n) => `${n.ip}:${n.agentPort || 18630}`))];
  const versions = new Map<string, string>();
  await Promise.all(targets.map(async (target) => {
    try {
      const info = await api.infoAt(target, 3000);
      const ver = String(info?.version || '').trim();
      if (ver) versions.set(target, ver);
    } catch { /* 节点离线或正在重启，保留原值 */ }
  }));
  for (const n of baseNodes) {
    const ver = versions.get(`${n.ip}:${n.agentPort || 18630}`);
    if (!ver) continue;
    n.agentVersion = ver;
    n.online = true;
  }
  if (st) state.cluster = st;
  else if (state.cluster) state.cluster = { ...state.cluster, nodes: baseNodes };
}

async function doCheck(auto = false) {
  if (checking.value) return;
  checking.value = true;
  try {
    const data = await api.updateCheck(proxy.value.trim(), proxyType.value);
    check.value = normalizeCheck(data);
    if (!consoleNeedsUpdate.value && !agentNeedsUpdate.value && !auto) {
      MessagePlugin.success('已是最新版本');
    }
  } catch (e) {
    if (!auto) MessagePlugin.error(e instanceof Error ? e.message : String(e));
  } finally {
    checking.value = false;
  }
}

onMounted(() => {
  void refreshClusterStatus();
});
onActivated(() => {
  void refreshClusterStatus();
});

async function updateConsoleNow(a: UpdateAsset) {
  consoleBusy.value = true;
  try {
    // 下载验包和自动卸载/安装/重启都交给本机 helper，成功后本进程退出
    await api.updateConsole(a.url, a.sha256, a.name, proxy.value.trim(), proxyType.value, a.signature || '');
    MessagePlugin.success('更新包已校验，正在自动卸载、安装并启动新版本');
  } catch (e) {
    MessagePlugin.error(e instanceof Error ? e.message : String(e));
  } finally {
    consoleBusy.value = false;
  }
}

function log(s: string) {
  const t = new Date();
  const hh = String(t.getHours()).padStart(2, '0');
  const mm = String(t.getMinutes()).padStart(2, '0');
  const ss = String(t.getSeconds()).padStart(2, '0');
  relayLog.value = [...relayLog.value, `${hh}:${mm}:${ss} ${s}`];
}

function nodePlatform(n: HaNode): 'windows' | 'linux' | null {
  const os = (n.os || '').toLowerCase();
  if (os.includes('podman') || os.includes('docker')) return null;
  if (os.includes('win')) return 'windows';
  if (os.includes('linux')) return 'linux';
  return null;
}

const safeName = (n: string) => n.replace(/[^A-Za-z0-9-_]/g, '-') || 'update.bin';

/** 分片 id 带上包 SHA 前 12 位，避免把上一个版本的残留分片当成当前包的续传依据 */
function pushId(name: string, sha256: string): string {
  const base = safeName(name).slice(0, 48);
  const tag = (sha256 || '').replace(/[^A-Za-z0-9]/g, '').slice(0, 12);
  return tag ? `${base}-${tag}` : base;
}

async function readAll(file: string): Promise<string[]> {
  const chunks: string[] = [];
  let offset = 0;
  for (;;) {
    const r = await api.updateReadLocal(file, offset, 1 << 20);
    if (r.base64) chunks.push(r.base64);
    offset += 1 << 20;
    if (r.eof) break;
  }
  return chunks;
}

function baseFileName(file: string): string {
  return String(file || '').replace(/\\/g, '/').split('/').pop() || '';
}

/** 让旧版 agent 也能安全续传/重试：它在收到分片后才会把 received 推进到 index+1 */
async function waitChunkAccepted(target: string, fileName: string, index: number, total: number): Promise<boolean> {
  for (let k = 0; k < 6; k++) {
    await new Promise((resolve) => setTimeout(resolve, 700));
    try {
      const st: UpdateStatus = await api.updateStatus(target, 5000);
      const rec = Number(st?.received) || 0;
      if (baseFileName(st?.file) === fileName && rec >= index + 1 && rec <= total) return true;
    } catch {
      /* 节点忙或重启中，继续等状态 */
    }
  }
  return false;
}

/**
 * 分发一个更新包的所有分片：
 * - 先按节点当前 updateStatus 决定续传起点（重试更新时不必从第 1 片重来）
 * - 单片超时先查状态确认是否已在节点落盘，避免对旧版 agent 重复追加
 * - 失败自动退避重试，最终仍失败才抛出带片号的错误
 */
async function pushPackageChunks(
  target: string,
  ip: string,
  kind: 'agent' | 'updater',
  id: string,
  chunks: string[],
): Promise<void> {
  const total = chunks.length;
  const fileName = `push-${id}.bin`;
  let start = 0;
  try {
    const st: UpdateStatus = await api.updateStatus(target, 5000);
    const rec = Number(st?.received) || 0;
    if (baseFileName(st?.file) === fileName && st?.phase === 'downloading' && rec > 0 && rec <= total) {
      start = rec;
      if (start < total) log(`${kind} ${ip} 从第 ${start + 1}/${total} 片继续分发`);
      else log(`${kind} ${ip} 已收到全部分片（${total}/${total}）`);
    }
  } catch {
    /* 读取状态失败则从头分发 */
  }

  const maxAttempts = 4;
  for (let i = start; i < total; i++) {
    let accepted = false;
    let lastErr: unknown = null;
    for (let attempt = 1; attempt <= maxAttempts && !accepted; attempt++) {
      try {
        await api.updatePush(id, i, total, chunks[i], target);
        accepted = true;
      } catch (e) {
        lastErr = e;
        log(`${kind} ${ip} 第 ${i + 1}/${total} 片分发失败：${e instanceof Error ? e.message : String(e)}，核对节点进度`);
        accepted = await waitChunkAccepted(target, fileName, i, total);
        if (!accepted && attempt < maxAttempts) {
          log(`${kind} ${ip} 第 ${i + 1}/${total} 片未写入，重试（${attempt}/${maxAttempts - 1}）`);
          await new Promise((resolve) => setTimeout(resolve, attempt * 1200));
        }
      }
    }
    if (!accepted) {
      throw new Error(`${kind} 包第 ${i + 1}/${total} 片分发失败：${lastErr instanceof Error ? lastErr.message : String(lastErr)}`);
    }
    if (i === 0 || (i + 1) % 10 === 0 || i + 1 === total) log(`${kind} ${ip} 包分发 ${i + 1}/${total} 片`);
  }
}

interface PreparedPlatform {
  agent: UpdateAsset;
  updater: UpdateAsset;
  agentChunks: string[];
  updaterChunks: string[];
}

/** 按节点平台下载多平台 agent/updater 包，再逐节点分发执行更新 */
async function updateAgents() {
  if (agentBusy.value || consoleBusy.value || !check.value) return;
  const latest = check.value.latest;
  const agentsMap = check.value.agents || {};
  const prevTarget = state.selectedIp;
  // 点击后立即禁用按钮，直到所有目标节点的分发、重启验证与最终状态刷新全部结束
  agentBusy.value = true;
  relayLog.value = [];
  try {
    await refreshClusterStatus();
    const outdated = nodes.value.filter((n) => needUpdate(n));
    const targets = outdated.filter((n) => n.online);
    const offline = outdated.filter((n) => !n.online);
    for (const n of offline) log(`节点 ${n.ip} 当前离线，跳过在线更新`);
    if (!targets.length) {
      if (offline.length) MessagePlugin.warning('其余旧版本 agent 当前离线，无法在线更新');
      else MessagePlugin.success('所有在线 agent 节点已是最新版本');
      return;
    }
    const byPlatform = new Map<string, HaNode[]>();
    for (const n of targets) {
      const rawOs = (n.os || '').toLowerCase();
      if (rawOs.includes('podman') || rawOs.includes('docker')) {
        log(`节点 ${n.ip} 为容器 Agent，请通过重建镜像升级，已跳过`);
        continue;
      }
      const platform = nodePlatform(n);
      if (!platform) {
        log(`节点 ${n.ip} 平台未知（${n.os || '未知'}），已跳过`);
        continue;
      }
      const list = byPlatform.get(platform) || [];
      list.push(n);
      byPlatform.set(platform, list);
    }
    if (!byPlatform.size) {
      MessagePlugin.warning('没有可自动更新的原生平台节点');
      return;
    }
    const targetCount = [...byPlatform.values()].reduce((sum, list) => sum + list.length, 0);
    log(`开始更新 agent，目标版本 ${latest}，共 ${targetCount} 个节点，涉及 ${byPlatform.size} 个平台`);
    const prepared = new Map<string, PreparedPlatform>();
    for (const [platform, list] of byPlatform) {
      const assets = agentsMap[platform];
      if (!assets?.agent || !assets?.updater) {
        log(`缺少 ${platform} 平台的 agent/updater 更新包，跳过 ${list.length} 个节点`);
        continue;
      }
      log(`下载 ${platform} 平台的 agent 与 updater 更新包…`);
      const fa = await api.updateFetch(assets.agent.url, safeName(assets.agent.name), assets.agent.sha256, proxy.value.trim(), proxyType.value, assets.agent.signature || '');
      const fu = await api.updateFetch(assets.updater.url, safeName(assets.updater.name), assets.updater.sha256, proxy.value.trim(), proxyType.value, assets.updater.signature || '');
      const agentChunks = await readAll(fa.file);
      const updaterChunks = await readAll(fu.file);
      prepared.set(platform, { agent: assets.agent, updater: assets.updater, agentChunks, updaterChunks });
      log(`${platform} 平台更新包就绪（agent ${agentChunks.length} 片，updater ${updaterChunks.length} 片）`);
    }
    let okCount = 0;
    let processed = 0;
    for (const [platform, list] of byPlatform) {
      const bundle = prepared.get(platform);
      if (!bundle) continue;
      for (const n of list) {
        const target = `${n.ip}:${n.agentPort || 18630}`;
        processed += 1;
        try {
          log(`向节点 ${target} 分发 ${platform} 更新包…（${processed}/${targetCount}）`);
          await api.setTarget(target);
          const agentId = pushId(bundle.agent.name, bundle.agent.sha256);
          const updaterId = pushId(bundle.updater.name, bundle.updater.sha256);
          await pushPackageChunks(target, n.ip, 'agent', agentId, bundle.agentChunks);
          const stA = await api.updateStatus(target);
          await pushPackageChunks(target, n.ip, 'updater', updaterId, bundle.updaterChunks);
          const stU = await api.updateStatus(target);
          let applyErr: unknown = null;
          try {
            await api.updateApply(stA.file, bundle.agent.sha256, latest, stU.file, bundle.updater.sha256, bundle.agent.signature || '', bundle.updater.signature || '');
          } catch (e) {
            // apply 会让被更新进程退出，RPC 连接重置属于预期，最终以重启后的版本为准
            applyErr = e;
          }
          let reached = false;
          for (let attempt = 0; attempt < 60; attempt++) {
            await new Promise((resolve) => setTimeout(resolve, attempt === 0 ? 1200 : 1000));
            try {
              const info = await api.info();
              if (String(info?.version || '') === latest) {
                reached = true;
                break;
              }
            } catch { /* agent 重启中，继续等待 */ }
          }
          if (!reached) {
            throw new Error(applyErr ? (applyErr instanceof Error ? applyErr.message : String(applyErr)) : `节点未在预期时间内升级到 ${latest}`);
          }
          log(`节点 ${target} 已移交升级程序并重启成功（目标版本 ${latest}）`);
          okCount++;
        } catch (e) {
          log(`节点 ${target} 更新失败：${e instanceof Error ? e.message : String(e)}`);
        }
      }
    }
    if (prevTarget) {
      try { await api.setTarget(prevTarget); } catch { /* 选中节点重启中 */ }
    }
    await refreshClusterStatus();
    if (okCount === targetCount) MessagePlugin.success(`全部 ${targetCount} 个节点已更新到 ${latest}`);
    else if (okCount) MessagePlugin.warning(`仅 ${okCount}/${targetCount} 个节点更新成功，其余节点可再次点击更新续传`);
    else MessagePlugin.warning('没有节点成功分发更新，请查看日志');
  } catch (e) {
    MessagePlugin.error(e instanceof Error ? e.message : String(e));
  } finally {
    if (prevTarget) {
      try { await api.setTarget(prevTarget); } catch { /* 选中节点重启中 */ }
    }
    agentBusy.value = false;
  }
}
</script>

<template>
  <div class="about-grid">
    <div class="card">
      <div class="card-title">检查更新</div>
      <div class="proxy-row">
        <t-select v-model="proxyType" :options="proxyTypeOptions" style="width: 128px; flex: 0 0 128px" :disabled="checking" />
        <t-input
          v-model="proxy"
          class="proxy-input"
          placeholder="代理地址（可选，如 http://127.0.0.1:7890 或 https://ghproxy.net/）"
          clearable
          :disabled="checking"
          @enter="doCheck()"
        />
        <t-button class="check-update-btn" theme="primary" :loading="checking" @click="doCheck()">检查更新</t-button>
      </div>
      <div class="muted">当前控制端版本 v{{ consoleVersion }}；检查更新会读取最新版本清单（支持 GitHub 代理加速）。</div>
      <div v-if="!isNative" class="muted">当前为浏览器/模拟模式，控制端自更新只能在桌面端执行。</div>
    </div>

    <div v-if="check && hasAnyUpdate" class="card">
      <div class="card-title-row">
        <div class="card-title">发现新版本</div>
        <div class="upd-version">v{{ check.latest }}</div>
      </div>
      <div v-if="check.notes" class="upd-notes">{{ check.notes }}</div>

      <div v-if="consoleNeedsUpdate && check.console" class="update-item">
        <div class="update-info">
          <div class="update-name">控制端</div>
          <div class="muted">当前 v{{ consoleVersion }}，安装包下载后自动卸载旧版、静默安装并启动新版</div>
        </div>
        <t-button theme="primary" :loading="consoleBusy" :disabled="agentBusy" @click="updateConsoleNow(check.console)">
          更新
        </t-button>
      </div>

      <div v-if="agentNeedsUpdate" class="update-item">
        <div class="update-info">
          <div class="update-name">agent端 <span style="margin-left: 8px; font-size: 12px; font-weight: 400; color: #4e5969">当前 {{ agentCurrentVersion }}</span></div>
          <div class="muted">先将 Windows/Linux 对应平台的 agent 与 updater 更新包下载到本机，再分发给所有在线原生 agent 节点执行更新</div>
        </div>
        <t-button theme="primary" :loading="agentBusy" :disabled="consoleBusy || agentBusy || checking" @click="updateAgents">
          {{ agentBusy ? '更新中…' : '更新' }}
        </t-button>
      </div>

      <div v-if="relayLog.length" class="relay-log">
        <div v-for="(line, i) in relayLog" :key="i">{{ line }}</div>
      </div>
    </div>

    <div class="card">
      <div class="card-title-row">
        <div class="card-title">Agent 节点</div>
        <div class="muted">共 {{ nodes.length }} 个</div>
      </div>
      <div v-if="!nodes.length" class="muted" style="margin-top: 8px">暂无 Agent 节点</div>
      <div v-else class="agent-table">
        <div class="agent-row agent-head">
          <span>节点IP</span>
          <span>主机</span>
          <span>版本</span>
          <span>状态</span>
        </div>
        <div v-for="n in nodes" :key="n.ip" class="agent-row">
          <span>{{ n.ip || '-' }}</span>
          <span>{{ n.hostname || '-' }}</span>
          <span>{{ n.agentVersion ? 'v' + n.agentVersion : '-' }}</span>
          <span :class="n.online ? 'agent-online' : 'agent-offline'">{{ n.online ? '在线' : '离线' }}</span>
        </div>
      </div>
    </div>
  </div>
</template>

<style scoped>
.about-grid {
  display: flex;
  flex-direction: column;
  gap: 12px;
}
.card-title {
  font-size: 15px;
  font-weight: 600;
}
.card-title-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
}
.upd-version {
  font-size: 13px;
  color: #2f54eb;
  font-weight: 600;
}
.proxy-row {
  display: flex;
  align-items: center;
  gap: 10px;
  margin: 12px 0 8px;
}
.proxy-row > :first-child {
  flex: 1;
  min-width: 0;
}
.check-update-btn,
.check-update-btn.t-button {
  padding-left: 15px !important;
  padding-right: 15px !important;
  flex: 0 0 auto;
}
.check-update-btn :deep(.t-button) {
  padding-left: 15px !important;
  padding-right: 15px !important;
}
.muted {
  font-size: 13px;
  color: #4e5969;
}
.upd-notes {
  margin: 8px 0 4px;
  font-size: 13px;
  color: #4e5969;
  white-space: pre-wrap;
  word-break: break-word;
  max-height: 120px;
  overflow: auto;
}
.update-item {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  padding: 12px 0;
  border-top: 1px solid #eef0f5;
  margin-top: 8px;
}
.update-info {
  min-width: 0;
}
.update-name {
  font-size: 14px;
  font-weight: 500;
  margin-bottom: 4px;
}
.relay-log {
  margin-top: 10px;
  max-height: 220px;
  overflow: auto;
  background: #f4f6fb;
  border-radius: 8px;
  padding: 10px 12px;
  font-size: 12px;
  color: #333;
  line-height: 1.7;
}
.agent-table {
  margin-top: 8px;
}
.agent-row {
  display: grid;
  grid-template-columns: 1.3fr 1.5fr 0.8fr 0.6fr;
  gap: 8px;
  align-items: center;
  padding: 8px 4px;
  border-top: 1px solid #eef0f5;
  font-size: 13px;
}
.agent-head {
  border-top: none;
  color: #4e5969;
  font-size: 12px;
  padding-top: 4px;
}
.agent-row > span {
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.agent-online {
  color: #00a870;
  font-weight: 500;
}
.agent-offline {
  color: #9b9b9b;
}
</style>
