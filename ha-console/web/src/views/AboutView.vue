<script setup lang="ts">
import { computed, onActivated, onMounted, ref, watch } from 'vue';
import { api, isNative } from '@/api/bridge';
import { state } from '@/stores/app';
import {
  updateStore,
  verCmp,
  dedupeNodes,
  refreshClusterStatus,
  syncUpdateStore,
  isCheckStale,
  doCheck as doCheckStore,
  updateConsoleNow as updateConsoleStore,
  updateAgents as updateAgentsStore,
} from '@/stores/update';
import type { HaNode, UpdateAsset } from '@/types';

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

const check = computed(() => updateStore.check);
const checking = computed(() => updateStore.checking);
const consoleBusy = computed(() => updateStore.consoleBusy);
const agentBusy = computed(() => updateStore.agentBusy);
const relayLog = computed(() => updateStore.relayLog);

const nodes = computed<HaNode[]>(() => dedupeNodes());
function needUpdate(n: HaNode): boolean {
  if (!check.value?.latest) return false;
  return verCmp(check.value.latest, n.agentVersion || '0.0.0') > 0;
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
function systemLabel(n: HaNode): string {
  const o = (n.os || '').toLowerCase();
  if (o.includes('win')) return 'Windows';
  if (o.includes('linux')) return 'Linux';
  if (o.includes('podman')) return 'Podman';
  if (o.includes('docker')) return 'Docker';
  if (n.mssql?.some((c) => c.container)) return 'Podman';
  return n.os || '-';
}
const agentCurrentVersion = computed(() => {
  const versions = [...new Set(nodes.value.filter((n) => n.online && n.agentVersion).map((n) => n.agentVersion))].sort(verCmp);
  if (versions.length) return versions.map((v) => `v${v}`).join(' / ');
  return check.value?.current ? `v${check.value.current}` : '-';
});

async function doCheck(auto = false) {
  return doCheckStore(proxy.value, proxyType.value, auto);
}

async function updateConsoleNow(a: UpdateAsset) {
  return updateConsoleStore(a, proxy.value, proxyType.value);
}

async function updateAgents() {
  return updateAgentsStore(proxy.value, proxyType.value);
}

function maybeAutoCheck() {
  if (updateStore.checking || updateStore.agentBusy || updateStore.consoleBusy) return;
  // 有缓存结果先立即显示；超过 TTL 再后台静默刷新，刷新前卡片不消失
  if (isCheckStale()) void doCheck(true);
}

onMounted(() => {
  syncUpdateStore();
  void refreshClusterStatus();
  maybeAutoCheck();
});
onActivated(() => {
  syncUpdateStore();
  void refreshClusterStatus();
  maybeAutoCheck();
});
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
          <span>系统</span>
          <span>版本</span>
          <span>状态</span>
        </div>
        <div v-for="n in nodes" :key="n.ip" class="agent-row">
          <span>{{ n.ip || '-' }}</span>
          <span>{{ n.hostname || '-' }}</span>
          <span>{{ systemLabel(n) }}</span>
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
  grid-template-columns: 1.2fr 1.4fr 0.7fr 0.7fr 0.55fr;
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
