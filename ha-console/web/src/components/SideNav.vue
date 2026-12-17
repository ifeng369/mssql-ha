<script setup lang="ts">
import { FolderIcon, InfoCircleIcon, ServerIcon, SettingIcon, ToolsIcon } from 'tdesign-icons-vue-next';
import { navigate, state } from '@/stores/app';
import type { PageKey } from '@/types';
import logoUrl from '@/assets/mssqlha.svg';

declare const __APP_VERSION__: string;
const version = __APP_VERSION__;

const items: Array<{ key: PageKey; label: string; icon: any }> = [
  { key: 'cluster', label: '集群管理', icon: ServerIcon },
  { key: 'files', label: '备份文件', icon: FolderIcon },
  { key: 'maintenance', label: '维护计划', icon: ToolsIcon },
  { key: 'config', label: '运行日志', icon: SettingIcon },
  { key: 'about', label: '关于应用', icon: InfoCircleIcon },
];
function onBrandDrag(e: MouseEvent) { if (e.button !== 0) return; }
</script>

<template>
  <aside class="sidebar">
    <div class="brand" @mousedown.left="onBrandDrag">
      <img class="brand-logo" :src="logoUrl" alt="MssqlHA" draggable="false" />
      <span class="brand-main">MssqlHA</span>
    </div>
    <nav class="nav">
      <button v-for="item in items" :key="item.key" type="button" class="nav-item"
        :class="{ active: state.page === item.key }" @click="navigate(item.key)">
        <component :is="item.icon" class="nav-icon" />
        <span>{{ item.label }}</span>
      </button>
    </nav>
    <div class="sidebar-bottom"><span class="version">v{{ version }}</span></div>
  </aside>
</template>

<style scoped>
.sidebar{width:170px;flex:none;display:flex;flex-direction:column;background:#fff;border-right:1px solid #eef0f4}
.brand{height:84px;display:flex;align-items:center;padding:0 18px;user-select:none}
.brand-logo{width:32px;height:32px;margin-right:8px;border-radius:8px;flex:none;object-fit:contain;pointer-events:none}
.brand-main{font-size:22px;font-weight:800;color:var(--brand)}
.nav{display:flex;flex-direction:column;gap:6px;padding:4px 12px}
.nav-item{display:flex;align-items:center;gap:10px;height:44px;padding:0 14px;border:none;border-radius:9px;background:transparent;color:#57606f;font-size:14px;cursor:pointer}
.nav-item:hover{background:#f4f6fb}
.nav-item.active{color:#fff;background:linear-gradient(90deg,#2f54eb 0%,#4169ff 100%);box-shadow:0 7px 16px rgba(47,84,235,.26)}
.nav-item.active .nav-icon{color:#fff}
.nav-icon{font-size:18px;color:var(--brand)}
.sidebar-bottom{margin-top:auto;padding:18px 24px 22px;color:#9aa3b2;font-size:12.5px}
</style>
