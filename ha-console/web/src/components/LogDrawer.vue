<script setup lang="ts">
import { state } from '@/stores/app';
</script>
<template>
  <t-drawer v-model:visible="state.logOpen" header="运行日志" :footer="false" size="420px">
    <div v-for="(l,i) in state.logs" :key="i" class="log-line">
      <span class="t">{{ l.time }}</span><span class="lv">{{ l.level }}</span><span>{{ l.message }}</span>
    </div>
    <div v-if="!state.logs.length" class="empty">暂无日志</div>
  </t-drawer>
</template>
<style scoped>
.log-line{display:flex;gap:8px;font-size:12px;padding:4px 0;border-bottom:1px dashed #eef0f4}
.t{color:#9aa3b2}.lv{color:#2f54eb}
.empty{color:#9aa3b2;font-size:12px;text-align:center;padding:20px}
</style>
