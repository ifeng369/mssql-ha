<script setup lang="ts">
import { nextTick, onMounted, ref } from 'vue';
import { MessagePlugin } from 'tdesign-vue-next';
import { LockOnIcon, ServerIcon } from 'tdesign-icons-vue-next';
import { api, isNative } from '@/api/bridge';
import { dropKnown, enterCluster, enterDraft, loadDrafts, loadKnown, removeDraft, saveDraft, saveKnown, state } from '@/stores/app';
import type { ClusterBrief } from '@/types';
import type { DraftCluster } from '@/stores/app';
import logoUrl from '@/assets/mssqlha.svg';
import TitleBar from '@/components/TitleBar.vue';

type Mode = 'list' | 'enter' | 'create';

const mode = ref<Mode>('list');
const busy = ref(false);
const scanning = ref(false);
/** 是否已扫描过一次（决定空态提示，避免首帧闪“未发现”） */
const scanned = ref(false);
const found = ref<ClusterBrief[]>([]);
const target = ref<ClusterBrief | null>(null);
const vipInput = ref('');
const password = ref('');
const pwdInput = ref<any>(null);
const entering = ref('');

// 新建集群：信息只存在控制端（草稿），管理页加入第一台节点时再同步过去
const fName = ref('');
const fPass = ref('');
const fConfirm = ref('');
const nameInput = ref<any>(null);
/** 控制端本地草稿集群（还没有节点承载） */
const drafts = ref<DraftCluster[]>(loadDrafts());

function briefKey(b: ClusterBrief): string {
  return b.identity === 'cluster_vip' ? `vip:${b.vip || b.ip}` : `node:${b.ip}:${b.agentPort || 18630}`;
}
function isVipBrief(b: ClusterBrief): boolean {
  return b.identity === 'cluster_vip';
}
/** 控制端实际连接目标：VIP 固定 18630；节点直连使用 agent 上报的 agentPort */
function targetAddr(b: ClusterBrief): string {
  const raw = b.ip.trim();
  if (isVipBrief(b)) return raw.includes(':') ? raw : (b.vip ? `${b.vip}:18630` : raw);
  if (raw.includes(':')) return raw;
  return `${raw}:${b.agentPort || 18630}`;
}
function mergeBrief(b: ClusterBrief) {
  // 同一集群可能经 VIP 与节点地址各探到一次：优先保留 VIP 身份条目
  const i = found.value.findIndex((x) =>
    (!!b.clusterId && x.clusterId === b.clusterId) || briefKey(x) === briefKey(b) || x.ip === b.ip);
  if (i >= 0) {
    const prev = found.value[i];
    if (isVipBrief(prev) && !isVipBrief(b)) return;
    if (!isVipBrief(prev) && isVipBrief(b)) { found.value[i] = b; return; }
    found.value[i] = b;
  } else found.value = [...found.value, b];
}

/** 扫描集群：已知集群的 VIP 优先，回落到节点地址；扫不到就展示新建集群表单 */
async function scanVip() {
  scanning.value = true;
  try {
    found.value = [];
    // 控制端直接走局域网广播发现已有集群，不依赖本机 agent / 本地已知列表
    const discoveredVips = new Set<string>();
    try {
      const list = await api.scanClusters();
      for (const b of list ?? []) {
        if (b.factory) continue;
        mergeBrief({ ...b, identity: b.identity || 'node', agentPort: b.agentPort || 18630 });
        if (b.vip) discoveredVips.add(b.vip);
      }
    } catch { /* 控制端无局域网地址或广播不可用时继续探测已知地址 */ }
    const candidates = new Set<string>();
    // 扫描到的集群 VIP 固定经 18630 探测，用于区分“集群 VIP / 节点”身份
    for (const v of discoveredVips) candidates.add(`${v}:18630`);
    for (const k of loadKnown()) {
      if (k.vip) candidates.add(`${k.vip}:18630`);
      if (k.ip) candidates.add(k.ip.includes(':') ? k.ip : `${k.ip}:18630`);
    }
    const addrs = [...candidates];
    const res = await Promise.allSettled(addrs.map((a) => api.probe(a)));
    for (const r of res) {
      if (r.status === 'fulfilled' && !r.value.factory) mergeBrief(r.value);
    }
    if (!found.value.length) {
      // 未扫描到不自动进表单，留在列表页由用户选「新建集群」或按地址连接
    } else if (found.value.length === 1) {
      pick(found.value[0]);
    }
  } finally {
    scanning.value = false;
    scanned.value = true;
  }
}

/** 手动输入 VIP/节点地址连接 */
async function connectManual() {
  const raw = vipInput.value.trim();
  if (!raw) { MessagePlugin.warning('请输入集群 VIP 或节点地址（host[:port]）'); return; }
  scanning.value = true;
  try {
    const b = await api.probe(raw);
    if (b.factory) {
      // 探到的是待认领节点：它还没有集群，只能先新建集群再把节点并进来
      MessagePlugin.info(`${b.ip} 尚未加入任何集群，请先「新建集群」`);
    } else {
      mergeBrief(b);
      vipInput.value = '';
      pick(b);
    }
  } catch (e) {
    MessagePlugin.error(e instanceof Error ? e.message : String(e));
  } finally {
    scanning.value = false;
    scanned.value = true;
  }
}

function pick(b: ClusterBrief) {
  mode.value = 'enter';
  target.value = b;
  password.value = '';
  nextTick(() => {
    const el = Array.isArray(pwdInput.value) ? pwdInput.value[0] : pwdInput.value;
    el?.focus?.();
  });
}

/** 集群卡片唯一进入入口：需要密码先进入密码页，免密集群直接认证进入 */
async function enterBrief(b: ClusterBrief) {
  if (busy.value) return;
  if (b.hasPassword) { pick(b); return; }
  await quickConnectBrief(b);
}

async function doEnter() {
  if (busy.value) return;
  const t = target.value;
  if (!t) return;
  if (t.hasPassword && !password.value) { MessagePlugin.warning('请输入集群密码'); return; }
  busy.value = true;
  const addr = targetAddr(t);
  entering.value = addr;
  try {
    await api.quickConnect(addr, password.value);
    saveKnown(addr, t.clusterName || addr, t.vip || '');
    mode.value = 'list';
    await enterCluster(addr, t.clusterName || addr, password.value);
  } catch (e) {
    MessagePlugin.error(e instanceof Error ? e.message : String(e));
  } finally {
    busy.value = false;
    entering.value = '';
  }
}

/** 扫描列表直接快速连接：填入该集群密码后点击即可 */
async function quickConnectBrief(b: ClusterBrief) {
  if (busy.value) return;
  const addr = targetAddr(b);
  if (b.hasPassword && !password.value) {
    pick(b);
    MessagePlugin.warning('该集群需要密码，请输入后点击“进入集群管理”');
    return;
  }
  busy.value = true;
  entering.value = addr;
  try {
    await api.quickConnect(addr, password.value);
    saveKnown(addr, b.clusterName || addr, b.vip || '');
    mode.value = 'list';
    await enterCluster(addr, b.clusterName || addr, password.value);
  } catch (e) {
    MessagePlugin.error(e instanceof Error ? e.message : String(e));
  } finally {
    busy.value = false;
    entering.value = '';
  }
}

/** 打开新建集群表单：集群信息先只存在控制端，等管理页加入第一台节点时同步过去 */
function openCreate() {
  mode.value = 'create';
  nextTick(() => {
    const el = Array.isArray(nameInput.value) ? nameInput.value[0] : nameInput.value;
    el?.focus?.();
  });
}

function doCreate() {
  const name = fName.value.trim();
  if (!name) { MessagePlugin.warning('请输入集群名称'); return; }
  if (fPass.value.length < 12) { MessagePlugin.warning('密码至少 12 位'); return; }
  if (fPass.value !== fConfirm.value) { MessagePlugin.warning('两次输入的密码不一致'); return; }
  // 不绑定节点：先落成本地草稿，管理页再「加入节点」把名称/密码同步给第一台节点
  const draft: DraftCluster = { name, pass: fPass.value, createdAt: Date.now() };
  saveDraft(draft);
  drafts.value = loadDrafts();
  fName.value = '';
  fPass.value = '';
  fConfirm.value = '';
  mode.value = 'list';
  enterDraft(draft);
  MessagePlugin.success(`集群「${name}」已建立，请在管理页「加入节点」绑定第一台节点`);
}

/** 打开草稿集群（无节点，管理页等加入节点） */
function openDraft(d: DraftCluster) {
  enterDraft(d);
}

function forgetDraft(d: DraftCluster) {
  removeDraft(d.name);
  drafts.value = loadDrafts();
}

function backToList() {
  mode.value = 'list';
  target.value = null;
}

// 挂载即按 VIP 找集群；找不到自动落到新建表单
onMounted(() => { void scanVip(); });
</script>

<template>
  <div class="gate">
    <TitleBar class="gate-bar" />
    <div class="gate-card">
      <div class="gate-brand">
        <img :src="logoUrl" alt="MssqlHA" />
        <div>
          <div class="gate-title">MssqlHA 控制端</div>
          <div v-if="!isNative" class="gate-demo">浏览器演示模式：列表为本地假数据，接真机请用 Tauri 客户端</div>
        </div>
      </div>

      <div class="gate-body" :class="{ 'form-mode': mode === 'enter' || mode === 'create' }">
        <!-- 进入已有集群：按 VIP/地址 -->
        <div v-if="mode === 'enter' && target" class="form-screen">
        <div class="form-back"><t-link theme="primary" hover="color" @click="backToList">返回</t-link></div>
        <div class="form-title">进入集群</div>
        <div class="form-ip">{{ target.clusterName || '未命名集群' }} · {{ isVipBrief(target) ? '集群 VIP' : '节点' }} {{ targetAddr(target) }}</div>
        <div @keydown.enter.prevent="doEnter">
          <t-input ref="pwdInput" v-model="password" type="password" placeholder="请输入集群密码后进入" class="form-field" @enter="doEnter" />
        </div>
        <t-button theme="primary" block :loading="busy" @click="doEnter">进入集群管理</t-button>
      </div>

      <!-- 新建集群（只建集群信息，节点稍后在管理页加入） -->
      <div v-else-if="mode === 'create'" class="form-screen">
        <div class="form-back"><t-link theme="primary" hover="color" @click="backToList">返回</t-link></div>
        <div class="form-title" style="margin-top:-6px;margin-bottom:10px">新建集群</div>
        <t-input ref="nameInput" v-model="fName" placeholder="集群名称，如 prod-mssql" class="form-field" @enter="doCreate" />
        <t-input v-model="fPass" type="password" placeholder="集群密码（至少 12 位）" class="form-field" @enter="doCreate" />
        <t-input v-model="fConfirm" type="password" placeholder="重复密码" class="form-field" @enter="doCreate" />
        <t-button theme="primary" block :loading="busy" @click="doCreate">创建集群</t-button>
      </div>

      <!-- 集群列表 -->
      <template v-else>
        <div v-if="found.length || drafts.length" class="cluster-list">
          <div v-for="d in drafts" :key="`draft-${d.name}`" class="cluster-wrap">
            <div class="cluster-item" @click="openDraft(d)">
              <ServerIcon class="ci-icon" />
              <div class="ci-main">
                <div class="ci-name">{{ d.name }}
                  <t-tag size="small" theme="warning" style="margin-left:6px">待绑定节点</t-tag>
                </div>
                <div class="ci-meta">新建的集群 · 0 节点</div>
              </div>
              <t-button variant="text" size="small" @click.stop="forgetDraft(d)">移除</t-button>
            </div>
          </div>
          <div v-for="b in found" :key="briefKey(b)" class="cluster-wrap">
            <div class="cluster-item" @click="enterBrief(b)">
              <ServerIcon class="ci-icon" />
              <div class="ci-main">
                <div class="ci-name">{{ b.clusterName || '未命名集群' }}
                  <t-tag size="small" :theme="isVipBrief(b) ? 'success' : 'default'" style="margin-left:6px">{{ isVipBrief(b) ? '集群 VIP' : '节点' }}</t-tag>
                  <t-tag v-if="b.isSelf && !isVipBrief(b)" size="small" theme="primary" style="margin-left:6px">本机</t-tag>
                </div>
                <div class="ci-meta">
                  {{ b.nodeCount }} 节点 · {{ targetAddr(b) }}
                </div>
              </div>
              <LockOnIcon v-if="b.hasPassword" class="ci-lock" />
              <span v-else class="ci-free">免密进入</span>
              <t-button variant="text" size="small" @click.stop="dropKnown(b.ip); found = found.filter((x) => x !== b)">移除</t-button>
            </div>
          </div>
        </div>
        <div v-else-if="scanning" class="gate-scan"><span class="gate-spin" /><div class="gate-scan-text">正在扫描集群…</div></div>
        <div v-else class="gate-actions">
          <t-button variant="outline" block @click="openCreate">新建集群</t-button>
          <t-button theme="primary" block @click="scanVip">扫描集群</t-button>
        </div>
      </template>
      </div>

      <!-- 按地址直连：贴卡片底部 -->
      <div v-if="mode === 'list' && !scanning" class="gate-foot">
        <div class="gate-divider"><span>或连接指定地址</span></div>
        <div class="add-row">
          <t-input-adornment style="flex:1">
            <template #append><t-button theme="primary" variant="outline" @click="connectManual">连接</t-button></template>
            <t-input v-model="vipInput" placeholder="集群 VIP 或节点地址 host[:port]" @enter="connectManual" />
          </t-input-adornment>
        </div>
      </div>
    </div>

    <div v-if="entering" class="entering-mask">
      <div class="entering-box"><span class="spinner" />正在进入集群 {{ entering }}…</div>
    </div>
  </div>
</template>

<style scoped>
.gate{min-height:100vh;display:flex;align-items:center;justify-content:center;background:#f4f6fb;padding:74px 24px 24px}
/* 选择页独立控制条：置顶可拖动，含最小化/关闭（管理壳的标题栏复用） */
.gate-bar{position:fixed;top:0;left:0;right:0;z-index:20}
.gate-card{width:372px;max-width:100%;min-height:310px;background:#fff;border-radius:14px;padding:26px 30px;box-shadow:0 12px 40px rgba(47,84,235,.12);display:flex;flex-direction:column}
.gate-body{flex:1;display:flex;flex-direction:column;justify-content:center;min-height:0}
.gate-body.form-mode{justify-content:flex-start;padding-top:14px}
.gate-brand{display:flex;gap:14px;align-items:center;margin-bottom:20px}
.gate-brand img{width:46px;height:46px;border-radius:10px}
.gate-title{font-size:20px;font-weight:800;color:var(--brand)}
.gate-demo{display:inline-block;margin-top:8px;font-size:12px;color:#b7791f;background:#fff7e6;border:1px solid #ffd591;border-radius:6px;padding:2px 8px}
.gate-row{display:flex;gap:10px;margin-bottom:16px}
.gate-row.center{justify-content:center}
.gate-actions{display:flex;flex-direction:column;gap:18px;margin-top:12px;margin-bottom:18px}
.gate-actions :deep(.t-button){height:40px}
.gate-divider{display:flex;align-items:center;gap:10px;margin:0 0 12px;color:#b3bccd;font-size:12px}
.gate-divider::before,.gate-divider::after{content:'';flex:1;height:1px;background:#eef0f4}
.add-row{display:flex;gap:10px;margin:12px 0}
.cluster-list{padding-top:2px}
.gate-foot{margin-top:auto;padding-top:16px}
.gate-foot .add-row{margin:0}
.gate-scan{display:flex;flex-direction:column;align-items:center;justify-content:center;gap:12px;min-height:180px}
.gate-spin{width:24px;height:24px;border:3px solid #d4dcfd;border-top-color:#2f54eb;border-radius:50%;animation:spin 0.8s linear infinite}
.gate-spin.small{width:16px;height:16px;border-width:2px}
.gate-scan-text{color:#999;font-size:13px}
.cluster-wrap{margin-bottom:10px}
.cluster-item{display:flex;align-items:center;gap:12px;padding:12px 14px;border:1px solid #eef0f4;border-radius:10px;cursor:pointer}
.cluster-item:hover{border-color:#2f54eb;background:#f8faff}
.form-screen{padding:6px 0}
/* 返回链接：与下方输入框左边缘对齐（整块上移一行，贴近品牌区） */
.form-back{display:flex;align-self:flex-start;align-items:center;min-height:22px;position:relative;top:-14px}
.form-title{font-size:17px;font-weight:700;margin:2px 0 5px}
.form-ip{font-size:12.5px;color:#888;margin-bottom:16px}
.form-field{margin-bottom:12px}
.ci-icon{font-size:22px;color:var(--brand)}
.ci-main{flex:1}
.ci-name{font-size:15px;font-weight:600}
.ci-meta{font-size:12.5px;color:#888;margin-top:2px}
.ci-lock{font-size:18px;color:#e8a13c}
.ci-free{font-size:12.5px;color:#00a870}
.entering-mask{position:fixed;inset:0;background:rgba(255,255,255,.7);display:flex;align-items:center;justify-content:center;z-index:999}
.entering-box{display:flex;align-items:center;gap:10px;font-size:15px;color:#2f54eb;background:#fff;padding:16px 24px;border-radius:10px;box-shadow:0 8px 30px rgba(47,84,235,.18)}
.spinner{width:18px;height:18px;border:2px solid #d4dcfd;border-top-color:#2f54eb;border-radius:50%;animation:spin 0.8s linear infinite}
@keyframes spin{to{transform:rotate(360deg)}}
</style>
