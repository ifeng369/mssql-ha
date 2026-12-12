# ha-agent /rpc 接口契约（console ↔ agent，V0.7 新增 docker 安装模式；dry-run 已冒烟，真容器待 Docker 就绪后跑）

传输：`POST http://127.0.0.1:18630/rpc` / Tauri `invoke('rpc')`
请求：`{"method":"...","params":{...}}`，成功直接回结果，失败回 `{"error":"..."}`。
字段统一 `camelCase`（与 `ha-console/web/src/types.ts` 对齐）。

| method | params | 返回 | 说明 |
|---|---|---|---|
| `app.info` | — | `{version,os,maximized}` | 控制台初始化 |
| `cluster.status` | — | `ClusterStatus` | 轮询/展示主备/VIP/term；含 `clusterName/hasPassword` |
| `cluster.discover` | — | `HaNode[]` | 已配对节点；UDP 18631/mDNS 下一版补自动发现 |
| `cluster.pairCode` | — | `{code,expiresIn}` | 仅回环可调；6位/5分钟/错3锁1分钟/绑机器指纹/一次一废 |
| `cluster.create` | `{name,password}` | `ClusterStatus` | 仅回环；集群名+密码(≥4位sha256)落盘 `cluster.json`，`hasPassword=true` |
| `cluster.auth` | `{password,ip?}` | `{ok}` | 本机发起；带 ip 转发目标集群 agent 校验（入口选集群用），回环同端口走本地 |
| `cluster.scanLan` | — | `ClusterBrief[]` | 本机发起；扫描所在/24网段:18630，首条为本机(isSelf)，mDNS接入前兜底 |
| `cluster.probe` | `{ip}` | `ClusterBrief` | 本机发起；手动地址抓一次对端 status（host[:port]） |
| `cluster.join` | `{ip,code}` | `ClusterStatus` | `ip` 可写 `host` 或 `host:port`；回环同端口本地验码，其余转发被控端 `cluster.accept` 远程验码，双边登记；加入成功后双向同步集群配置（名/密码哈希/备份计划，高 version 为准；被加入方仅出厂默认时采纳，防双集群误合并） |
| `cluster.accept` | `{code,node,clusterId,...}` | `{node,clusterId,clusterName,passwordHash,plan}` | 被控端入口（局域网可调）：验本地码，登记对端（地址以TCP对端为准），回告自家节点+集群配置+备份计划 |
| `cluster.deploy` | — | `{ok}` | 需3节点；paired→deploying→operational 异步屏障，首步 precheck 为真实检测（硬失败回滚 paired 中止） |
| `cluster.precheck` | `{id?}` | `PrecheckReport` | 本机直查；带 id 且命中远端节点时转发该节点 agent 查完回传。7项：os/admin/mssql/disk/datadir(唯一硬失败)/port1433/peers |
| `cluster.deployNode` | `{id}` | `ClusterStatus` | 单节点 MSSQL 安装；本机执行，远端转发目标 agent 的 `deploySelf`；转发成功后从远端回读该节点真实标记（真装耗时久，不再本地预标记）；防重入（装完前重复点直接报错） |
| `cluster.deploySelf` | — | `{ok,dryRun,precheck}` | 局域网可调；防重入 → precheck 门禁（硬失败/缺配置直接 Err 中止）→ 起后台真实安装，进度打运行日志；`dryRun=true` 时只记录完整安装命令不执行 |
| `cluster.failover` | `{toId}` | `ClusterStatus` | 仅 operational 可切，term+1 |
| `app.update.check` | — | `{current,latest,hasUpdate,notes,agent,updater,console}` | 读远端 `latest.json`（`releases/latest/download/latest.json`，version/tag_name/tag + notes/body 兼容），逐段比版本 |
| `app.update.download` | `{which,url,sha256,file}` | `{file,path,size,sha256}` | which=agent\|updater\|console；下载到 `data/updates/` 并验 SHA256（不对直接删包报错） |
| `app.update.push` | `{ip,file,data,append,done}` | `{received,done}` | b64 分片推送远端 `data/updates/inbox/`，供无外网节点；console 下载一次、内网逐节点分发 |
| `app.update.status` | — | `{version,pendingFile,result}` | 本机版本 + 待应用包 + 上次更新结果（读 updater 落盘的 `result.json`） |
| `app.update.apply` | `{file,sha256,updaterFile,updaterSha,version,port}` | `{handedOff}` | 双文件验 SHA → 调 `ha-updater.exe --pid/--agent-file/--agent-sha/--updater-file/--updater-sha/--port/--version/--data-dir` 移交 → sleep 1.5s 后退出（updater 接管：等退出→备份留3→rename 原子替换→updater 自举→拉起新 agent→60s 健康检查→失败回滚旧版，结果落 `result.json`） |
| `backup.plan` | — | `BackupPlan` | 含 version |
| `backup.savePlan` | `BackupPlan` | `BackupPlan` | 服务端 version+1 落盘，全网以 version 为准 |
| `backup.files` | — | `BackupFile[]` | manifest 对账（下一版接 chunk 同步） |
| `backup.download` | `{name}` | `{name,size,sha256,base64}` | 读 `data/backups/<name>`，缺失给骨架占位内容；文件名防 `../` 穿越 |
| `logs.read` | `{tail}` | `{lines}` | 最近日志 |

`ClusterStatus/BackupPlan/BackupFile` 结构见 `ha-agent/src/model.rs`，前端 `ha-console/web/src/types.ts` 已对齐。

Release 布局（`v*` 标签触发 `.github/workflows/release.yml`）：Release 挂 `ha-agent-windows-x64.exe` + `ha-updater.exe` +
NSIS 安装包 + `latest.json`。`latest.json` 形如 `{version, notes, agent:{file,url,sha256}, updater:{...}, console:{...}}`
（agent 侧 `check` 只认 version/tag_name/tag + notes/body + 三节透传；console 侧 Tauri `update_console(url,sha256,name)` 下载验 SHA 后拉起安装器）。
控制台关于页双卡：管理端卡（版本/检查/下载更新）+ agent 卡（节点版本表 + 下载一次内网逐节点分发，hub 殿后）。
LAN 内更新包分发与 `deployNode/deploySelf` 同级信任，包完整性靠 SHA256 保证。
节点状态派生：`!online`→离线，`!mssqlDeployed`→未部署，否则在线。

环境变量：`HA_SELF_IP` 优先作为本机身份（多网卡指定/单机多开联调），否则自动取本机出站网卡 IP。

入口流程（V0.4）：控制台启动落在选集群 gate（默认路由 `#/select`）→ `scanLan` 自发现 + `probe` 手动添加 →
点集群 → 有密码弹密码框（`auth{password,ip}` 经本机 agent 转发目标校验）→ `set_agent_target(ip)` 切换管理目标 →
`enterCluster` 拉该集群 status/plan/files/logs → 进 `#/cluster`。管理页无密码门禁，未选集群直进会被打回 gate。
Tauri 新增 `set_agent_target` 命令（host[:port] 校验，缺省 18630），`rpc` 转发到当前目标；浏览器 mock 环境 `setTarget` 为空操作。

单机多开联调注意：同机多实例共享 `%LOCALAPPDATA%\MssqlHA` 数据目录（cluster.json/plan.json/node_fp.txt），
`scanLan` 只扫 `:18630` 默认端口，非默认端口实例需 `probe 127.0.0.1:端口` 手动添加；真机部署每机独立目录，无此问题。

MSSQL 真实安装（V0.6 原生 + V0.7 容器；均未真跑：V0.6 等虚拟机，V0.7 待用户确认后用 podman 真跑；dry-run 链路已冒烟）：
`deploySelf/deployNode` 走 `ha-agent/src/mssql.rs`：防重入 → precheck → 后台安装 → 端口轮询复检 → 置 `mssqlDeployed`。
环境变量：`MSSQL_INSTALL_DRYRUN` 默认 `1`（只记命令不执行，日志脱敏 SAPWD/SA_PASSWORD；置 `0` 才真装）；
`MSSQL_SA_PASSWORD`（真装必填，≥8位）；`MSSQL_MEDIA_DIR`（默认 `<data>/media`，Win 下找 setup.exe，可附 version.txt 声明版本）；
`MSSQL_PID`（默认 Express；事务复制发布要 Standard+，Express 仅告警）；`MSSQL_INSTALL_TIMEOUT_MIN`（默认90）。
Win 无人值守参数含 `SQLEngine,Replication`（发布端必需），日志 `setup exit=` + 完整输出落 `data/install-<时间>.log`；
Linux 经 apt/yum 装 mssql-server + `mssql-conf -n setup`（仓库未配会明确报错指引）。

Docker 安装模式（V0.7，DEV/联调推荐，生产建议原生；用户本机实为 podman，已全链支持）：
`MSSQL_INSTALL_MODE=docker|podman|native|auto`（docker/podman 均归一 container；默认 auto：对应运行时可用即用容器，否则回落原生）；
`MSSQL_CONTAINER_RUNTIME=docker|podman`（默认 docker；podman 走 `podman ps/pull/run/exec/logs` 全链，dry-run 计划命令亦按此输出）；
`MSSQL_DOCKER_IMAGE`（默认 `mcr.microsoft.com/mssql/server:2019-latest`，与方案 2019 Standard 对齐；可用环境变量覆盖为 2022-latest，podman 同样可 pull，首次约1.5GB）；`MSSQL_CONTAINER_NAME`（默认 mssqlha）；
`MSSQL_PORT`（默认1433，容器 `-p 端口:1433`，precheck 端口项与复检轮询同步用此值）；
`MSSQL_DATA_HOST_DIR`（留空用命名卷 `<容器名>-data`，设置则 bind 到宿主机目录）。
容器已在跑→复用，已存在未跑→`docker start` 拉起，都没有→`pull`（首次约1.5GB）+`run -d --restart unless-stopped`；
版本探测追加容器内 sqlcmd 回退（tools18 加 `-C` 跳证书校验）；precheck `mssql` 项 docker 感知（查容器而非系统服务）。
不进 shell 直接调 docker（密码含特殊字符安全），`docker run` 参数拼装与日志脱敏共用一套代码。

## 已验证（2026-12-12 本机）

- V0.7 容器模式 dry-run：显式模式（`MSSQL_INSTALL_MODE=docker|podman`）单实例 18634，`precheck` mssql 项按运行时口径报告
  （docker 报不可用 / podman 报“未检测到容器”告警，均不拦截），`deploySelf` 日志打出完整脱敏的 `docker|podman run … -e MSSQL_SA_PASSWORD=*** …` 计划命令；
  本机实为 podman 6.2.0（machine 运行中），`C:\Program Files\Docker` 为空目录、无 docker.exe——真容器用 podman 跑，待用户确认（含 SA 密码与 pull 约1.5GB镜像）后执行

- V0.7 podman 真跑通过（2026-12-12 本机）：`MSSQL_INSTALL_MODE=podman + RUNTIME=podman + IMAGE=2022-latest + DRYRUN=0`，
  `deploySelf` 全链：precheck ok → pull 2022-latest（约1.5GB）→ `podman run`（-e 密码已脱敏，命名卷 mssqlha-data）→ 1433 复检通 →
  `mssql install done → deployed (Microsoft SQL Server 2022 RTM-CU28-GDR 16.0)`，`status` 置 `mssqlDeployed=true`，版本探测走容器内 sqlcmd。
  SA 密码由助手生成，存 `ha-agent/.sa-password.local`（未落 git 需求的话另行加 ignore）；容器 `--restart unless-stopped` 常驻，1433 已映射宿主机

- V0.5：单实例 18634 `cluster.precheck` 7项全出（os/admin/disk/datadir/port1433/peers 通过，mssql 未装仅告警，总体 ok=true）；
  `deploySelf` 先过门禁再安装（日志 precheck→install start→done，`mssqlDeployed=true`，回包带 precheck 报告）；
  `precheck{id:n9}` 未知节点报错，`deploy` 单节点照常拦截；数据目录无残留（仅 node_fp.txt）
- `cargo check` 通过（2 个 dead_code 警告，不影响）
- 双实例（18640 + 18642，均出厂状态）：A `create 生产集群/123456` → B 出码 → A `join` → 双边各 2 节点，B 纯靠 accept 同步采纳集群名+密码（`hasPassword=true`）；`auth` 对错码行为正确
- `deployNode n1` 异步置 `mssqlDeployed=true`；`backup.download` 回 base64+sha256；`cluster.create` 短密码拦截
- 控制台 `npm run build` 通过（新导航：集群管理/备份文件/系统配置）
