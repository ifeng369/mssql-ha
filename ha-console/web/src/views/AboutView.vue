<script setup lang="ts">
import { computed, ref } from 'vue';
import { MessagePlugin } from 'tdesign-vue-next';
import { api, isNative } from '@/api/bridge';
import { state } from '@/stores/app';
import type { HaNode, UpdateAsset, UpdateCheck } from '@/types';

const check = ref<UpdateCheck | null>(null);
const checking = ref(false);
const consoleBusy = ref(false);
const relayBusy = ref(false);
const relayLog = ref<string[]>([]);
const updatedNodes = ref<Set<string>>(new Set());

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
    if (!prev || (n.agentVersion || '') > (prev.agentVersion || '') || (!prev.online && n.online)) byIp.set(n.ip, n);
  }
  return [...byIp.values()];
});
function needUpdate(n: HaNode): boolean {
  if (!check.value?.latest) return false;
  return verCmp(check.value.latest, n.agentVersion || '0.0.0') > 0;
}

async function doCheck() {
  checking.value = true;
  try {
    check.value = await api.updateCheck();
    if (!check.value.hasUpdate) MessagePlugin.success('已是最新版本');
  } catch (e) {
    MessagePlugin.error(e instanceof Error ? e.message : String(e));
  } finally {
    checking.value = false;
  }
}

async function updateConsoleNow(a: UpdateAsset) {
  consoleBusy.value = true;
  try {
    // 下载验包在 Rust 侧完成；成功后本进程直接退出、安装器接管，此行之后无返回
    await api.updateConsole(a.url, a.sha256, a.name);
    MessagePlugin.success('更新包已启动，管理端即将退出并更新');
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

/** 控制台下载一次 → 内网逐节点分发（无外网节点靠中转）：hub 负责下载，中转站只做 read/push/apply */
async function relayAll() {
  if (!check.value?.agent || !check.value?.updater) { MessagePlugin.warning('请先检查更新，拿到 agent/updater 更新包信息'); return; }
  if (!state.selectedIp) { MessagePlugin.warning('请先到入口选定集群'); return; }
  const hub = state.selectedIp;
  const agent = check.value.agent;
  const updater = check.value.updater;
  const latest = check.value.latest;
  const targets = nodes.value.filter((n) => n.online);
  if (!targets.length) { MessagePlugin.warning('暂无在线节点'); return; }
  relayBusy.value = true;
  relayLog.value = [];
  updatedNodes.value = new Set();
  try {
    // 1. hub 下载双包（已存在且 SHA 对上会自动复用）
    await api.setTarget(hub);
    log(`hub(${hub}) 下载 agent 包…`);
    const dlA = await api.updateDownload(agent.url, agent.name, agent.sha256, agent.size);
    log(`hub(${hub}) 下载 updater 包…`);
    const dlU = await api.updateDownload(updater.url, updater.name, updater.sha256, updater.size);
    // 2. 一次性读入内存（包约数 MB，1MB 分片循环读完）
    async function readAll(file: string): Promise<string[]> {
      const chunks: string[] = [];
      let offset = 0;
      for (;;) {
        const r = await api.updateRead(file, offset, 1 << 20);
        if (r.base64) chunks.push(r.base64);
        offset += 1 << 20;
        if (r.eof) break;
      }
      return chunks;
    }
    log('读取 hub 更新包到内存…');
    const agentChunks = await readAll(dlA.file);
    const updaterChunks = await readAll(dlU.file);
    // 3. 逐节点分发：先远端，最后 hub 自己（hub apply 后连接即断，故殿后）
    const hubFirst = targets.filter((n) => n.ip !== hub);
    const hubSelf = targets.filter((n) => n.ip === hub);
    for (const n of [...hubFirst, ...hubSelf]) {
      try {
        await api.setTarget(n.ip);
        // agent 包分片
        for (let i = 0; i < agentChunks.length; i++) {
          await api.updatePush(agent.name.replace(/[^A-Za-z0-9-_]/g, '-'), i, agentChunks.length, agentChunks[i]);
        }
        const stA = await api.updateStatus();
        // updater 包分片
        for (let i = 0; i < updaterChunks.length; i++) {
          await api.updatePush(updater.name.replace(/[^A-Za-z0-9-_]/g, '-'), i, updaterChunks.length, updaterChunks[i]);
        }
        const stU = await api.updateStatus();
        // apply：远端 agent 随即退出，RPC 断开属正常，直接记移交成功
        await api.updateApply(stA.file, agent.sha256, latest, stU.file, updater.sha256).catch(() => null);
        log(`节点 ${n.ip} 已移交升级程序（目标 ${latest}），稍后在节点列表确认版本`);
        updatedNodes.value = new Set([...updatedNodes.value, n.id]);
      } catch (e) {
        log(`节点 ${n.ip} 分发失败：${e instanceof Error ? e.message : String(e)}`);
      }
    }
    try { await api.setTarget(hub); } catch { /* hub 正在重启时切不回去，属正常 */ }
    log('分发结束：hub 已最后应用更新，管理目标 agent 重启中，稍后自动恢复');
    MessagePlugin.success('分发完成，各节点升级程序接管中');
  } catch (e) {
    MessagePlugin.error(e instanceof Error ? e.message : String(e));
  } finally {
    relayBusy.value = false;
  }
}
</script>

<template>
  <div class="about-grid">
    <div class="card">
      <div class="card-title-row">
        <span class="card-title">管理端（控制台）</span>
        <t-button size="small" variant="outline" :loading="checking" @click="doCheck">检查更新</t-button>
      </div>
      <div v-if="check?.console" class="upd-line">
        <span>最新 {{ check.latest }}：{{ check.notes || '常规更新' }}</span>
      </div>
      <div class="btn-row">
        <t-button
          v-if="check?.hasUpdate && check?.console"
          theme="primary" :loading="consoleBusy"
          @click="updateConsoleNow(check.console)"
        >下载并更新管理端</t-button>
      </div>
      <p v-if="!isNative" class="muted">浏览器演示模式下更新按钮仅走 mock，不会真下载。</p>
    </div>

    <div class="card">
      <div class="card-title-row">
        <span class="card-title">节点 agent</span>
        <span style="display:flex;gap:8px">
          <t-button size="small" variant="outline" :loading="checking" @click="doCheck">检查 agent 更新</t-button>
          <t-button
            size="small" theme="primary" :loading="relayBusy"
            :disabled="!check?.hasUpdate || !check?.agent"
            @click="relayAll"
          >更新全部节点</t-button>
        </span>
      </div>
      <p class="muted">控制台下载一次，内网逐节点中转；无外网节点同样可达。当前共 {{ nodes.length }} 节点。</p>
      <t-table
        :data="nodes" row-key="id" size="small"
        :columns="[
          { title: '节点', colKey: 'ip' },
          { title: '主机', colKey: 'hostname' },
          { title: 'agent版本', colKey: 'agentVersion' },
          { title: '状态', colKey: 'online' },
        ]"
      >
        <template #online="{ row }">{{ row.online ? '在线' : '离线' }}{{ needUpdate(row) ? ' · 待更新' : '' }}{{ updatedNodes.has(row.id) ? ' · 已分发' : '' }}</template>
      </t-table>
      <div v-if="relayLog.length" class="relay-log">
        <div v-for="(l, i) in relayLog" :key="i">{{ l }}</div>
      </div>
    </div>
  </div>
</template>

<style scoped>
.about-grid{display:flex;flex-direction:column;gap:12px}
.card-title{font-size:15px;font-weight:600}
.card-title-row{display:flex;align-items:center;justify-content:space-between}
.muted{font-size:13px;color:#4e5969}
.upd-line{font-size:13px;margin:8px 0;color:#2f54eb}
.btn-row{display:flex;gap:10px;margin-top:10px}
.relay-log{margin-top:10px;max-height:220px;overflow:auto;background:#f4f6fb;border-radius:8px;padding:10px 12px;font-size:12px;color:#333;line-height:1.7}
</style>
