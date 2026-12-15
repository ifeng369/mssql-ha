# ha-agent /rpc 接口契约（console ↔ agent，V0.7 新增 docker 安装模式；dry-run 已冒烟，真容器待 Docker 就绪后跑）

传输：`POST http://127.0.0.1:18630/rpc` / Tauri `invoke('rpc')`
请求：`{"method":"...","params":{...}}`，成功直接回结果，失败回 `{"error":"..."}`。
字段统一 `camelCase`（与 `ha-console/web/src/types.ts` 对齐）。

| method | params | 返回 | 说明 |
|---|---|---|---|
| `app.info` | — | `{version,os,maximized}` | 控制台初始化 |
| `cluster.status` | — | `ClusterStatus` | 轮询/展示主备/VIP/term；含 `clusterName/hasPassword` |
| `cluster.discover` | — | `HaNode[]` | 已配对节点；自动发现走 UDP 广播 :18631 + mDNS（见下） |
| `cluster.create` | `{name,password,saUser?,saPassword?}` | `ClusterStatus` | 建空集群/认领：已弃用验证码，出厂态（`clusterId` 空）可被局域网直接认领；非出厂态仅回环可调。名称非空、密码(≥4位sha256)落盘 `cluster.json`，`hasPassword=true`。要求本机 SQL 端口可连（否则 `数据库未运行：…`），随后自动初始化本机 MSSQL 的 Ha 用户（`ha_admin`，密码=集群密码，见 join 的 ensure 语义），失败即拒绝创建、不落盘 |
| `cluster.auth` | `{password,ip?}` | `{ok}` | 本机发起；带 ip 转发目标集群 agent 校验（入口选集群用），回环同端口走本地 |
| `cluster.scanLan` | — | `ClusterBrief[]` | 本机发起；扫描所在/24网段:18630，首条为本机(isSelf)，TCP 逐地址兜底 |
| `cluster.probe` | `{ip}` | `ClusterBrief` | 本机发起；手动地址抓一次对端 status（host[:port]） |
| `cluster.join` | `{ip,password,saUser?,saPassword?}` | `ClusterStatus` | `ip` 可写 `host` 或 `host:port`；已弃用验证码——回环同端口本地初始化，其余转发被控端 `cluster.accept`，双边登记。`password` 是集群密码（明文，仅内存），也是被加节点自动初始化数据库时 Ha 用户（固定 `ha_admin`）的密码——控制端无需填库账号。目标机先查本机 SQL 端口（`MSSQL_PORT`，缺省1433）是否可连，不通即报 `数据库未运行：…`；再走 ensure：有 ha_admin 则验、密码不对则改、没有则新建+授 sysadmin，最后复验；特权通道三层降级——先在容器内用 SA 环境变量 / Win 原生 `sqlcmd -E` 修库，再回落 `saPassword` 参数，再回落 agent 环境变量 `MSSQL_SA_PASSWORD`；都没有则返回 `NEED_SA|<原因>`，界面提示补填 SA 账户(`saUser`，默认 sa)与密码后重试。初始化不过即拒绝加入，密码只进内存不落盘不记日志；结果进双方节点 `mssql[]`（含 `mssqlCheckedAt`/`dbRunning`）。加入成功后双向同步集群配置（名/密码哈希/备份计划，高 version 为准；被加入方仅出厂默认时采纳，防双集群误合并）；远程转发超时 180s（含验库） |
| `cluster.accept` | `{node,clusterId,...,password,saUser?,saPassword?}` | `{node,clusterId,clusterName,passwordHash,plan,mssql}` | 被控端入口（局域网可调，无需验证码）：先查本机 SQL 端口可连，再用 `password` 初始化自家 Ha 用户（语义同 join），登记对端（地址以TCP对端为准），回告自家节点（含 `mssql[]` 初始化结果）+集群配置+备份计划 |
| `cluster.nodeHealth` | — | `{ok,version,dbRunning,mssqlDeployed,mssqlVersion,mssqlCheckedAt,phase,clusterId,clusterName}` | 节点间心跳（10s 一轮，`spawn_peer_watch`），不含任何密码；控制台据此显示“离线 / 数据库未运行 / 未就绪” |
| `cluster.verifySelf` | `{password,saUser?,saPassword?}` | `{node,mssql[],dbRunning}` | 目标节点自校验并初始化：非出厂、密码哈希匹配、SQL 可连后才建/修 `ha_admin`；写 `mssqlDeployed/mssqlVersion/mssqlCheckedAt/dbRunning` 并 `persist_nodes`。供 `verifyNode` 转发调用 |
| `cluster.verifyNode` | `{ip,password,saUser?,saPassword?}` | `{node,mssql[],dbRunning}` | 控制台“初始化节点”入口（当前连接 agent 执行）：`ip` 是自己则本地 `verify_self`，否则转发目标 `cluster.verifySelf`（180s），成功把结论回写本地节点表。目标不在线报 `无法连接节点 …`，库没起报 `数据库未运行：…` |
| `cluster.mssqlSetup` | `{login?,password,port?,saPassword?}` | `MssqlSetupReport{ok,steps[],login?}` | 手动装好的 MSSQL 自动配置（当前连接的 agent 本机执行）：容器模式跳过系统配置直接 ensure 指定登录（同 join 语义；建账户/改密码要当前 SA 密码，现填 `saPassword` 优先、空则回落 `MSSQL_SA_PASSWORD` 环境变量，都只进内存）；Win 原生走注册表开混合验证+TCP→重启服务→`sqlcmd -E` 设密码（login=sa 则开 SA；其它名则新建 SQL 登录+授 sysadmin，SA 不动）→netsh 放行→验登录；Linux 仅 sa 走 mssql-conf，非 sa 只验现成。Ha用户缺省 ha_admin（≤128字符），密码≥8位只进内存不记日志；逐项上报，登录验证通过才 ok |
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
LAN 内更新包分发与 `join/accept` 同级信任，包完整性靠 SHA256 保证。
节点状态派生（V1.0 五档）：`!online`→离线，`dbRunning===false`→数据库未运行，`!mssqlDeployed`→未就绪，
`phase==='operational'`→在线，否则已就绪。节点重装库后由“初始化节点”重新验证（先自动，自动失败再填数据库账号密码重试）。
发现规则（V1.0）：已加入集群的 agent 不再发布 mDNS、不应答 UDP 广播，控制端入口改为“扫描 VIP”（已知集群记忆 `mssqlha.knownClusters` 按 VIP/节点地址探活），扫不到即展示“新建空集群”表单。

环境变量：`HA_SELF_IP` 优先作为本机身份（多网卡指定/单机多开联调），否则自动取本机出站网卡 IP。

入口流程（V1.0）：控制台启动落在 gate（默认路由 `#/select`）→ 按已知集群 VIP/节点地址并发 `probe`（`mssqlha.knownClusters`）→ 扫不到自动展示“新建空集群”表单（名称/密码/首个节点，节点来自 `scanOnline` 中 `factory=true` 的未入集群 agent 或手动地址）→
点集群 → 有密码弹密码框（`auth{password,ip}` 经本机 agent 转发目标校验）→ `set_agent_target(ip)` 切换管理目标 →
`enterCluster` 拉该集群 status/plan/files/logs → 进 `#/cluster`。管理页无密码门禁，未选集群直进会被打回 gate。
Tauri 新增 `set_agent_target` 命令（host[:port] 校验，缺省 18630），`rpc` 转发到当前目标；浏览器 mock 环境 `setTarget` 为空操作。

单机多开联调注意：同机多实例共享 `%LOCALAPPDATA%\MssqlHA` 数据目录（cluster.json/plan.json/node_fp.txt），
`scanLan` 只扫 `:18630` 默认端口，非默认端口实例需 `probe 127.0.0.1:端口` 手动添加；真机部署每机独立目录，无此问题。

UDP 广播发现（V0.8，已实现；单播验证通过，跨机广播待 VM 换新版 agent 后验）：
agent 常驻 `src/discover.rs` 应答 UDP `:18631`，请求 `MSSQLHA_DISCOVER/1` 开头，回包 JSON
`{proto,ip,port,clusterName,hasPassword,phase,nodeCount,factory,agentVersion}`；同机多开 bind 失败只记日志。
Tauri `scan_online` 改定向广播：按本机各网段算广播地址发一包，1.5s 收包（去重+isSelf+本机多端口直连保留）。
注意：Windows 防火墙需放行入站 UDP 18631（已加 `MSSQLHA-agent-discover` 规则）；Windows 不回环本机发出的定向广播，
单机自发自收测不出，必须两台同网段机器验证（本机单播 127.0.0.1:18631 回包正常，逻辑已确认）。

mDNS 发现（V0.8，已实现；同机发布+浏览已验证，跨机待 VM 换新版 agent 后验）：
依赖 `mdns-sd 0.22`（纯 Rust，Win/Linux 通吃）。agent `spawn_mdns` 注册 `_mssqlha._tcp.local.`，
实例名 `mssqlha-{IP段横杠}-{端口}`（hostname 不可靠时用 IP，保证唯一），TXT 短键
`cn/cid/pw/ph/nn/fac/ver`（集群名/集群ID/有无密码/phase/节点数/是否出厂/agent版本），30 秒自检变化重注册。
Tauri `scan_online` 内 `spawn_blocking` 浏览 2.5 秒，与广播/本机直连结果合并去重。
同机验证：`cargo run --example mdns_probe` 命中 1 条（192.168.16.17:18630，fac=1）。
注意：系统自带解析（Resolve-DnsName/nslookup）看不见该记录（疑入站 UDP 5353 被防火墙拦），以自家扫描结果为准。

MSSQL 安装与 precheck（已删除）：`cluster.deploy/precheck/deployNode/deploySelf`、`precheck.rs`、
`mssql.rs` 安装部分（InstallConfig/run_install/原生安装/dry-run）已整体删除，不再自动装库。
模式探测环境变量保留（查找与验证用）：`MSSQL_INSTALL_MODE=docker|podman|native|auto`（默认 auto：运行时可用即按容器找，否则按原生直连）、
`MSSQL_CONTAINER_RUNTIME=docker|podman`（默认 docker）；其余安装变量（DRYRUN/MEDIA_DIR/PID/TIMEOUT/IMAGE/NAME/DATA_HOST_DIR）已失效。

MSSQL 自动配置（`cluster.mssqlSetup`，走 `ha-agent/src/setup.rs`）：只配不装，要求目标机已有实例。
容器模式：账户/TCP 出厂即开，跳过系统配置，直接按端口反查容器 ensure 指定登录（没有则建、有则验、密码不对则改；建/改需 agent 环境变量 `MSSQL_SA_PASSWORD` 提供 SA，未设则只能验不能修）。
Win 原生：`sqlcmd -?` 探测 → `Get-Service MSSQL*` 取服务名 → 注册表实例 ID（Instance Names）→
`LoginMode=2`（混合验证）→ `SuperSocketNetLib\Tcp\Enabled=1` + IPAll 固定端口（清动态端口）→
`Restart-Service` → `sqlcmd -E`（login=sa：`ALTER LOGIN sa …; ALTER LOGIN sa ENABLE;`；其它名：`CREATE LOGIN [名] …; ALTER SERVER ROLE sysadmin ADD MEMBER [名];`，标识符方括号转义，SA 不动）→
`netsh` 放行（幂等，先删同名规则）→ `verify_mssql` 按Ha用户验登录。缺 sqlcmd 即中止（提示装 mssql-tools）。
Linux 原生：先按Ha用户直验（已可用则跳过）；sa 失败才走 `mssql-conf set-sa-password`（stdin 管道喂两次确认）+ `systemctl restart`；非 sa 不存在则报错，不乱动 SA。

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
