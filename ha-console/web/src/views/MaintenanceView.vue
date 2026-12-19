<script setup lang="ts">
import { computed, onMounted, onUnmounted, reactive, ref } from 'vue';
import { MessagePlugin } from 'tdesign-vue-next';
import { api } from '@/api/bridge';
import TablePager from '@/components/TablePager.vue';

const tab = ref('plans');
const loading = ref(false);
const busy = ref('');
const plans = ref<any[]>([]);
const history = ref<any[]>([]);
const dbOptions = ref<string[]>([]);
let timer: number | undefined;

// 客户端分页：两个 tab 各自独立
const planPage = ref(1);
const planPageSize = ref(50);
const pagedPlans = computed(() => plans.value.slice((planPage.value - 1) * planPageSize.value, planPage.value * planPageSize.value));
const histPage = ref(1);
const histPageSize = ref(50);
const pagedHistory = computed(() => history.value.slice((histPage.value - 1) * histPageSize.value, histPage.value * histPageSize.value));

const kindLabels: Record<string, string> = {
  backup_full: '数据备份',
  index: '索引维护',
  log: '日志维护',
  dbcc: '完整性检查',
  backup_verify: '备份校验',
  cleanup: '过期清理',
};
const kindOptions = Object.entries(kindLabels).map(([value, label]) => ({ value, label }));
const cols = [
  { colKey: 'name', title: '计划名称', ellipsis: true },
  { colKey: 'kind', title: '任务类型', ellipsis: true },
  { colKey: 'db', title: '数据库', ellipsis: true },
  { colKey: 'intervalMin', title: '执行周期', ellipsis: true },
  { colKey: 'enabled', title: '启用', ellipsis: true },
  { colKey: 'lastRunAt', title: '最近执行', ellipsis: true },
  { colKey: 'lastStatus', title: '结果', ellipsis: true },
  { colKey: 'op', title: '操作', width: 270 },
];
function fmtDuration(ms: number) {
  if (!ms) return '-';
  if (ms < 1000) return `${ms} ms`;
  return `${(ms / 1000).toFixed(1)} s`;
}
function formatPeriod(min: number) {
  const m = Number(min) || 0;
  if (m >= 1440 && m % 1440 === 0) return `${m / 1440} 天`;
  if (m % 60 === 0) return `${m / 60} 小时`;
  return `${m} 分钟`;
}
function statusLabel(s?: string) {
  if (s === 'success') return '成功';
  if (s === 'error') return '失败';
  if (s === 'disabled') return '已停用';
  return '空闲';
}
function statusTheme(s?: string) {
  if (s === 'success') return 'success';
  if (s === 'error') return 'danger';
  if (s === 'disabled') return 'default';
  return 'warning';
}

async function refresh(silent = false) {
  if (!silent) loading.value = true;
  try {
    const [p, h, c] = await Promise.all([api.maintList(), api.maintHistory(), api.backupCatalog()]);
    plans.value = p.plans ?? [];
    history.value = h.items ?? [];
    planPage.value = 1;
    histPage.value = 1;
    const set = new Set<string>();
    for (const s of c.sources ?? []) if (s?.db) set.add(s.db);
    for (const f of c.files ?? []) if (f?.db) set.add(f.db);
    dbOptions.value = [...set].sort();
  } catch (e) {
    if (!silent) MessagePlugin.error(e instanceof Error ? e.message : String(e));
  } finally { if (!silent) loading.value = false; }
}

// 后端以分钟存储周期；界面以分钟编辑，避免小时/天换算丢精度。
function intervalToForm(min: number) {
  return Math.max(1, Math.round(Number(min) || 1440));
}
function formToInterval() {
  return Math.max(1, Math.round(Number(form.period) || 1440));
}
const dbChoices = computed(() => {
  const set = new Set(dbOptions.value);
  if (form.db) set.add(form.db);
  return [...set].sort();
});

const showEdit = ref(false);
const form = reactive({
  id: '', name: '', kind: 'backup_full', enabled: true, db: 'test', port: 0,
  period: 1440, thresholdPct: 70, targetMb: 64, keepDays: 14,
});
function openEdit(p?: any) {
  const o = p?.options ?? {};
  form.id = p?.id ?? '';
  form.name = p?.name ?? '';
  form.kind = p?.kind ?? 'backup_full';
  form.enabled = p ? p.enabled !== false : true;
  form.db = p?.db ?? 'test';
  form.port = Number(p?.port) || 0;
  form.period = intervalToForm(p?.intervalMin ?? 1440);
  form.thresholdPct = o.thresholdPct ?? 70;
  form.targetMb = o.targetMb ?? 64;
  form.keepDays = o.keepDays ?? 14;
  showEdit.value = true;
}
function buildPayload() {
  const options: any = {};
  if (form.kind === 'log') { options.thresholdPct = form.thresholdPct; options.targetMb = form.targetMb; }
  if (form.kind === 'cleanup') { options.keepDays = form.keepDays; }
  return {
    id: form.id, name: form.name.trim(), kind: form.kind, enabled: form.enabled,
    port: form.port, db: form.db, intervalMin: formToInterval(), options,
    createdAt: '', lastRunAt: '', lastRunEpoch: 0, lastStatus: '', lastResult: '', lastDurationMs: 0,
  };
}
async function savePlan() {
  if (form.kind !== 'cleanup' && !form.db) { MessagePlugin.warning('请选择数据库'); return; }
  if (!form.period || form.period < 1) { MessagePlugin.warning('执行周期至少 1'); return; }
  if (formToInterval() > 30 * 24 * 60) { MessagePlugin.warning('执行周期最长 30 天'); return; }
  busy.value = 'save';
  try {
    const r = await api.maintSave(buildPayload());
    MessagePlugin.success(`已保存并同步维护计划：${r.plan?.name || form.name || kindLabels[form.kind]}`);
    showEdit.value = false;
    await refresh(true);
  } catch (e) { MessagePlugin.error(e instanceof Error ? e.message : String(e)); }
  finally { busy.value = ''; }
}
async function removePlan(p: any) {
  busy.value = `del:${p.id}`;
  try {
    await api.maintDelete(p.id);
    MessagePlugin.success('已删除');
    await refresh(true);
  } catch (e) { MessagePlugin.error(e instanceof Error ? e.message : String(e)); }
  finally { busy.value = ''; }
}
async function runNow(p: any) {
  busy.value = `run:${p.id}`;
  try {
    const r = await api.maintRun(p.id);
    const msg = `${r.ok ? '执行成功' : '执行失败'}（${fmtDuration(r.durationMs)}）：${r.message}`;
    if (r.ok) MessagePlugin.success(msg); else MessagePlugin.error(msg);
    await refresh(true);
  } catch (e) { MessagePlugin.error(e instanceof Error ? e.message : String(e)); }
  finally { busy.value = ''; }
}
function toggleEnable(p: any) {
  form.id = p.id; form.name = p.name; form.kind = p.kind; form.enabled = !(p.enabled !== false);
  form.db = p.db; form.port = Number(p.port) || 0; form.period = intervalToForm(p.intervalMin);
  const o = p.options ?? {};
  form.thresholdPct = o.thresholdPct ?? 70; form.targetMb = o.targetMb ?? 64; form.keepDays = o.keepDays ?? 14;
  void saveEnabled();
}
async function saveEnabled() {
  busy.value = `toggle:${form.id}`;
  try {
    await api.maintSave(buildPayload());
    MessagePlugin.success(form.enabled ? '已启用' : '已停用');
    await refresh(true);
  } catch (e) { MessagePlugin.error(e instanceof Error ? e.message : String(e)); }
  finally { busy.value = ''; }
}

onMounted(() => {
  void refresh();
  timer = window.setInterval(() => { void refresh(true); }, 8000);
});
onUnmounted(() => { if (timer) window.clearInterval(timer); });
</script>

<template>
  <div class="maint-page">
    <div class="card">
      <div class="card-head">
        <span class="card-title">维护计划</span>
        <span class="muted">计划只绑定集群与数据库，自动在当前主实例执行，从节点跳过；不主动切主、故障切换不跨节点续跑。</span>
        <div class="head-actions">
          <t-button size="small" variant="outline" :loading="loading" @click="refresh()">刷新</t-button>
          <t-button size="small" theme="primary" @click="openEdit()">新建维护计划</t-button>
        </div>
      </div>
      <t-tabs v-model="tab" class="fill-tabs">
        <t-tab-panel value="plans" label="维护计划">
          <div class="tab-pane-body">
            <div class="pane-scroll">
              <t-table :data="pagedPlans" row-key="id" :columns="cols" size="small" :loading="loading">
                <template #kind="{ row }"><t-tag size="small" variant="outline" theme="primary">{{ kindLabels[row.kind] || row.kind }}</t-tag></template>
                <template #intervalMin="{ row }">{{ formatPeriod(row.intervalMin) }}</template>
                <template #enabled="{ row }">
                  <t-tag size="small" variant="outline" :theme="row.enabled !== false ? 'success' : 'default'">{{ row.enabled !== false ? '启用' : '停用' }}</t-tag>
                </template>
                <template #lastRunAt="{ row }">{{ row.lastRunAt || '-' }}</template>
                <template #lastStatus="{ row }">
                  <t-tag size="small" variant="outline" :theme="statusTheme(row.lastStatus)" :title="row.lastResult || ''">{{ statusLabel(row.lastStatus) }}</t-tag>
                  <span v-if="row.lastDurationMs" class="muted" style="font-size:11px"> {{ fmtDuration(row.lastDurationMs) }}</span>
                </template>
                <template #op="{ row }">
                  <t-popconfirm content="立即在当前主节点执行该维护计划？" theme="warning" confirm-btn="执行" cancel-btn="取消" @confirm="runNow(row)">
                    <t-button size="small" variant="outline" theme="primary" :loading="busy === `run:${row.id}`">立即执行</t-button>
                  </t-popconfirm>
                  <t-button size="small" variant="outline" style="margin-left:6px" @click="openEdit(row)">编辑</t-button>
                  <t-button size="small" variant="outline" style="margin-left:6px" :loading="busy === `toggle:${row.id}`" @click="toggleEnable(row)">{{ row.enabled !== false ? '停用' : '启用' }}</t-button>
                  <t-popconfirm content="确认删除该维护计划？" theme="danger" confirm-btn="删除" cancel-btn="取消" @confirm="removePlan(row)">
                    <t-button size="small" variant="outline" theme="danger" style="margin-left:6px" :loading="busy === `del:${row.id}`">删除</t-button>
                  </t-popconfirm>
                </template>
                <template #empty><div class="empty">暂无维护计划，点击「新建维护计划」创建数据备份、索引维护、日志维护、DBCC、备份校验或清理任务。</div></template>
              </t-table>
            </div>
            <TablePager v-model:page="planPage" v-model:page-size="planPageSize" :total="plans.length" />
          </div>
        </t-tab-panel>
        <t-tab-panel value="history" label="执行记录">
          <div class="tab-pane-body">
            <div class="pane-scroll">
              <table class="hist-table">
                <thead>
                  <tr><th>开始时间</th><th>计划</th><th>类型</th><th>数据库</th><th>触发</th><th>耗时</th><th>结果</th><th>消息</th></tr>
                </thead>
                <tbody>
                  <tr v-for="h in pagedHistory" :key="h.id">
                    <td>{{ h.startedAt }}</td>
                    <td>{{ h.planName }}</td>
                    <td>{{ kindLabels[h.kind] || h.kind }}</td>
                    <td>{{ h.db || '-' }}</td>
                    <td>{{ h.trigger === 'manual' ? '手动' : '定时' }}</td>
                    <td>{{ fmtDuration(h.durationMs) }}</td>
                    <td :style="{ color: h.ok ? '#00875a' : '#d54941' }">{{ h.ok ? '成功' : '失败' }}</td>
                    <td class="msg-cell" :title="h.message">{{ h.message }}</td>
                  </tr>
                  <tr v-if="!history.length"><td colspan="8" class="empty">暂无执行记录</td></tr>
                </tbody>
              </table>
            </div>
            <TablePager v-model:page="histPage" v-model:page-size="histPageSize" :total="history.length" />
          </div>
        </t-tab-panel>
      </t-tabs>
    </div>

    <t-dialog v-model:visible="showEdit" :header="form.id ? '编辑维护计划' : '新建维护计划'" width="520px" :footer="false">
      <div style="display:flex;flex-direction:column;gap:10px;padding:6px 0">
        <div class="grid2">
          <div>计划名称<t-input v-model="form.name" placeholder="留空自动生成" style="width:100%;margin-top:4px" /></div>
          <div>任务类型
            <t-select v-model="form.kind" :options="kindOptions" placeholder="选择任务类型" style="width:100%;margin-top:4px" />
          </div>
          <div>数据库
            <t-select v-model="form.db" :options="dbChoices.map((d) => ({ label: d, value: d }))" :disabled="form.kind === 'cleanup'" :placeholder="dbChoices.length ? '选择数据库' : '暂无可用数据库'" style="width:100%;margin-top:4px" />
          </div>
          <div>执行周期
            <t-input-number v-model="form.period" :min="1" :max="43200" suffix="分钟" style="width:100%;margin-top:4px" />
          </div>
          <div>启用
            <div style="margin-top:8px"><label><input v-model="form.enabled" type="checkbox" /> 启用该维护计划</label></div>
          </div>
        </div>
        <template v-if="form.kind === 'log'">
          <div class="grid2">
            <div>日志使用率阈值（%）<t-input v-model.number="form.thresholdPct" type="number" style="margin-top:4px" /></div>
            <div>收缩目标大小（MB）<t-input v-model.number="form.targetMb" type="number" style="margin-top:4px" /></div>
          </div>
        </template>
        <template v-if="form.kind === 'cleanup'">
          <div>保留天数<t-input v-model.number="form.keepDays" type="number" style="margin-top:4px" /></div>
        </template>
        <div class="hint">
          {{ form.kind === 'backup_full' ? '数据备份：使用 COPY_ONLY + CHECKSUM 做完整备份到独立目录，不影响同步日志链。' :
             form.kind === 'index' ? '只读查询碎片率：10%~30% REORGANIZE，≥30% REBUILD（MAXDOP=2）并更新统计信息。' :
             form.kind === 'log' ? '检查事务日志使用率；仅检测到最近同步日志备份时执行 CHECKPOINT + SHRINKFILE，并轮转错误日志。' :
             form.kind === 'dbcc' ? '对目标库执行 DBCC CHECKDB PHYSICAL_ONLY。' :
             form.kind === 'backup_verify' ? '对当前可用完整备份及日志链执行 RESTORE VERIFYONLY WITH CHECKSUM。' :
             '清理过期手工备份；最后一次完整备份及其后的全部日志备份永远保留，不会被清理。' }}
        </div>
        <div style="display:flex;justify-content:flex-end;gap:8px">
          <t-button variant="outline" :disabled="busy==='save'" @click="showEdit = false">取消</t-button>
          <t-button theme="primary" :loading="busy==='save'" @click="savePlan">保存并同步</t-button>
        </div>
      </div>
    </t-dialog>
  </div>
</template>
<style scoped>
.maint-page{height:100%;display:flex;flex-direction:column}
.maint-page>.card{flex:1;min-height:0;display:flex;flex-direction:column;overflow:hidden}
.card-head{display:flex;align-items:center;gap:10px;flex-wrap:wrap}
.head-actions{margin-left:auto;display:flex;gap:8px}
.card-title{font-size:15px;font-weight:600}
.muted{font-size:12.5px;color:#8a94a6}
.empty{color:#9aa3b2;font-size:12px;text-align:center;padding:20px}
.hint{font-size:12px;color:#5c6675;background:#f7f9fc;border:1px solid #e8ecf3;border-radius:6px;padding:8px 10px;line-height:1.65;margin-top:10px}
.grid2{display:grid;grid-template-columns:1fr 1fr;gap:10px 14px;width:100%;box-sizing:border-box}
.grid2>div{min-width:0;box-sizing:border-box}
.grid2 :deep(.t-select),.grid2 :deep(.t-input),.grid2 :deep(.t-input-number){width:100%!important;min-width:0;box-sizing:border-box}
:deep(.t-dialog__body){overflow-x:hidden}
.fill-tabs{display:flex;flex-direction:column;flex:1;min-height:0}
:deep(.t-tabs__content){flex:1;min-height:0}
:deep(.t-tab-panel){height:100%}
.tab-pane-body{height:100%;display:flex;flex-direction:column;min-height:0}
.pane-scroll{flex:1;min-height:0;overflow:auto;margin-top:8px}
:deep(.t-table){font-size:12px}
.hist-table{border-collapse:collapse;width:100%;font-size:12px}
.hist-table th,.hist-table td{border-bottom:1px solid #eef0f4;padding:6px 8px;text-align:left;white-space:nowrap;overflow:hidden;text-overflow:ellipsis;max-width:220px}
.hist-table th{color:#7a8190;font-weight:500}
.msg-cell{max-width:360px}
</style>
