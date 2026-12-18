<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref, watch } from 'vue';
import { MessagePlugin } from 'tdesign-vue-next';
import { api } from '@/api/bridge';
import type { LogLine } from '@/types';

const loadingLogs = ref(false);
const category = ref('all');
const level = ref('all');
const keyword = ref('');
const page = ref(1);
const pageSize = ref(50);
const total = ref(0);
const totalPages = ref(1);
const logs = ref<LogLine[]>([]);
let timer: number | undefined;
let filterTimer: number | undefined;

const categoryLabels: Record<string, string> = {
  system: '系统',
  cluster: '集群',
  vip: 'VIP 漂移',
  node: '节点状态',
  sync: '日志同步',
  account: '账号管理',
  update: '版本更新',
  discover: '节点发现',
  auth: '认证',
  backup: '备份',
  restore: '恢复',
  maintenance: '维护计划',
  audit: '审计',
};
const levelLabels: Record<string, string> = {
  debug: '调试',
  info: '信息',
  warn: '警告',
  error: '错误',
};
function categoryLabel(c?: string) {
  return categoryLabels[c || 'system'] || c || '系统';
}
function levelLabel(l?: string) {
  return levelLabels[l || 'info'] || l || '信息';
}
function rowClass(l: { level?: string }) {
  return `log-row lv-${l.level || 'info'}`;
}

const categories = computed(() => {
  const set = new Set(Object.keys(categoryLabels));
  for (const l of logs.value) if (l.category) set.add(l.category);
  return [...set];
});
const categoryOptions = computed(() => [
  { label: '全部分类', value: 'all' },
  ...categories.value.map((c) => ({ label: categoryLabel(c), value: c })),
]);
const levelOptions = [
  { label: '全部级别', value: 'all' },
  ...Object.entries(levelLabels).map(([value, label]) => ({ label, value })),
];
const pageSizeOptions = [20, 50, 100, 200].map((v) => ({ label: `${v} 条/页`, value: v }));

async function refreshLogs(silent = false) {
  if (!silent) loadingLogs.value = true;
  try {
    const r = await api.logsPaged({
      page: page.value,
      pageSize: pageSize.value,
      category: category.value === 'all' ? '' : category.value,
      level: level.value === 'all' ? '' : level.value,
      q: keyword.value.trim(),
    });
    total.value = r.total ?? 0;
    totalPages.value = r.totalPages ?? 1;
    if (page.value > totalPages.value && totalPages.value >= 1) {
      page.value = totalPages.value;
      return refreshLogs(silent);
    }
    logs.value = r.lines ?? [];
  } catch (e) {
    if (!silent) MessagePlugin.error(e instanceof Error ? e.message : String(e));
  } finally { if (!silent) loadingLogs.value = false; }
}

function resetAndRefresh() {
  if (filterTimer) window.clearTimeout(filterTimer);
  filterTimer = window.setTimeout(() => {
    page.value = 1;
    void refreshLogs();
  }, 250);
}
function searchLogs() {
  if (filterTimer) window.clearTimeout(filterTimer);
  page.value = 1;
  void refreshLogs();
}
function goPage(p: number) {
  const target = Math.min(Math.max(1, p), Math.max(1, totalPages.value));
  if (target === page.value) return;
  page.value = target;
  void refreshLogs();
}
function changePageSize() {
  page.value = 1;
  void refreshLogs();
}

watch([category, level], resetAndRefresh);
onMounted(() => {
  void refreshLogs();
  timer = window.setInterval(() => { void refreshLogs(true); }, 3000);
});
onUnmounted(() => {
  if (timer) window.clearInterval(timer);
  if (filterTimer) window.clearTimeout(filterTimer);
});
</script>

<template>
  <div class="card logs-card">
    <div class="logs-head">
      <span class="card-title">运行日志</span>
    </div>
    <div class="logs-toolbar">
      <t-select v-model="category" size="small" :options="categoryOptions" placeholder="全部分类" style="width:140px" />
      <t-select v-model="level" size="small" :options="levelOptions" placeholder="全部级别" style="width:110px" />
      <t-input v-model="keyword" size="small" type="search" placeholder="搜索关键字…" style="width:180px" @enter="searchLogs" />
      <t-button size="small" variant="outline" :loading="loadingLogs" @click="searchLogs">搜索</t-button>
      <t-button size="small" variant="outline" :loading="loadingLogs" @click="refreshLogs()">刷新日志</t-button>
    </div>
    <div class="logs-body">
      <div v-for="(l, i) in logs" :key="`${page}-${i}`" :class="rowClass(l)">
        <span class="t">{{ l.time || '—' }}</span>
        <span class="cat">{{ categoryLabel(l.category) }}</span>
        <span class="lv">{{ levelLabel(l.level) }}</span>
        <span class="msg">{{ l.message }}</span>
      </div>
      <div v-if="!logs.length" class="empty">暂无日志</div>
    </div>
    <div class="pager">
      <t-button size="small" variant="outline" :disabled="page <= 1" @click="goPage(1)">首页</t-button>
      <t-button size="small" variant="outline" :disabled="page <= 1" @click="goPage(page - 1)">上一页</t-button>
      <span class="pager-info">第 {{ page }} / {{ totalPages }} 页（共 {{ total }} 条）</span>
      <t-button size="small" variant="outline" :disabled="page >= totalPages" @click="goPage(page + 1)">下一页</t-button>
      <t-button size="small" variant="outline" :disabled="page >= totalPages" @click="goPage(totalPages)">末页</t-button>
      <t-select v-model="pageSize" class="pager-size" size="small" :options="pageSizeOptions" placeholder="每页条数" @change="changePageSize" />
    </div>
  </div>
</template>

<style scoped>
.card-title{font-size:15px;font-weight:600}
.logs-card{height:100%;display:flex;flex-direction:column;overflow:hidden}
.logs-head{display:flex;align-items:center;gap:10px}
.pager-size{width:110px}
.logs-toolbar{display:flex;gap:8px;flex-wrap:wrap;margin-top:12px}
.logs-body{margin-top:10px;flex:1;min-height:0;overflow:auto;font-size:12px;line-height:1.7;border:1px solid #eef0f4;border-radius:8px;background:#fbfcfe;padding:4px 10px}
.log-row{display:flex;gap:8px;align-items:flex-start;padding:4px 0;border-bottom:1px dashed #eef0f4}
.log-row:last-child{border-bottom:none}
.t{color:#9aa3b2;white-space:nowrap;font-variant-numeric:tabular-nums}
.cat{flex:none;min-width:62px;text-align:center;font-size:11px;line-height:20px;height:20px;padding:0 6px;border-radius:4px;background:#eef2ff;color:#2f54eb}
.lv{flex:none;min-width:34px;font-size:11px;line-height:20px;height:20px;text-align:center;border-radius:4px;padding:0 4px}
.lv-info .lv{background:#e8f7f0;color:#00875a}
.lv-warn .lv{background:#fff3e0;color:#b26a00}
.lv-error .lv{background:#fdecec;color:#d54941}
.lv-debug .lv{background:#f2f3f5;color:#7a8190}
.msg{flex:1;min-width:0;word-break:break-word;color:#2b3038}
.lv-error .msg{color:#b8322a}
.empty{color:#9aa3b2;font-size:12px;text-align:center;padding:20px}
.pager{display:flex;align-items:center;gap:8px;justify-content:center;margin-top:12px;flex-wrap:wrap}
.pager-info{font-size:12px;color:#7a8190}
</style>
