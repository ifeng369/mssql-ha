# MSSQL 多机高可用方案（3节点 / 同局域网 / Win任意版+Linux / 自研客户端）

> 状态：方案稿 V2.0 | 适用：最少3台，同局域网同网段，无需 WinServer，Win10/11 + Linux 混搭
> 目标：客户端自动协商网关IP与MSSQL主实例，从库只读同步，丢失/中断最小，自动备份且节点间一致
> 技术：`ha-agent` 后台服务 + `ha-console` 管理控制台（Tauri + Vue3 + TDesign Vue-Next）

---

## 1. 总览

每台 DB 机部署相同组件：`MSSQL + ha-agent`。运维人员在任意一台（或运维电脑）打开 `ha-console` 做配对、部署、运维。

```
App 读写 -> VIP_RW 192.168.1.100:1433 -> Primary (可写)
App 只读 -> VIP_RO 192.168.1.101:1433 -> Secondary (只读轮询)

Node-A ──┐
Node-B ──┼─ ha-agent ×3 (Raft选主/VIP/同步/备份) + MSSQL ×3
Node-C ──┘
         └─ ha-console (Tauri+TDesign, 配对/部署/运维，不参与选主)
```

应用连接串改一次，之后主从切换、备份、扩容对业务透明。

为什么自研：原生 AlwaysOn AG 强制 `WSFC/Pacemaker + WinServer + Enterprise`，与“不限Win版本+Linux混搭”冲突。故用 `事务复制+高频日志传送 + 自研选主+VIP漂移` 在应用层实现同等效果，代价是异步秒级 RPO。

---

## 2. 角色与阶段状态机

```
[未配对] --发现+验证码--> [已配对待部署] --操作端一键部署/三端齐开--> [部署中] --全成功--> [运维中]
                                                |                               |
                                                └──────────失败回滚──────────────┘
```

| 阶段 | 定义 | 能做什么 |
|---|---|---|
| 未配对 | agent 刚装完，只监听配对端口，未加入任何集群 | 本机生成配对码，等待被发现 |
| 已配对待部署 | 已加入 cluster_id，证书已交换，DB 未动 | 改备份计划、预检、等待“开始部署” |
| 部署中 | 联合部署屏障已触发，并行执行 | 不允许改计划/切换主 |
| 运维中 | 高可用正常运行 | 选主、切换、备份、监控、手动运维 |

任何节点重装/替换，都回到“未配对”重新走配对流程。

---

## 3. 配对连接功能（新增）

### 3.1 设计原则

1. 操作端只有一台（第一台发起配对的 console 即 Operator），其他端为 Member。
2. 零信任局域网：发现可公开，加入必须 `6位验证码 + 一次性 + 5分钟过期 + 双向证书交换`。
3. `ha-agent` 本体无 GUI，被控端的验证码通过本机可信通道获取，不走网络明文。

### 3.2 发现（Operator 发起）

三种方式并存，TDesign 向导页 `集群 > 添加节点`：

| 方式 | 实现 | 说明 |
|---|---|---|
| 自动发现（推荐） | Agent 默认开启 mDNS `_mssqlha._tcp.local` + UDP 18631 广播 `hostname/ip/version/state` | 同网段免输 IP，列表自动出现未配对节点 |
| 手动添加 | 输入 `IP:18630` 直连 `GET /agent/info` | 跨网段/广播被禁时用 |
| 扫码/复制 | 被控端 `ha-console 本机页` 显示 `ha://join?ip=&fp=` | 远程协助时用 |

发现只返回：`hostname, os, ip, agent_version, mssql_version, state=unpaired`，不返回敏感信息。

### 3.3 验证码配对（核心防冒充）

时序：

```
Member本机: ha-agent pair-code / 打开本机console“配对码”页
  -> 生成 6位数字码 (有效5min, 单次有效, 本机127.0.0.1才能看)
  -> Member 口头/IM 告诉 Operator
Operator: console输入 IP+6位码 -> POST /cluster/join {code}
  -> Leader验证 code+指纹 -> 交换 mTLS 证书 -> 下发 cluster_id+节点列表
  -> Member 状态变为 paired, Operator 列表显示“待部署”
```

实现细节：

* 验证码：`crypto/rand 6位，bcrypt存hash，5分钟过期，错3次锁定1分钟`。
* 无 GUI 的 Headless 取码：
  * `ha-agent pair-code` CLI（需本机管理员/root）。
  * `http://127.0.0.1:18630/pair-code`（仅回环监听，外网连不上）。
  * 本机 `ha-console` 托盘页“一键显示配对码”（调回环接口）。
* 证书：配对成功后 CA（Operator 端 agent 生成）签发各节点 `mTLS 证书`，后续 Raft/gRPC/文件同步全走 mTLS，验证码即废。
* 防重放：code 绑定 `node_fp(机器指纹+首次启动UUID)`，换机器码失效。

### 3.4 由操作端开始、所有端共同部署

Operator 在 console 点 `开始部署`（TDesign 二次确认弹窗）：

```
Operator -> Leader: POST /cluster/deploy {plan_version}
Leader -> 全员: barrier(epoch=N, steps=[precheck,mssql,/admin/repl,vip,backup])
Node-A/B/C 并行执行，每步回 ACK，任一步失败全网回滚到 paired
全成功 -> 状态切 operational -> 进入运维阶段
```

* 部署屏障 epoch 递增，乱序/重复包丢弃，防止点两次导致双跑。
* 任一端离线：部署拒绝启动，提示先补配对，保证“三端齐开”。
* 部署内容见 §4，进度在 console 三列并排实时显示（TDesign Steps + Log 流水）。

---

## 4. 联合部署内容（一键，幂等可重跑）

1. **预检：** MSSQL 连通性、版本/Edition（Express 告警只能做备）、磁盘>2×DB、NTP 时钟偏<3s、1433/18630/VIP 可用、管理员权限。
2. **MSSQL 初始化：** 建库（若无）、建 `repl` 专用账号、心跳表 `dbo.__ha_heartbeat(id,utctime,lsn)`、发布/订阅账号权限（订阅端只给 `db_datareader`）。
3. **同步搭建：** 主通道事务复制（发布+分发+订阅快照初始化），备通道日志传送作业（10s），表无主键则告警并自动加 `ROWGUIDCOL` 或降级为日志传送。
4. **VIP+代理：** 下发 `vip_rw/ro`，预配 /32，启动 1433/1434 透明代理，免费 ARP 演练一次。
5. **备份初始化：** 下发备份计划 v1（见 §6），Primary 立刻做一次 FULL 基准并推送全网，生成首个 manifest。
6. **选主启动：** 启动 Raft，首轮按 LSN 最大者为 Primary，抢 VIP，对外服务。

---

## 5. 运行时高可用（运维阶段）

* **健康：** 1s 一次 `TCP+SELECT 1+心跳表延迟`，连续 3 失败判死。
* **选主：** Raft，quorum=2，心跳 1s、超时 3~5s、租约 6s。按 `max(last_lsn)` 升主，丢失窗口=复制延迟（局域网 1~3s）。
* **切换：** `探测3s + 选举3s + RESTORE WITH RECOVERY 5~10s + 抢VIP/ARP 3s`，RTO 15~30s。应用侧加 `ConnectRetryCount=3` 即可自动重连。
* **Fencing：** 老主发现 term 落后，`SET READ_ONLY + KILL + 放VIP` 自降为备，再追赶，不抢回，防脑裂和抖荡。
* **读写分离：** `.100` 只到 Primary，`.101` 到健康备机轮询，故障机自动摘除。

RPO/RTO 目标：Standard/Developer 版 `RPO 2~5s / RTO <30s`；纯 Express 版（无事务复制）`RPO 10~30s`。

---

## 6. 自动备份：计划同步 + 文件同步

### 6.1 只有 Primary 跑，但计划全网同版

计划本身是一条 Raft 日志，`version+sha` 为准：

```json
{"plan_id":"bizdb-01","version":18,"full_cron":"0 2 * * *","diff_hours":4,
 "log_sec":10,"retain":{"full":7,"diff":12,"log":288},"bandwidth_mbps":200}
```

* 任意 console 改计划 -> 转发 Leader -> `version+1` 广播 -> 2 票 ACK 才生效，全网热加载。
* 执行记录 `last_run{full_time,last_log_lsn}` 也同步，新主接管时该补补、该跳跳，不重不漏。
* 非 Leader 到点不执行，只有备份租约持有者能 `BACKUP`，防双写。

### 6.2 备完即推，节点间文件一致

```
Primary BACKUP -> 本地落盘 -> CHECKSUM -> 4MB chunk+sha256
  -> gRPC 流式并行推另两台（限速、断点续传） -> 备机校验rename -> ACK
  -> manifest.json 更新并广播 -> 2台ACK=成功
```

* LOG 每 10s 小文件秒推，FULL 大文件后台限速推，不阻塞业务。
* 一致性以 `manifest sha` 为准，每 10min 对账，缺拉多删；保留删除走广播各节点同删。
* 每周日备机用本地文件 `VERIFYONLY + 真还原演练`，证明备机副本可用。
* 磁盘 <20% 停收 FULL 并告警，保 DB 优先。

---

## 7. 管理控制台（Tauri + TDesign Vue-Next）

`ha-console` 不参与选主，只调 Agent API，可装任意节点或运维电脑。

* 技术：`Tauri 2 + Vite + Vue3 + tdesign-vue-next`，深色/浅色跟随，Tauri 后端只做 `invoke -> http://agent:18630` 转发 + WebSocket 订阅。
* 页面：
  * `集群向导`：发现列表 / 手动添加 / 输入验证码 / 待部署清单 / 一键部署 + 三列进度。
  * `概览`：主备角色、VIP 持有、Raft term、复制 LAG、告警。
  * `备份计划`：cron/保留/限速表单，显示 version，改一台即全网生效。
  * `备份文件`：多节点 manifest 对账表，缺失/校验失败标红，一键补拉。
  * `运维`：手动切换、只读验证、日志流水、NTP/磁盘预检。

---

## 8. 接口与端口（局域网）

| 端口 | 用途 |
|---|---|
| 1433/1434 | MSSQL / Agent 透明代理 |
| 18630 TCP | Agent API+gRPC(mTLS)：/agent/info, /pair-code(仅回环), /cluster/join, /cluster/deploy, /status, /failover, manifest/sync |
| 18631 UDP | LAN 广播发现；mDNS `_mssqlha._tcp` |
| 192.168.1.100/.101 | VIP_RW / VIP_RO（同子网 ARP 漂移） |

Win 用 `netsh + 免费ARP`，Linux 用 `ip addr + arping -U`，VIP 预配 /32 抢占最快。

---

## 9. 安全与边界

* 配对前无密钥，配对后全 mTLS；验证码一次一废；证书轮换由 Leader 发起。
* Express 不能做发布端，混用 Express 时自动降级为纯日志传送并在 UI 明示 RPO 放大。
* 2 台在线时只保服务不做自动升主 extremes？本方案要求 3 台，quorum=2，单台故障自动切，双台故障保数据只读等人工。

---

## 10. 落地顺序

1. agent：健康+Raft+VIP+代理+配对/发现/mTLS。
2. 同步：事务复制+日志传送+LSN 选主+Fencing。
3. 备份：计划 Raft 同步+文件 chunk 同步+manifest 对账+演练。
4. console（Tauri+TDesign）：配对向导 -> 部署屏障页 -> 运维页。
5. 联调：断主/断网/断电/大事务/磁盘满 5 项演练，全过才上线。



控制端  菜单  集群配对 改成 集群管理 显示 集群 节点列表 顶上 创建集群 , 加入节点 按钮。创建集群 点击弹窗 集群名称  密码 字段 提交后保存集群配置 到当前 后续加入了其他节点把配置同步。加入节点  弹窗  本机验证码：xxx   客户端：自发性的 客户端 后面 按钮 加入，点击加入 输入验证码 加入集群，加入成功后 同步集群配置，控制台启动后 自发现 主节点，选择后 需要输入密码 成功后进入集群管理，节点列表 显示 状态 未就绪/离线/在线  未就绪mssql 后面 操作列 显示 部署 按钮
集群概述  不要了 功能 全部放到 集群管理，集群管理用 现在的 系统设置的图标

备份计划 菜单 改成  系统配置 里面包含 备份计划  运行日志 。
备份文件 用表格显示 支持下载