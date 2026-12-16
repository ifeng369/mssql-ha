<script setup lang="ts">
import { nextTick, onMounted } from 'vue';
import TitleBar from '@/components/TitleBar.vue';
import SideNav from '@/components/SideNav.vue';
import ClusterSelectView from '@/views/ClusterSelectView.vue';
import ClusterManageView from '@/views/ClusterManageView.vue';
import BackupFilesView from '@/views/BackupFilesView.vue';
import MaintenanceView from '@/views/MaintenanceView.vue';
import LogsView from '@/views/LogsView.vue';
import AboutView from '@/views/AboutView.vue';
import LogDrawer from '@/components/LogDrawer.vue';
import { initApp, navigate, state } from '@/stores/app';

function hideBoot() {
  const boot = document.getElementById('boot');
  if (!boot) return;
  boot.classList.add('boot-hide');
  window.setTimeout(() => boot.remove(), 220);
}
onMounted(() => { void initApp(); nextTick(() => hideBoot()); });
</script>

<template>
  <!-- 入口选集群 gate：全屏独立页，通过密码验证后才进管理壳 -->
  <ClusterSelectView v-if="state.page==='select'" />
  <div v-else class="app-shell">
    <SideNav />
    <div class="main-col">
      <TitleBar />
      <div class="page-area"><div class="view-wrap">
        <ClusterManageView v-if="state.page==='cluster'" />
        <BackupFilesView v-else-if="state.page==='files'" />
        <MaintenanceView v-else-if="state.page==='maintenance'" />
        <LogsView v-else-if="state.page==='config'" />
        <AboutView v-else-if="state.page==='about'" />
        <!-- 未知 page 不再 fallback 到关于页，避免“地址与内容对不上”的误会 -->
        <div v-else class="card"><div class="card-title">页面状态异常</div>
          <p style="font-size:13px;color:#4e5969">当前地址与视图脱钩，点下面按钮回到入口重进。</p>
          <t-button theme="primary" @click="navigate('select')">返回选集群入口</t-button>
        </div>
      </div></div>
    </div>
    <LogDrawer />
  </div>
</template>
