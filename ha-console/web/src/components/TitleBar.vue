<script setup lang="ts">
import { CloseIcon, MinusIcon, NotificationIcon } from 'tdesign-icons-vue-next';
import { api } from '@/api/bridge';
function minimize() { void api.windowMinimize(); }
function close() { void api.windowClose(); }
</script>

<template>
  <header class="titlebar" data-tauri-drag-region>
    <div class="titlebar-left">
      <NotificationIcon class="bell" />
      <span class="welcome">欢迎使用 MssqlHA 控制台</span>
    </div>
    <div class="window-controls">
      <button class="win-btn" title="最小化" type="button" @click="minimize"><MinusIcon /></button>
      <button class="win-btn close" title="关闭" type="button" @click="close"><CloseIcon /></button>
    </div>
  </header>
</template>

<style scoped>
.titlebar{height:50px;flex:none;display:flex;align-items:center;justify-content:space-between;padding:0 12px 0 18px;border-bottom:1px solid #f0f2f5;background:#fff}
.titlebar-left{display:flex;align-items:center;gap:7px;font-size:13px}
.bell{color:var(--brand);font-size:16px}
.window-controls{display:flex;gap:6px}
.win-btn{width:30px;height:30px;display:grid;place-items:center;border:none;border-radius:50%;background:#f2f5fb;color:var(--brand);cursor:pointer}
.win-btn.close:hover{background:#ffecec;color:#e34d59}
</style>
