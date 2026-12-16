<script setup lang="ts">
import { onUnmounted, ref, watch } from 'vue';
import { api } from '@/api/bridge';
import { state } from '@/stores/app';
import type { LogLine } from '@/types';

const logs = ref<LogLine[]>([]);
const categoryLabels: Record<string, string> = {
  system: '系统', cluster: '集群', vip: 'VIP 漂移', node: '节点状态',
  sync: '日志同步', account: '账号管理', update: '版本更新', discover: '节点发现', auth: '认证',
  backup: '备份', restore: '恢复', maintenance: '维护计划', audit: '审计',
};
function categoryLabel(c?: string) {
  return categoryLabels[c || 'system'] || c || '系统';
}
function rowClass(l: { level?: string }) {
  return `log-line lv-${l.level || 'info'}`;
}

let timer: number | undefined;
async function refreshLogs() {
  try {
    const r = await api.logs(300);
    logs.value = (r as any).lines ?? [];
  } catch { /* 抽屉打开时拉取失败保留旧日志 */ }
}
watch(() => state.logOpen, (open) => {
  if (timer) { window.clearInterval(timer); timer = undefined; }
  if (open) {
    void refreshLogs();
    timer = window.setInterval(() => { void refreshLogs(); }, 3000);
  }
});
onUnmounted(() => { if (timer) window.clearInterval(timer); });
</script>
<template>
  <t-drawer v-model:visible="state.logOpen" header="运行日志（最近 300 条）" :footer="false" size="460px">
    <div v-for="(l,i) in logs" :key="i" :class="rowClass(l)">
      <span class="t">{{ l.time }}</span><span class="cat">{{ categoryLabel(l.category) }}</span><span class="lv">{{ l.level }}</span><span class="msg">{{ l.message }}</span>
    </div>
    <div v-if="!logs.length" class="empty">暂无日志</div>
  </t-drawer>
</template>
<style scoped>
.log-line{display:flex;gap:6px;align-items:flex-start;font-size:12px;padding:4px 0;border-bottom:1px dashed #eef0f4;line-height:1.5}
.t{color:#9aa3b2;white-space:nowrap}.cat{flex:none;font-size:11px;padding:0 4px;border-radius:3px;background:#eef2ff;color:#2f54eb;white-space:nowrap}
.lv{flex:none;font-size:11px;padding:0 4px;border-radius:3px;background:#e8f7f0;color:#00875a}.lv-warn .lv{background:#fff3e0;color:#b26a00}.lv-error .lv{background:#fdecec;color:#d54941}.lv-debug .lv{background:#f2f3f5;color:#7a8190}
.msg{flex:1;min-width:0;word-break:break-word}
.empty{color:#9aa3b2;font-size:12px;text-align:center;padding:20px}
</style>
