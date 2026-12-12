<script setup lang="ts">
import { nextTick, onMounted, ref } from 'vue';
import { MessagePlugin } from 'tdesign-vue-next';
import { LockOnIcon, RefreshIcon, ServerIcon } from 'tdesign-icons-vue-next';
import { api, isNative } from '@/api/bridge';
import { enterCluster, state } from '@/stores/app';
import type { ClusterBrief } from '@/types';
import logoUrl from '@/assets/mssqlha.svg';

const busy = ref(false);
const scanning = ref(false);
const list = ref<ClusterBrief[]>([]);
// 内联密码输入：点中哪台集群，密码框就展开在哪台下方（不弹窗）
const authIp = ref('');
const authBrief = ref<ClusterBrief | null>(null);
const password = ref('');
const pwdInput = ref<any>(null);
// 进入集群中的全屏 loading
const entering = ref('');
// 新建集群表单（无集群时自动展开）
const showCreate = ref(false);
const cName = ref('');
const cPass = ref('');
const cPass2 = ref('');

async function rescan() {
  scanning.value = true;
  try {
    // 回到本机 agent 再扫网段，保证扫描/探测走本地出口
    await api.setTarget('127.0.0.1').catch(() => {});
    list.value = await api.scanLan();
    if (!list.value.length) {
      showCreate.value = true;
      MessagePlugin.info('未发现局域网集群，可新建集群或手动输入地址添加');
    }
  } catch (e) {
    MessagePlugin.error(e instanceof Error ? e.message : String(e));
  } finally {
    scanning.value = false;
  }
}

function pick(b: ClusterBrief) {
  // 点现有集群时收起新建表单
  showCreate.value = false;
  if (!b.hasPassword) { authIp.value = ''; authBrief.value = null; void doEnter(b); return; }
  // 再点一次收起
  if (authIp.value === b.ip) { authIp.value = ''; authBrief.value = null; return; }
  authIp.value = b.ip;
  authBrief.value = b;
  password.value = '';
  // 展开后自动聚焦密码框
  nextTick(() => {
    const el = Array.isArray(pwdInput.value) ? pwdInput.value[0] : pwdInput.value;
    el?.focus?.();
  });
}

async function doEnter(b?: ClusterBrief) {
  const t = b ?? authBrief.value;
  if (!t) return;
  if (t.hasPassword && !password.value) { MessagePlugin.warning('请输入集群密码'); return; }
  busy.value = true;
  entering.value = t.clusterName || t.ip;
  try {
    // 密码在目标集群 agent 上校验（远端经本机 agent 转发），通过后切换管理目标
    await api.auth(password.value, t.isSelf ? '' : t.ip);
    authIp.value = '';
    authBrief.value = null;
    await enterCluster(t.isSelf ? '127.0.0.1' : t.ip, t.clusterName || t.ip);
    MessagePlugin.success(`已进入集群「${state.selectedName}」`);
  } catch (e) {
    MessagePlugin.error(e instanceof Error ? e.message : String(e));
  } finally {
    busy.value = false;
    entering.value = '';
  }
}

async function doCreate() {
  const name = cName.value.trim();
  if (!name) { MessagePlugin.warning('请输入集群名称'); return; }
  if (cPass.value.length < 4) { MessagePlugin.warning('密码至少 4 位'); return; }
  if (cPass.value !== cPass2.value) { MessagePlugin.warning('两次输入的密码不一致'); return; }
  busy.value = true;
  try {
    await api.setTarget('127.0.0.1').catch(() => {});
    const st = await api.create(name, cPass.value);
    await enterCluster('127.0.0.1', st.clusterName || name);
    MessagePlugin.success(`集群「${state.selectedName}」已创建并进入管理`);
  } catch (e) {
    MessagePlugin.error(e instanceof Error ? e.message : String(e));
  } finally {
    busy.value = false;
  }
}

onMounted(() => { void rescan(); });
</script>

<template>
  <div class="gate">
    <div class="gate-card">
      <div class="gate-brand">
        <img :src="logoUrl" alt="MssqlHA" />
        <div>
          <div class="gate-title">MssqlHA 控制端</div>
          <div class="gate-sub">自发现局域网集群，选择后输入密码进入管理</div>
          <div v-if="!isNative" class="gate-demo">浏览器演示模式：列表为本地假数据，接真机请用 Tauri 客户端</div>
        </div>
      </div>

      <div class="gate-row">
        <t-button theme="primary" :loading="scanning" @click="rescan">
          <template #icon><RefreshIcon /></template>重新扫描
        </t-button>
        <t-button theme="primary" variant="outline" @click="showCreate = !showCreate">新建集群</t-button>
      </div>

      <div v-if="showCreate" class="create-inline">
        <t-input v-model="cName" placeholder="集群名称，如 prod-mssql" />
        <div class="create-row">
          <t-input v-model="cPass" type="password" placeholder="管理密码（至少 4 位）" style="flex:1" />
          <t-input v-model="cPass2" type="password" placeholder="再次输入密码" style="flex:1" @keyup.enter="doCreate" />
        </div>
        <t-button theme="primary" block :loading="busy" @click="doCreate">在本机创建并进入管理</t-button>
        <div class="create-tip">创建后本机成为首节点，再到其它节点上用“加入节点”汇入</div>
      </div>

      <div v-if="scanning && !list.length" class="gate-empty">正在扫描局域网 18630 端口…</div>
      <div v-else-if="!list.length && !showCreate" class="gate-empty">未发现集群，请确认各节点 ha-agent 已启动，或手动输入地址</div>
      <div v-for="b in list" :key="b.ip" class="cluster-wrap">
      <div class="cluster-item" :class="{ active: authIp === b.ip }" @click="pick(b)">
        <ServerIcon class="ci-icon" />
        <div class="ci-main">
          <div class="ci-name">{{ b.clusterName || '未命名集群' }}
            <t-tag v-if="b.isSelf" size="small" theme="primary" style="margin-left:6px">本机</t-tag>
          </div>
          <div class="ci-meta">{{ b.ip }} · {{ b.nodeCount }} 节点 · {{ b.phase }}</div>
        </div>
        <LockOnIcon v-if="b.hasPassword" class="ci-lock" />
        <span v-else class="ci-free">免密进入</span>
      </div>
      <div v-if="authIp === b.ip" class="ci-auth">
        <t-input ref="pwdInput" v-model="password" type="password" placeholder="请输入集群密码后进入" style="flex:1" @keyup.enter="doEnter()" />
        <t-button theme="primary" :loading="busy" @click="doEnter()">进入集群管理</t-button>
      </div>
      </div>

    </div>
    <div v-if="entering" class="entering-mask">
      <div class="entering-box"><span class="spinner" />正在进入集群 {{ entering }}…</div>
    </div>
  </div>
</template>

<style scoped>
.gate{min-height:100vh;display:flex;align-items:center;justify-content:center;background:#f4f6fb;padding:24px}
.gate-card{width:540px;max-width:100%;background:#fff;border-radius:14px;padding:28px 30px;box-shadow:0 12px 40px rgba(47,84,235,.12)}
.gate-brand{display:flex;gap:14px;align-items:center;margin-bottom:20px}
.gate-brand img{width:46px;height:46px;border-radius:10px}
.gate-title{font-size:20px;font-weight:800;color:var(--brand)}
.gate-sub{font-size:13px;color:#888;margin-top:2px}
.gate-demo{display:inline-block;margin-top:8px;font-size:12px;color:#b7791f;background:#fff7e6;border:1px solid #ffd591;border-radius:6px;padding:2px 8px}
.gate-row{display:flex;gap:10px;margin-bottom:16px}
.gate-empty{text-align:center;color:#999;font-size:13px;padding:26px 0}
.cluster-wrap{margin-bottom:10px}
.cluster-item{display:flex;align-items:center;gap:12px;padding:12px 14px;border:1px solid #eef0f4;border-radius:10px;cursor:pointer}
.cluster-item:hover{border-color:#2f54eb;background:#f8faff}
.cluster-item.active{border-color:#2f54eb;background:#f8faff;border-radius:10px 10px 0 0}
.ci-auth{display:flex;gap:10px;padding:12px 14px;border:1px solid #2f54eb;border-top:none;border-radius:0 0 10px 10px;background:#f8faff}
.ci-icon{font-size:22px;color:var(--brand)}
.ci-main{flex:1}
.ci-name{font-size:15px;font-weight:600}
.ci-meta{font-size:12.5px;color:#888;margin-top:2px}
.ci-lock{font-size:18px;color:#e8a13c}
.ci-free{font-size:12.5px;color:#00a870}
.create-inline{display:flex;flex-direction:column;gap:10px;margin-bottom:16px;padding:14px;border:1px dashed #d4d9e3;border-radius:10px;background:#fafbff}
.create-row{display:flex;gap:10px}
.create-tip{font-size:12px;color:#999;text-align:center}
.entering-mask{position:fixed;inset:0;background:rgba(255,255,255,.7);display:flex;align-items:center;justify-content:center;z-index:999}
.entering-box{display:flex;align-items:center;gap:10px;font-size:15px;color:#2f54eb;background:#fff;padding:16px 24px;border-radius:10px;box-shadow:0 8px 30px rgba(47,84,235,.18)}
.spinner{width:18px;height:18px;border:2px solid #d4dcfd;border-top-color:#2f54eb;border-radius:50%;animation:spin 0.8s linear infinite}
@keyframes spin{to{transform:rotate(360deg)}}
</style>
