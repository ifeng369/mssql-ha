# MssqlHA 控制台 (ha-console)

基于 **Tauri 2 + Vue 3 + TDesign**，布局参考 `frpclient/FrpUI`：
左侧 `SideNav` + 右侧 `TitleBar + page-area`，固定窗口、无边框、自定义标题栏。

## 结构

- `web/` Vue3+Vite+TDesign 前端
- `src-tauri/` Rust/Tauri 后端（转发 `rpc` 到本地/远端 ha-agent :18630）
- `dist/MssqlHA.exe` 构建产物

## 开发（免 Tauri，可直接预览）

```powershell
cd web
npm install
npm run dev   # http://localhost:5173，走 mock 数据
```

## 构建

```powershell
.\build.ps1
```
