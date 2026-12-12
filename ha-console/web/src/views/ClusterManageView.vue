<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref } from 'vue';
import { MessagePlugin } from 'tdesign-vue-next';
import { api } from '@/api/bridge';
import { navigate, state } from '@/stores/app';
import type { HaNode } from '@/types';

const busy = ref(false);
// 创建集群
const showCreate = ref(false);
const formName = ref('');
const formPass = ref('');
// 加入节点
const showJoin = ref(false);
const joinTarget = ref('');
const joinCode = ref('');
// 本机配对码
const expiresAt = ref(0);
const now = ref(Date.now());
let timer: number | undefined;

const countdown = computed(() => {
  if (!expiresAt.value) return '';
  const s = Math.max(0, Math.round((expiresAt.value - now.value) / 1000));
  return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, '0')}`;
});
const title = computed(() => state.cluster?.clusterName || state.selectedName || state.cluster?.clusterId || '未命名集群');
const nodeCount = computed(() => state.cluster?.nodes.length ?? 0);

function tick() { now.value = Date.now(); }
if (!timer) timer = window.setInterval(tick, 1000);
onUnmounted(() => { if (timer) window.clearInterval(timer); });

function health(n: HaNode): 'online' | 'offline' | 'undeployed' {
  if (!n.online) return 'offline';
  if (!n.mssqlDeployed) return 'undeployed';
  return 'online';
}
const healthText = { online: '在线', offline: '离线', undeployed: '未部署' } as const;
const healthTheme = { online: 'success', offline: 'danger', undeployed: 'warning' } as const;

const nodeCols = [
  { colKey: 'hostname', title: '主机' },
  { colKey: 'ip', title: 'IP' },
  { colKey: 'os', title: '系统' },
  { colKey: 'mssqlVersion', title: 'MSSQL版本' },
  { colKey: 'role', title: '角色' },
  { colKey: 'lagSec', title: '延迟(s)' },
  { colKey: 'health', title: '状态' },
  { colKey: 'op', title: '操作' },
];

async function refresh() {
  try {
    state.cluster = await api.status();
  } catch { /* 保持旧状态 */ }
}

function openCreate() { formName.value = state.cluster?.clusterName || ''; formPass.value = ''; showCreate.value = true; }
async function doCreate() {
  if (!formName.value.trim()) { MessagePlugin.warning('请输入集群名称'); return; }
  if (formPass.value.length < 4) { MessagePlugin.warning('密码至少4位'); return; }
  busy.value = true;
  try {
    state.cluster = await api.create(formName.value.trim(), formPass.value);
    sessionStorage.setItem(`mssqlha-authed-${state.selectedIp}`, '1');
    showCreate.value = false;
    MessagePlugin.success(`集群「${formName.value.trim()}」已创建，配置将同步给后续加入的节点`);
  } catch (e) {
    MessagePlugin.error(e instanceof Error ? e.message : String(e));
  } finally { busy.value = false; }
}

async function openJoin() {
  joinTarget.value = '';
  joinCode.value = '';
  showJoin.value = true;
  await Promise.all([refreshCode(true), discover()]);
}
async function refreshCode(silent = false) {
  try {
    const r = await api.pairCode();
    state.pairCode = r.code;
    expiresAt.value = Date.now() + (r.expiresIn || 300) * 1000;
    if (!silent) MessagePlugin.success(`本机配对码：${r.code}（5分钟有效，一次一废）`);
  } catch (e) {
    if (!silent) MessagePlugin.error(e instanceof Error ? e.message : String(e));
  }
}
async function discover() {
  try {
    state.discovered = await api.discover();
    if (!state.discovered.length) MessagePlugin.info('未发现节点，可手动输入 IP 加入');
  } catch (e) { MessagePlugin.error(e instanceof Error ? e.message : String(e)); }
}
function pickTarget(ip: string) { joinTarget.value = ip; joinCode.value = ''; }
async function doJoin() {
  if (!joinTarget.value.trim()) { MessagePlugin.warning('请输入节点IP或点选自发现的客户端'); return; }
  if (joinCode.value.trim().length !== 6) { MessagePlugin.warning('请输入6位验证码'); return; }
  busy.value = true;
  try {
    state.cluster = await api.join(joinTarget.value.trim(), joinCode.value.trim());
    sessionStorage.setItem(`mssqlha-authed-${state.selectedIp}`, '1');
    showJoin.value = false;
    joinCode.value = '';
    MessagePlugin.success(`已加入集群，配置已同步，当前 ${state.cluster.nodes.length} 台`);
  } catch (e) {
    MessagePlugin.error(e instanceof Error ? e.message : String(e));
  } finally { busy.value = false; }
}

async function deployNode(id: string) {
  busy.value = true;
  try {
    state.cluster = await api.deployNode(id);
    MessagePlugin.info('已下发 MSSQL 安装，等待节点完成…');
    const t0 = Date.now();
    while (Date.now() - t0 < 60000) {
      await new Promise((r) => setTimeout(r, 2000));
      await refresh();
      if (state.cluster?.nodes.find((n) => n.id === id)?.mssqlDeployed) {
        MessagePlugin.success('节点 MSSQL 已部署');
        return;
      }
    }
    MessagePlugin.warning('节点尚未上报完成，可稍后刷新查看');
  } catch (e) {
    MessagePlugin.error(e instanceof Error ? e.message : String(e));
  } finally { busy.value = false; }
}

async function failover(id: string) {
  try { state.cluster = await api.failover(id); MessagePlugin.success('已切换主节点'); }
  catch (e) { MessagePlugin.error(e instanceof Error ? e.message : String(e)); }
}

onMounted(() => {
  // 未经入口选集群直接进本页时打回 gate
  if (!state.selectedIp || sessionStorage.getItem(`mssqlha-authed-${state.selectedIp}`) !== '1') {
    navigate('select');
    return;
  }
  void refresh();
});
</script>

<template>
  <section style="display:flex;flex-direction:column;gap:14px">
    <div class="card">
        <div style="display:flex;align-items:center;justify-content:space-between">
          <div>
            <span class="card-title">{{ title }}</span>
            <span style="font-size:12.5px;color:#888;margin-left:10px">
              {{ state.cluster?.phase }} / term {{ state.cluster?.term }} · 读写VIP {{ state.cluster?.vipRw }} · 只读VIP {{ state.cluster?.vipRo }} · 管理目标 {{ state.selectedIp || '本机' }}
            </span>
          </div>
          <div style="display:flex;gap:8px">
            <t-button theme="primary" variant="outline" @click="openCreate">创建集群</t-button>
            <t-button theme="primary" @click="openJoin">加入节点</t-button>
            <t-button variant="outline" @click="navigate('select')">切换集群</t-button>
          </div>
        </div>
      </div>

      <div class="card">
        <div class="card-title">集群节点（{{ nodeCount }} 台）</div>
        <t-table :data="state.cluster?.nodes ?? []" :columns="nodeCols" row-key="id" size="small" style="margin-top:10px">
          <template #ip="{ row }"><b>{{ row.ip }}</b></template>
          <template #mssqlVersion="{ row }">{{ row.mssqlVersion || '—' }}</template>
          <template #role="{ row }"><t-tag size="small" :theme="row.role==='primary'?'primary':'default'">{{ row.role }}</t-tag></template>
          <template #health="{ row }">
            <t-tag size="small" :theme="healthTheme[health(row)]">{{ healthText[health(row)] }}</t-tag>
          </template>
          <template #op="{ row }">
            <t-button v-if="!row.mssqlDeployed && row.online" size="small" variant="text" theme="primary" :loading="busy" @click="deployNode(row.id)">部署</t-button>
            <t-button v-if="row.role!=='primary' && row.mssqlDeployed && state.cluster?.phase==='operational'" size="small" variant="outline" @click="failover(row.id)">切换为主</t-button>
          </template>
        </t-table>
      </div>

    <!-- 创建集群弹窗 -->
    <t-dialog v-model:visible="showCreate" header="创建集群" :on-confirm="doCreate" confirm-btn="保存集群配置">
      <div style="display:flex;flex-direction:column;gap:12px;padding:6px 0">
        <div>集群名称<t-input v-model="formName" placeholder="如 生产集群" style="margin-top:4px" /></div>
        <div>集群密码<t-input v-model="formPass" type="password" placeholder="至少4位，后续加入节点/控制台进入需验证" style="margin-top:4px" /></div>
        <div style="font-size:12.5px;color:#888">提交后保存到本机，后续加入的其他节点自动同步该配置。</div>
      </div>
    </t-dialog>

    <!-- 加入节点弹窗 -->
    <t-dialog v-model:visible="showJoin" header="加入节点" width="560px" :footer="false">
      <div style="display:flex;flex-direction:column;gap:14px;padding:6px 0">
        <div class="card" style="margin:0">
          <div class="card-title">本机验证码（被控端出示）</div>
          <div style="display:flex;gap:12px;margin-top:8px;align-items:center">
            <t-button size="small" variant="outline" @click="() => refreshCode()">生成配对码</t-button>
            <span v-if="state.pairCode" style="font-size:20px;font-weight:800;letter-spacing:4px">{{ state.pairCode }}</span>
            <span v-if="countdown" style="font-size:13px;color:#888">剩余 {{ countdown }}</span>
          </div>
          <div style="font-size:12.5px;color:#888;margin-top:4px">5分钟有效 · 一次一废 · 错3次锁1分钟 · 绑定机器指纹</div>
        </div>
        <div>
          <div style="display:flex;gap:8px;margin-bottom:8px;align-items:center">
            <t-button size="small" variant="outline" @click="discover">自发现客户端</t-button>
            <t-input v-model="joinTarget" placeholder="或手动输入节点IP（单机多开可加端口 :18632）" />
          </div>
          <div v-for="n in state.discovered" :key="n.ip"
            style="display:flex;align-items:center;gap:10px;padding:8px 0;border-bottom:1px dashed #eef0f4;font-size:13px">
            <b>{{ n.hostname }}</b><span>{{ n.ip }}</span><span>{{ n.os }}</span>
            <t-button size="small" theme="primary" style="margin-left:auto" @click="pickTarget(n.ip)">加入</t-button>
          </div>
          <div v-if="joinTarget" style="display:flex;gap:8px;margin-top:12px;align-items:center">
            <span style="font-size:13px">目标 {{ joinTarget }}</span>
            <t-input v-model="joinCode" placeholder="输入对方6位验证码" maxlength="6" style="width:170px" />
            <t-button size="small" theme="primary" :loading="busy" @click="doJoin">验证并加入</t-button>
          </div>
        </div>
      </div>
    </t-dialog>
  </section>
</template>
<style scoped>.card-title{font-size:15px;font-weight:600}</style>
