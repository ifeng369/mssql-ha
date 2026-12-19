<script setup lang="ts">
import { computed, onMounted, onUnmounted, reactive, ref } from 'vue';
import { MessagePlugin } from 'tdesign-vue-next';
import { api, isNative } from '@/api/bridge';
import { state } from '@/stores/app';
import TablePager from '@/components/TablePager.vue';
import type { BackupFile } from '@/types';

const tab = ref('files');
const busy = ref('');
const loading = ref(false);
const files = ref<BackupFile[]>([]);
const sources = ref<any[]>([]);
const history = ref<any[]>([]);
const rows = computed(() => {
  const seen = new Set<string>();
  const out: Array<BackupFile & { _key: string }> = [];
  for (const f of files.value) {
    // 同名备份可能属于不同实例/库/链，必须按完整身份去重
    const key = [f.port ?? 0, f.db || '', f.name, (f as any).chainId || '', (f as any).source || ''].join('|');
    if (seen.has(key)) continue;
    seen.add(key);
    out.push({ ...f, _key: key });
  }
  return out;
});

// 客户端分页：两个 tab 各自独立
const filePage = ref(1);
const filePageSize = ref(50);
const pagedRows = computed(() => rows.value.slice((filePage.value - 1) * filePageSize.value, filePage.value * filePageSize.value));
const histPage = ref(1);
const histPageSize = ref(50);
const pagedHistory = computed(() => history.value.slice((histPage.value - 1) * histPageSize.value, histPage.value * histPageSize.value));

const cols = [
  { colKey: 'name', title: '文件名', ellipsis: true },
  { colKey: 'db', title: '数据库', ellipsis: true, width: 100 },
  { colKey: 'mtime', title: '备份时间', ellipsis: true },
  { colKey: 'kind', title: '类型', ellipsis: true },
  { colKey: 'size', title: '大小', ellipsis: true, width: 90 },
  { colKey: 'sha256', title: 'SHA256', ellipsis: true },
  { colKey: 'op', title: '操作', width: 80 },
];

function fmtSize(n: number) {
  if (n >= 1024 * 1024 * 1024) return `${(n / 1024 / 1024 / 1024).toFixed(2)}GB`;
  if (n >= 1024 * 1024) return `${(n / 1024 / 1024).toFixed(1)}MB`;
  if (n >= 1024) return `${(n / 1024).toFixed(1)}KB`;
  return `${n || 0}B`;
}
function nowStamp(): string {
  const d = new Date();
  const p = (x: number) => String(x).padStart(2, '0');
  return `${d.getFullYear()}${p(d.getMonth() + 1)}${p(d.getDate())}_${p(d.getHours())}${p(d.getMinutes())}`;
}


async function refresh(silent = false) {
  if (!silent) loading.value = true;
  try {
    const r = await api.backupCatalog();
    files.value = r.files ?? [];
    sources.value = r.sources ?? [];
    state.files = files.value;
    filePage.value = 1;
  } catch (e) {
    if (!silent) MessagePlugin.error(e instanceof Error ? e.message : String(e));
  } finally { if (!silent) loading.value = false; }
}
async function loadHistory() {
  try {
    history.value = (await api.restoreHistory()).items ?? [];
    histPage.value = 1;
  } catch { history.value = []; }
}

// 立即备份
const showBackup = ref(false);
const backupForm = reactive({ port: 1433, db: 'test' });
const backupDbOptions = computed(() => {
  const seen = new Set<string>();
  for (const s of sources.value) if (s?.db) seen.add(String(s.db));
  return [...seen].sort().map((db) => ({ label: db, value: db }));
});
function backupPortFor(db: string) {
  const s = sources.value.find((x) => x.db === db && x.ready) || sources.value.find((x) => x.db === db);
  return s?.port || backupForm.port || 1433;
}
function openBackup(port?: number, db?: string) {
  const pick = sources.value.find((s) => s.ready) || sources.value[0];
  backupForm.db = db || pick?.db || '';
  backupForm.port = port || pick?.port || 1433;
  showBackup.value = true;
}
async function doBackup() {
  if (!backupForm.db.trim()) { MessagePlugin.warning('请选择数据库'); return; }
  busy.value = 'backup';
  try {
    const r = await api.backupRun(backupPortFor(backupForm.db.trim()), backupForm.db.trim(), 'FULL');
    MessagePlugin.success(`完整备份完成：${r.file?.name || ''}`);
    showBackup.value = false;
    await refresh(true);
  } catch (e) { MessagePlugin.error(e instanceof Error ? e.message : String(e)); }
  finally { busy.value = ''; }
}
async function cleanup() {
  busy.value = 'cleanup';
  try {
    const r = await api.backupCleanup(14);
    MessagePlugin.success(r.removed?.length ? `已清理 ${r.removed.length} 个过期手工备份` : '没有需要清理的过期手工备份');
    await refresh(true);
  } catch (e) { MessagePlugin.error(e instanceof Error ? e.message : String(e)); }
  finally { busy.value = ''; }
}

// 恢复向导
const showRestore = ref(false);
const plan = ref<any>(null);
const planning = ref(false);
const restoring = ref(false);
const result = ref<any>(null);
const form = reactive({ db: '', port: 0 as number, targetTime: '', newName: '' });
const restoreLo = ref<number | null>(null);
const restoreHi = ref<number | null>(null);
function restoreTimeMs(s: string) {
  const t = new Date((s || '').replace(' ', 'T')).getTime();
  return Number.isNaN(t) ? null : t;
}
function asDate(v: any): Date | null {
  const d = v instanceof Date ? v : new Date(v);
  return Number.isNaN(d.getTime()) ? null : d;
}
function dayStart(ms: number) {
  const d = new Date(ms);
  d.setHours(0, 0, 0, 0);
  return d.getTime();
}
function disableRestoreDate(v: any) {
  const d = asDate(v);
  if (!d) return false;
  const t = d.getTime();
  if (restoreLo.value == null && restoreHi.value == null) return false;
  const day = dayStart(t);
  if (restoreLo.value != null && day < dayStart(restoreLo.value)) return true;
  if (restoreHi.value != null && day > dayStart(restoreHi.value)) return true;
  return false;
}
function disableRestoreTime(v: any) {
  const d = asDate(v);
  if (!d) return {};
  const selDay = dayStart(d.getTime());
  const out: { hour?: number[]; minute?: number[]; second?: number[] } = {};
  const addRange = (arr: number[] | undefined, from: number, to: number) => {
    const res = arr ?? [];
    for (let i = from; i <= to; i++) if (!res.includes(i)) res.push(i);
    return res;
  };
  if (restoreLo.value != null) {
    const loDay = dayStart(restoreLo.value);
    if (selDay < loDay) return { hour: Array.from({ length: 24 }, (_, i) => i), minute: Array.from({ length: 60 }, (_, i) => i), second: Array.from({ length: 60 }, (_, i) => i) };
    if (selDay === loDay) {
      const lo = new Date(restoreLo.value);
      // 仅当所选分钟粒度值确实落在边界分钟时才细分禁用秒；避免误禁用整分钟
      const sameMinute = d.getHours() === lo.getHours() && d.getMinutes() === lo.getMinutes();
      out.hour = addRange(out.hour, 0, lo.getHours() - 1);
      if (sameMinute) {
        out.minute = addRange(out.minute, 0, lo.getMinutes() - 1);
        out.second = addRange(out.second, 0, lo.getSeconds() - 1);
      }
    }
  }
  if (restoreHi.value != null) {
    const hiDay = dayStart(restoreHi.value);
    if (selDay > hiDay) return { hour: Array.from({ length: 24 }, (_, i) => i), minute: Array.from({ length: 60 }, (_, i) => i), second: Array.from({ length: 60 }, (_, i) => i) };
    if (selDay === hiDay) {
      const hi = new Date(restoreHi.value);
      const sameMinute = d.getHours() === hi.getHours() && d.getMinutes() === hi.getMinutes();
      out.hour = addRange(out.hour, hi.getHours() + 1, 23);
      if (sameMinute) {
        out.minute = addRange(out.minute, hi.getMinutes() + 1, 59);
        out.second = addRange(out.second, hi.getSeconds() + 1, 59);
      }
    }
  }
  return out;
}
const restoreConfirmText = computed(() =>
  `将把数据库 ${form.db} 恢复到新数据库 ${form.newName.trim()}（目标时间 ${plan.value?.targetTime || ''}）。不会覆盖或修改原数据库，是否继续？`);

function openRestore(src?: any) {
  const pick = src || sources.value.find((s) => s.ready) || sources.value[0];
  if (!pick) { MessagePlugin.warning('当前节点没有可用的同步备份源'); return; }
  result.value = null;
  plan.value = null;
  form.db = pick.db;
  form.port = pick.port;
  form.targetTime = pick.latest || '';
  form.newName = `${pick.db}_pitr_${nowStamp()}`;
  restoreLo.value = restoreTimeMs(pick.earliest || '');
  restoreHi.value = restoreTimeMs(pick.latest || '');
  showRestore.value = true;
  void loadPlan();
}
async function loadPlan() {
  if (!form.db) return;
  planning.value = true;
  try {
    const t = form.targetTime.replace('T', ' ');
    const p = await api.restoreChainPlan(form.db, form.port || undefined, t || undefined);
    plan.value = p;
    const lo = typeof p?.earliestEpoch === 'number' ? p.earliestEpoch * 1000 : restoreTimeMs(p?.earliest || '');
    const hi = typeof p?.latestEpoch === 'number' ? p.latestEpoch * 1000 : restoreTimeMs(p?.latest || '');
    if (lo != null) restoreLo.value = lo;
    if (hi != null) restoreHi.value = hi;
  } catch (e) {
    plan.value = null;
    MessagePlugin.error(e instanceof Error ? e.message : String(e));
  } finally { planning.value = false; }
}
async function doRestore() {
  if (!form.newName.trim()) { MessagePlugin.warning('请输入新数据库名'); return; }
  if (!plan.value?.ready) { MessagePlugin.warning('当前没有可用的恢复链'); return; }
  restoring.value = true;
  result.value = null;
  try {
    const r = await api.restoreNewDatabase(form.db, form.newName.trim(), form.port, form.targetTime.replace('T', ' '));
    result.value = r;
    MessagePlugin.success(`已恢复到新库 ${r.newDb}，耗时 ${r.durationMs} ms`);
    await loadHistory();
  } catch (e) { MessagePlugin.error(e instanceof Error ? e.message : String(e)); }
  finally { restoring.value = false; }
}

function b64DecodedLen(s: string) {
  if (!s) return 0;
  let pad = 0;
  if (s.endsWith('==')) pad = 2;
  else if (s.endsWith('=')) pad = 1;
  return Math.max(0, Math.floor((s.length * 3) / 4) - pad);
}

async function download(row: BackupFile) {
  busy.value = `dl:${row.name}`;
  let saveId: number | null = null;
  try {
    const chunks: Uint8Array[] = [];
    let offset = 0;
    let name = row.name;
    for (;;) {
      const r = await api.download(row.name, row.db, row.port, offset, 1 << 20);
      name = r.name || name;
      const b64 = r.base64 || '';
      if (isNative) {
        if (saveId == null) saveId = (await api.downloadSaveStart(name)).id;
        if (b64) await api.downloadSaveChunk(saveId, b64);
      } else {
        const bin = atob(b64);
        const bytes = new Uint8Array(bin.length);
        for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
        if (bytes.length) chunks.push(bytes);
      }
      const len = b64DecodedLen(b64);
      if (r.eof === false && len === 0) throw new Error('备份下载返回空分片，已停止以避免生成损坏文件');
      if (typeof r.total === 'number' && r.total > 0 && offset + len > r.total) throw new Error('备份下载分片长度异常');
      offset += len;
      // 旧版 Agent 一次返回整文件且不带 eof；只有新版明确返回 eof=false 才继续分片
      if (r.eof !== false) break;
      if (typeof r.total === 'number' && r.total > 0 && len === 0 && offset >= r.total) break;
      if (typeof r.total === 'number' && r.total > 0 && offset >= r.total) break;
    }
    if (isNative) {
      if (saveId == null) saveId = (await api.downloadSaveStart(name)).id;
      const path = await api.downloadSaveFinish(saveId, true);
      saveId = null;
      MessagePlugin.success(`已保存到 ${path}`);
    } else {
      const url = URL.createObjectURL(new Blob(chunks as BlobPart[], { type: 'application/octet-stream' }));
      const a = document.createElement('a');
      a.href = url;
      a.download = name;
      document.body.appendChild(a);
      a.click();
      a.remove();
      URL.revokeObjectURL(url);
      MessagePlugin.success(`已下载 ${name}`);
    }
  } catch (e) {
    if (saveId != null) { try { await api.downloadSaveFinish(saveId, false); } catch { /* 忽略清理失败 */ } }
    MessagePlugin.error(e instanceof Error ? e.message : String(e));
  } finally { busy.value = ''; }
}
onMounted(() => { void refresh(); void loadHistory(); });
onUnmounted(() => { void api.downloadCancelAll().catch(() => {}); });
</script>

<template>
  <div class="backup-page">
    <div class="card">
      <div class="card-head">
        <span class="card-title">备份文件</span>
        <span class="muted">当前节点可恢复源 {{ sources.filter((s) => s.ready).length }} 个 / 共 {{ sources.length }} 个</span>
        <div class="head-actions">
          <t-button size="small" variant="outline" :loading="loading" @click="refresh()">刷新</t-button>
          <t-button size="small" variant="outline" :loading="busy==='cleanup'" @click="cleanup">清理过期手工备份</t-button>
          <t-button size="small" variant="outline" @click="openBackup()">立即完整备份</t-button>
          <t-button size="small" theme="primary" :disabled="!sources.some((s) => s.ready)" @click="openRestore()">恢复到新库</t-button>
        </div>
      </div>
      <t-tabs v-model="tab" class="fill-tabs">
        <t-tab-panel value="files" label="备份文件">
          <div class="tab-pane-body">
            <div class="pane-scroll">
              <t-table :data="pagedRows" :columns="cols" row-key="_key" size="small" :loading="loading">
                <template #db="{ row }">{{ row.db || '-' }}</template>
                <template #mtime="{ row }">{{ row.mtime || '-' }}</template>
                <template #kind="{ row }">
                  <t-tag size="small" variant="outline" :theme="row.kind==='FULL' ? 'primary' : 'default'">{{ row.kind === 'LOG' ? 'Log' : row.kind === 'FULL' ? 'Full' : row.kind }}</t-tag>
                  <t-tag v-if="row.protected" size="small" variant="outline" theme="success" style="margin-left:4px">受保护</t-tag>
                  <t-tag v-if="row.source==='manual'" size="small" variant="outline" theme="warning" style="margin-left:4px">手工</t-tag>
                </template>
                <template #size="{ row }">{{ fmtSize(row.size) }}</template>
                <template #sha256="{ row }">{{ String(row.sha256 || '').slice(0, 12) }}…</template>
                <template #op="{ row }">
                  <t-button size="small" variant="outline" :loading="busy===`dl:${row.name}`" @click="download(row)">下载</t-button>
                </template>
              </t-table>
              <div v-if="!files.length" class="empty">暂无备份文件</div>
            </div>
            <TablePager v-model:page="filePage" v-model:page-size="filePageSize" :total="rows.length" />
          </div>
        </t-tab-panel>
        <t-tab-panel value="history" label="恢复记录">
          <div class="tab-pane-body">
            <div class="pane-scroll">
              <table class="hist-table">
                <thead>
                  <tr><th>完成时间</th><th>源库</th><th>新库</th><th>端口</th><th>目标时间</th><th>日志数</th><th>耗时(ms)</th><th>结果</th></tr>
                </thead>
                <tbody>
                  <tr v-for="h in pagedHistory" :key="h.id">
                    <td>{{ h.finishedAt }}</td>
                    <td>{{ h.db }}</td>
                    <td>{{ h.newName }}</td>
                    <td>{{ h.port }}</td>
                    <td>{{ h.targetTime }}</td>
                    <td>{{ h.logCount }}</td>
                    <td>{{ h.durationMs }}</td>
                    <td :style="{ color: h.ok ? '#00875a' : '#d54941' }">{{ h.ok ? '成功' : ('失败：' + (h.error || '')) }}</td>
                  </tr>
                  <tr v-if="!history.length"><td colspan="8" class="empty">暂无恢复记录</td></tr>
                </tbody>
              </table>
            </div>
            <TablePager v-model:page="histPage" v-model:page-size="histPageSize" :total="history.length" />
          </div>
        </t-tab-panel>
      </t-tabs>
    </div>

    <t-dialog v-model:visible="showBackup" header="立即完整备份" width="420px" :footer="false">
      <div style="display:flex;flex-direction:column;gap:12px;padding:6px 0">
        <div>数据库<t-select v-model="backupForm.db" :options="backupDbOptions" filterable placeholder="选择数据库" style="margin-top:4px" /></div>
        <div class="muted">使用 COPY_ONLY、CHECKSUM 写入独立备份目录，不影响日志传送链。</div>
        <div style="display:flex;justify-content:flex-end;gap:8px">
          <t-button variant="outline" :disabled="busy==='backup'" @click="showBackup = false">取消</t-button>
          <t-button theme="primary" :loading="busy==='backup'" @click="doBackup">开始备份</t-button>
        </div>
      </div>
    </t-dialog>

    <t-dialog v-model:visible="showRestore" header="恢复到新数据库（时间点恢复）" width="620px" :footer="false">
      <div style="display:flex;flex-direction:column;gap:10px;padding:6px 0">
        <div class="hint">只恢复到新库，不会覆盖或修改原数据库，也不会停止日志同步。仅拉取选中完整备份及其后的日志链。</div>
        <div class="grid2">
          <div>源数据库<t-input v-model="form.db" disabled style="margin-top:4px" /></div>
          <div>目标实例端口<t-input v-model.number="form.port" disabled style="margin-top:4px" /></div>
          <div>目标时间
            <t-date-picker v-model="form.targetTime" enable-time-picker value-type="YYYY-MM-DD HH:mm:ss" format="YYYY-MM-DD HH:mm:ss" placeholder="选择目标时间" style="width:100%;margin-top:4px" :disable-date="disableRestoreDate" :disable-time="disableRestoreTime" @change="loadPlan" />
          </div>
          <div>新数据库名<t-input v-model="form.newName" placeholder="例如 test_pitr_20261216_1030" style="margin-top:4px" /></div>
        </div>
        <div v-if="planning" class="muted">正在计算可用恢复链…</div>
        <div v-if="plan" class="plan-box">
          <div v-if="!plan.ready" style="color:#d54941">{{ plan.reason || '当前没有可用恢复链' }}</div>
          <template v-else>
            <div class="plan-line"><b>备份日志：</b>{{ plan.logCount }} / {{ plan.totalLogs }} 条；最后恢复到 {{ plan.actualTime }}</div>
          </template>
        </div>
        <div v-if="result" class="result-box">
          <div><b>恢复成功：</b>{{ result.newDb }}（实例端口 {{ result.port }}）</div>
          <div>目标时间：{{ result.targetTime }}；实际恢复到：{{ result.actualTime }}；日志 {{ result.logCount }} 条；耗时 {{ result.durationMs }} ms</div>
        </div>
        <div style="display:flex;justify-content:flex-end;gap:8px">
          <t-button variant="outline" :disabled="restoring" @click="showRestore = false">关闭</t-button>
          <t-button variant="outline" :disabled="planning || restoring" @click="loadPlan">重新计算链</t-button>
          <t-popconfirm :content="restoreConfirmText" theme="warning" confirm-btn="继续恢复" cancel-btn="取消" @confirm="doRestore">
            <t-button theme="primary" :loading="restoring" :disabled="!plan?.ready || planning">恢复到新库</t-button>
          </t-popconfirm>
        </div>
      </div>
    </t-dialog>
  </div>
</template>
<style scoped>
.backup-page{height:100%;display:flex;flex-direction:column}
.backup-page>.card{flex:1;min-height:0;display:flex;flex-direction:column;overflow:hidden}
.card-head{display:flex;align-items:center;gap:10px;flex-wrap:wrap}
.head-actions{margin-left:auto;display:flex;gap:8px}
.card-title{font-size:15px;font-weight:600}
.muted{font-size:12.5px;color:#8a94a6}
.empty{color:#9aa3b2;font-size:12px;text-align:center;padding:20px}
.hint{font-size:12.5px;color:#5c6675;background:#f4f7ff;border:1px solid #e2e9ff;border-radius:6px;padding:8px 10px;line-height:1.6}
.grid2{display:grid;grid-template-columns:1fr 1fr;gap:10px 14px}
.time-input{width:100%;height:32px;border:1px solid #d5d9e2;border-radius:5px;padding:0 8px;font-size:12.5px;margin-top:4px;box-sizing:border-box}
.plan-box{font-size:12.5px;line-height:1.75;background:#fbfcfe;border:1px solid #e8ecf3;border-radius:6px;padding:8px 10px}
.plan-line{word-break:break-all}
.result-box{font-size:12.5px;line-height:1.7;color:#00875a;background:#eefaf4;border:1px solid #cdeedd;border-radius:6px;padding:8px 10px}
.fill-tabs{display:flex;flex-direction:column;flex:1;min-height:0}
:deep(.t-tabs__content){flex:1;min-height:0}
:deep(.t-tab-panel){height:100%}
.tab-pane-body{height:100%;display:flex;flex-direction:column;min-height:0}
.pane-scroll{flex:1;min-height:0;overflow:auto;margin-top:8px}
:deep(.t-table){font-size:12px}
.hist-table{border-collapse:collapse;width:100%;font-size:12px}
.hist-table th,.hist-table td{border-bottom:1px solid #eef0f4;padding:6px 8px;text-align:left;white-space:nowrap;overflow:hidden;text-overflow:ellipsis;max-width:220px}
.hist-table th{color:#7a8190;font-weight:500}
</style>
