<script setup lang="ts">
import { onMounted, ref } from 'vue';
import { MessagePlugin } from 'tdesign-vue-next';
import { api } from '@/api/bridge';
import { state } from '@/stores/app';

const busy = ref('');
const showPlan = ref(false);
const cols = [
  { colKey: 'name', title: '文件名' },
  { colKey: 'mtime', title: '备份时间' },
  { colKey: 'kind', title: '类型' },
  { colKey: 'size', title: '大小' },
  { colKey: 'sha256', title: 'SHA256' },
  { colKey: 'presence', title: '节点对账' },
  { colKey: 'op', title: '操作' },
];

function fmtSize(n: number) {
  if (n >= 1024 * 1024) return `${(n / 1024 / 1024).toFixed(1)}MB`;
  if (n >= 1024) return `${(n / 1024).toFixed(1)}KB`;
  return `${n}B`;
}

async function openPlan() {
  showPlan.value = true;
  try {
    state.plan = await api.plan();
  } catch (e) {
    MessagePlugin.error(e instanceof Error ? e.message : String(e));
  }
}
async function savePlan() {
  if (!state.plan) return;
  try {
    state.plan = await api.savePlan(state.plan);
    showPlan.value = false;
    MessagePlugin.success(`计划已同步全网 v${state.plan.version}`);
  } catch (e) {
    MessagePlugin.error(e instanceof Error ? e.message : String(e));
  }
}

async function download(name: string) {
  busy.value = name;
  try {
    const r = await api.download(name);
    const bin = atob(r.base64);
    const bytes = new Uint8Array(bin.length);
    for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
    const url = URL.createObjectURL(new Blob([bytes.buffer as ArrayBuffer], { type: 'application/octet-stream' }));
    const a = document.createElement('a');
    a.href = url;
    a.download = r.name;
    document.body.appendChild(a);
    a.click();
    a.remove();
    URL.revokeObjectURL(url);
    MessagePlugin.success(`已下载 ${r.name}`);
  } catch (e) {
    MessagePlugin.error(e instanceof Error ? e.message : String(e));
  } finally { busy.value = ''; }
}
onMounted(() => { if (!state.plan) api.plan().then((p) => { state.plan = p; }).catch(() => {}); });
</script>
<template>
  <div class="card">
    <div style="display:flex;align-items:center;justify-content:space-between">
      <span class="card-title">备份文件（多节点对账 manifest，支持下载）</span>
      <t-button theme="primary" variant="outline" @click="openPlan">备份计划</t-button>
    </div>
    <t-table :data="state.files" :columns="cols" row-key="name" size="small" style="margin-top:10px">
      <template #mtime="{ row }">{{ row.mtime || '—' }}</template>
      <template #kind="{ row }"><t-tag size="small">{{ row.kind }}</t-tag></template>
      <template #size="{ row }">{{ fmtSize(row.size) }}</template>
      <template #sha256="{ row }"><span style="font-size:12px;color:#888">{{ String(row.sha256).slice(0, 12) }}…</span></template>
      <template #presence="{ row }">
        <span v-for="(v,k) in row.nodePresence" :key="k" :style="{color: v?'#00a870':'#e34d59', marginRight:'8px', fontSize:'12.5px'}">{{ k }}{{ v?'✓':'✗' }}</span>
      </template>
      <template #op="{ row }">
        <t-button size="small" variant="outline" :loading="busy===row.name" @click="download(row.name)">下载</t-button>
      </template>
    </t-table>

    <t-dialog v-model:visible="showPlan" header="备份计划设置" :on-confirm="savePlan" confirm-btn="保存并同步全网">
      <div v-if="state.plan" style="padding:6px 0">
        <div style="font-size:12.5px;color:#888">改一台 = 同步全网 v{{ state.plan.version }}</div>
        <div style="display:grid;grid-template-columns:1fr 1fr;gap:12px;margin-top:12px;align-items:center">
          <span>每天FULL</span><t-input v-model="state.plan.fullCron" />
          <span>DIFF间隔(小时)</span><t-input v-model="state.plan.diffHours" type="number" />
          <span>LOG间隔(秒)</span><t-input v-model="state.plan.logSec" type="number" />
          <span>保留FULL(天)</span><t-input v-model="state.plan.retainFull" type="number" />
          <span>同步限速(Mbps)</span><t-input v-model="state.plan.bandwidthMbps" type="number" />
        </div>
      </div>
    </t-dialog>
  </div>
</template>
<style scoped>.card-title{font-size:15px;font-weight:600}</style>
