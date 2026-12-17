<script setup lang="ts">
import { computed } from 'vue';

const props = withDefaults(defineProps<{
  page: number;
  pageSize: number;
  total: number;
  pageSizes?: number[];
}>(), { pageSizes: () => [20, 50, 100, 200] });

const emit = defineEmits<{
  (e: 'update:page', v: number): void;
  (e: 'update:pageSize', v: number): void;
}>();

const totalPages = computed(() => Math.max(1, Math.ceil(props.total / props.pageSize)));
const from = computed(() => (props.total === 0 ? 0 : (props.page - 1) * props.pageSize + 1));
const to = computed(() => Math.min(props.page * props.pageSize, props.total));
const sizeOptions = computed(() => props.pageSizes.map((s) => ({ label: `${s} 条/页`, value: s })));

function go(p: number) {
  const t = Math.min(Math.max(1, p), totalPages.value);
  if (t !== props.page) emit('update:page', t);
}
function sizeChange(v: number) {
  emit('update:pageSize', v);
  emit('update:page', 1);
}
</script>

<template>
  <div class="pager">
    <t-button size="small" variant="outline" :disabled="page <= 1" @click="go(1)">首页</t-button>
    <t-button size="small" variant="outline" :disabled="page <= 1" @click="go(page - 1)">上一页</t-button>
    <span class="pager-info">第 {{ page }} / {{ totalPages }} 页 · {{ from }}-{{ to }} 条 / 共 {{ total }} 条</span>
    <t-button size="small" variant="outline" :disabled="page >= totalPages" @click="go(page + 1)">下一页</t-button>
    <t-button size="small" variant="outline" :disabled="page >= totalPages" @click="go(totalPages)">末页</t-button>
    <t-select class="pager-size" size="small" :value="pageSize" :options="sizeOptions" @change="sizeChange" />
  </div>
</template>

<style scoped>
.pager{display:flex;align-items:center;gap:8px;justify-content:center;flex-wrap:wrap;padding:10px 0 2px}
.pager-info{font-size:12px;color:#7a8190;white-space:nowrap}
.pager-size{width:110px}
</style>
