<script setup lang="ts">
import { onMounted, ref } from 'vue';
import { MessagePlugin } from 'tdesign-vue-next';
import { api } from '@/api/bridge';
import { state } from '@/stores/app';

const loadingLogs = ref(false);

async function refreshLogs() {
  loadingLogs.value = true;
  try {
    const r = await api.logs(200);
    state.logs = (r as any).lines ?? [];
  } catch (e) {
    MessagePlugin.error(e instanceof Error ? e.message : String(e));
  } finally { loadingLogs.value = false; }
}
onMounted(() => { void refreshLogs(); });
</script>

<template>
  <div class="card">
    <div style="display:flex;align-items:center;gap:10px">
      <span class="card-title">运行日志</span>
      <t-button size="small" variant="outline" :loading="loadingLogs" @click="refreshLogs" style="margin-left:auto">刷新日志</t-button>
    </div>
    <div style="margin-top:8px;max-height:480px;overflow:auto;font-size:12.5px;line-height:1.7">
      <div v-for="(l, i) in state.logs" :key="i"><span style="color:#999">{{ l.time }}</span> [{{ l.level }}] {{ l.message }}</div>
      <div v-if="!state.logs.length" style="color:#999">暂无日志</div>
    </div>
  </div>
</template>
<style scoped>.card-title{font-size:15px;font-weight:600}</style>
