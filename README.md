# MssqlHA

MssqlHA 是一套面向 SQL Server 的自建高可用方案，由两部分组成：

- **`ha-agent`**：运行在数据库节点上的无界面 Agent（Rust），负责节点发现、集群管理、SQL Server 初始化、主从角色/VIP 管理、日志同步、备份与恢复、维护计划等。
- **`ha-console`**：Windows 控制端（Tauri 2 + Vue 3 + TDesign），用于创建/加入集群、部署节点、切换主从、管理备份恢复和维护计划。

典型部署至少需要 **3 台同一局域网、同一网段的数据库节点**，每台节点运行 `ha-agent` 和 SQL Server，通过两个 VIP 对外提供服务：

- `VIP_RW:1433` → 当前主库实例端口
- `VIP_RO:1433` → 当前只读备库实例端口
- `VIP:18630` → 当前节点的 Agent HTTPS RPC

> 原始设计说明见 [mssql-ha-solution.md](mssql-ha-solution.md)。实际功能、参数和部署限制以下文及当前代码为准。

---

## 功能概览

- 集群管理：创建集群、加入节点、退出/停止集群、手动切换主库、设置 VIP/掩码/网关。
- 节点与实例管理：自动发现节点和未加入的 SQL Server 实例（本机 SQL Server、Docker/Podman 容器实例），初始化 `ha_sys`/`ha_admin` 账号。
- VIP 管理：节点网卡绑定/解绑 `VIP_RW`、`VIP_RO`；内置代理转发 `VIP:1433` 和 `VIP:18630`。
- 数据同步：日志同步、同步状态/延迟查看、全量重建、暂停/启动同步。
- 备份与恢复：手动全量/日志备份、备份文件列表/下载/删除、保留清理、基于全量+日志链恢复到新数据库（PITR）。
- 维护计划：数据备份、索引维护、日志维护、DBCC 完整性检查、备份校验、过期清理，支持定时和手动立即执行。
- 账号管理：管理 `ha_sys`、`ha_admin` 以及自定义数据库账号和只读/读写权限。
- 运行日志：按分类、级别、关键字筛选和分页查看。
- 在线更新：控制端检查/更新自身，或向在线 Agent 分发更新（需要同目录存在 `ha-updater`）。
- **传输安全**：Agent RPC 使用 HTTPS 自签证书，客户端首次连接以 TOFU 记录证书指纹，后续指纹变化一律拒绝连接；RPC 在设置集群密码后要求 Bearer Token。VIP 故障切换后如证书变化，需确认后手动清除旧 pin 并重连。

---

## 支持矩阵

| 宿主机 | SQL Server 部署方式 | Agent 部署方式 | 支持情况 |
|---|---|---|---|
| Windows 10/11 x64 | 原生 SQL Server 服务 | Windows 原生 Agent（SCM 服务或前台 `serve`） | 支持（推荐 Windows 方案） |
| Windows 10/11 x64 | Docker Desktop / Podman 容器中的 SQL Server | Windows 原生 Agent + Podman/Docker CLI | 支持，设置 `MSSQL_INSTALL_MODE=podman\|docker` |
| Linux | 原生 SQL Server | Linux 原生 Agent（systemd 或前台 `serve`） | 支持 |
| Linux | Docker/Podman 容器中的 SQL Server | Linux 原生 Agent | 支持 |
| Linux | Docker/Podman 容器中的 SQL Server | **Linux rootful 容器 Agent**（`--network host --cap-add NET_ADMIN`） | 支持，按“Linux 容器部署”章节配置 |
| Windows（WSL2 / Docker Desktop / Podman machine） | 任意 | **Windows 容器中的 Agent** | **不支持**。当前 Agent 检测到容器内 + Windows/WSL 内核会打印提示并以退出码 1 退出，请改用 Windows 原生 Agent |
| Linux rootless 容器 | 任意 | 容器 Agent | 可以运行基础功能，但**无法绑定/漂移宿主机 VIP**，不能作为生产高可用 VIP 方案 |

控制端发布包为 **Windows x64** 安装程序，单实例运行；再次启动时会激活已有窗口。

---

## 目录结构

```text
.
├─ ha-agent/                  # Rust Agent（ha-agent、ha-updater）
├─ ha-console/                # Tauri 控制端
│  ├─ src-tauri/              # 控制端 Rust 后端
│  └─ web/                    # Vue 3 + TDesign 前端
├─ Dockerfile                 # Linux 容器 Agent 镜像（仅 Linux 宿主机使用）
├─ docker-compose.yml         # Linux 容器 Agent Compose 示例
├─ .dockerignore
├─ .github/workflows/release.yml   # tag 触发的 Windows/Linux 发布流程
├─ .github/scripts/sync-version.mjs # 按 tag 同步全项目版本号
└─ mssql-ha-solution.md       # 设计稿
```

---

## 环境要求

### 节点

- 建议至少 **3 个节点**，同一二层局域网、同一子网，节点 IP 固定且互通。
- 每个节点有可用的 SQL Server 实例（原生或容器），开启 TCP 连接和 SQL 身份验证。
- 首次初始化的 SQL Server 需要可用的 `sa` 凭据（或 Windows 原生 SQL Server 的当前 Windows 管理身份）。
- `VIP_RW`、`VIP_RO` 必须是同网段内**未被占用**的两个 IPv4 地址，不能是节点自身 IP、回环地址或广播地址。
- 各节点时间同步（NTP/Windows 时间服务）。
- 节点管理员/root 权限：
  - Windows：安装服务、写 SQL Server 注册表/服务、绑定 VIP、配置防火墙。
  - Linux：systemd 安装、`mssql-conf`/服务操作、netlink 绑定 VIP、容器绑定宿主 VIP（`NET_ADMIN`）。
- 节点间互相放行 Agent 和 SQL 所需端口。

### 端口

| 端口/协议 | 用途 | 说明 |
|---|---|---|
| `18630/TCP` | Agent HTTPS RPC | 控制端连接节点 IP 或 VIP 的 `/rpc`；`VIP:18630` 由 Agent 代理到本机 Agent 实际端口，默认固定 18630 |
| `18631/UDP` | 局域网发现广播 | 控制端/节点广播发现、集群与可加入实例扫描；被网络阻断时可手动输入地址或通过 TCP 探测本机 Agent |
| `1433/TCP`（及实例实际端口） | SQL Server / VIP SQL 代理 | 每个 SQL 实例使用自己的宿主机端口（例如 1433/1434/1435）；`VIP_RW:1433`、`VIP_RO:1433` 由 Agent 转发到本机实例端口 |
| `5353/UDP` | mDNS | 未加入集群/工厂节点通过 `_mssqlha._tcp.local.` 发布发现信息，可选放行 |

> 防火墙需同时允许节点 IP 之间以及 VIP 地址上的 `1433/TCP`、`18630/TCP`、`18631/UDP`。Windows 原生 Agent 在数据库初始化时还会创建 `MSSQLHA-<端口>` 的入站放行规则；Linux 侧 Agent 不会自动修改宿主机防火墙，需自行放行。

### Linux 运行依赖

发布版压缩包内的 `ha-agent` 动态链接系统 OpenSSL，常见 Debian/Ubuntu 最小依赖：

```bash
sudo apt-get update
sudo apt-get install -y ca-certificates libssl3
```

RHEL 系可使用系统自带的 `openssl-libs`/`ca-certificates`。

---

## 发布产物

从 GitHub Releases 下载与部署方式对应的文件：

| 文件 | 用途 |
|---|---|
| `MssqlHA_Agent_<version>_x64-setup.exe` | Windows Agent 安装包，自动安装并启动 `MssqlHAAgent` 服务 |
| `ha-agent-windows-x64.exe` | Windows 原生 Agent（手动部署/在线更新使用） |
| `ha-updater.exe` | Windows 更新器，放在 Agent 同目录 |
| `MssqlHA_Console_<version>_x64-setup.exe` | Windows 控制端安装包 |
| `ha-agent-linux-x64` / `ha-updater-linux-x64` | Linux 原生 Agent / 更新器裸二进制（在线更新与手动部署使用） |
| `MssqlHA_Agent_<version>_linux_x64.tar.gz` | Linux Agent 压缩包，内含 `ha-agent` 与 `ha-updater` |
| `latest.json` | 控制端/Agent 在线更新清单（含 `agent`、`updater`、`console` 与多平台 `agents.windows` / `agents.linux`） |
| 源码构建产物/容器镜像 | 由 `Dockerfile` 自行构建 |

> Windows 的 `ha-agent-windows-x64.exe` 与 `ha-updater.exe` 仍保留发布，用于 `latest.json` 在线更新和手动部署；全新安装建议直接使用 `MssqlHA_Agent_<version>_x64-setup.exe`。
> 原生 Agent 的内置更新要求 `ha-updater`（Windows 为 `ha-updater.exe`，Linux 为 `ha-updater`）与 Agent 可执行文件位于同一目录。容器部署建议直接重建镜像升级，不使用在线替换。

---

## Windows 原生 Agent 部署（推荐 Windows 使用）

以下命令在**管理员 PowerShell**中执行。示例将二进制重命名为 `ha-agent.exe`。

### 1. 使用安装包（推荐）

下载 `MssqlHA_Agent_<version>_x64-setup.exe`，右键选择“以管理员身份运行”（会触发 UAC）。安装程序会：

- 将 `ha-agent.exe`、`ha-updater.exe` 安装到 `C:\Program Files\MssqlHA Agent`；
- 自动执行 `ha-agent.exe install --port 18630`，创建并启动开机自启服务 `MssqlHAAgent`；
- 覆盖安装前停止旧服务，卸载时停止并删除服务；
- 保留 `%LOCALAPPDATA%\MssqlHA\agent` 数据目录，卸载不会删除集群数据、证书和备份。

安装后可执行 `Get-Service MssqlHAAgent` 确认服务处于 `Running`。如果 SQL Server 运行在容器中，仍需按下文将 `MSSQL_INSTALL_MODE`、`MSSQL_CONTAINER_RUNTIME` 等配置为系统环境变量后重启服务。

### 2. 前台方式（便于调试、使用当前终端环境变量）

```powershell
$env:MSSQLHA_DATA_DIR = "$env:LOCALAPPDATA\MssqlHA\agent"

# 仅当 SQL Server 运行在 Docker/Podman 容器中时设置：
$env:MSSQL_INSTALL_MODE = "podman"          # 或 docker
$env:MSSQL_CONTAINER_RUNTIME = "podman"     # 或 docker

.\ha-agent.exe serve --port 18630 --data-dir "$env:LOCALAPPDATA\MssqlHA\agent"
```

默认行为：

- 只允许一个 Agent 实例运行；重复启动会报错退出。
- 同时监听 `127.0.0.1:18630` 和本机检测到的节点 IP:18630；节点 IP 可通过 `HA_SELF_IP` 指定。
- 正常停止（`Ctrl+C` / SIGTERM / 服务停止）会主动清理本机 VIP。
- 日志输出到控制台，同时运行日志会写入数据目录。

### 3. 手动安装为 Windows 服务（推荐长期运行）

```powershell
# 安装、启动并设置开机自启
.\ha-agent.exe install --port 18630

# 查看/重启/卸载
Get-Service MssqlHAAgent
Restart-Service MssqlHAAgent
Stop-Service MssqlHAAgent
.\ha-agent.exe uninstall

# 本机配置摘要（打印数据目录中的 cluster.json）
.\ha-agent.exe status
```

说明：

- 服务名固定为 `MssqlHAAgent`，启动命令会自动带上安装时的 `--data-dir`。
- 服务默认使用安装用户的数据目录：`%LOCALAPPDATA%\MssqlHA\agent`。安装前可通过 `MSSQLHA_DATA_DIR` 改变数据目录；切换数据目录或用户前请先 `Stop-Service` 并 `uninstall` 再重新安装。
- **服务不会继承当前 PowerShell 的临时环境变量**。若 SQL Server 在容器中，需把 `MSSQL_INSTALL_MODE`、`MSSQL_CONTAINER_RUNTIME`、可选的 `MSSQL_SA_PASSWORD`、`HA_SELF_IP` 配置为系统环境变量（管理员 `setx /M`，设置后重启服务或主机）再启动服务。也可以写入服务专属 `Environment` 注册表值（`REG_MULTI_SZ`），重启 `MssqlHAAgent` 后生效：

  ```powershell
  New-ItemProperty -Path "HKLM:\SYSTEM\CurrentControlSet\Services\MssqlHAAgent" -Name Environment -PropertyType MultiString -Force -Value @(
    "MSSQL_INSTALL_MODE=podman",
    "MSSQL_CONTAINER_RUNTIME=podman",
    "MSSQLHA_DATA_DIR=C:\Users\<用户>\AppData\Local\MssqlHA\agent"
  )
  ```

  服务账户（LocalSystem）访问用户级 Podman machine 时通常还需提供该连接的 `CONTAINER_HOST` 与 `CONTAINER_SSHKEY`（从 `podman system connection list --format json` 读取 URI 和 Identity 路径），否则容器发现会失败。
- 服务停止会调用清理逻辑释放本机绑定的 VIP。
- 安装/卸载、配置 SQL Server、绑定 VIP 均需要管理员权限。

### 4. 防火墙放行

```powershell
New-NetFirewallRule -DisplayName "MssqlHA-Agent-18630" -Direction Inbound -Protocol TCP -LocalPort 18630 -Action Allow
New-NetFirewallRule -DisplayName "MssqlHA-Agent-18631" -Direction Inbound -Protocol UDP -LocalPort 18631 -Action Allow
```

SQL Server 的端口由初始化/部署流程放行；如 SQL 在容器中，请同时确保容器端口发布到宿主机 `127.0.0.1:<端口>` 且防火墙允许对应端口。

### 5. Windows 原生 Agent 管理容器化 SQL Server

Windows 原生 Agent 可以管理 Docker Desktop / Podman 中的 SQL Server 容器，但 Agent 本身仍以原生 Windows 程序运行：

```powershell
$env:MSSQL_INSTALL_MODE = "podman"       # Docker Desktop 用 docker
$env:MSSQL_CONTAINER_RUNTIME = "podman"  # Docker Desktop 用 docker
# 可选：
# $env:MSSQL_PORT = "1433"
# $env:MSSQL_SA_PASSWORD = "<SQL Server SA 密码>"
.\ha-agent.exe serve --port 18630
```

- 需要 PATH 中可用的 `docker` 或 `podman` CLI（以及数据目录中已持久化的凭据）。
- SQL Server 容器需将端口发布到宿主机 `127.0.0.1`，例如 `-p 127.0.0.1:1433:1433`、`-p 127.0.0.1:1434:1433`。
- Agent 通过 `docker/podman ps` 发现实例、`exec`/`cp` 处理容器内备份与同步文件，并通过容器 `inspect` 读取 SA 密码作为初始化凭据的兜底来源。
- 不要把 Agent 本身放到 Windows/WSL2 容器中运行；该方式已明确不支持。

---

## Linux 原生 Agent 部署

### 1. 安装二进制

```bash
tar -xzf MssqlHA_Agent_<version>_linux_x64.tar.gz
sudo install -m 0755 MssqlHA_Agent_<version>_linux_x64/ha-agent /usr/local/bin/ha-agent
sudo install -m 0755 MssqlHA_Agent_<version>_linux_x64/ha-updater /usr/local/bin/ha-updater
```

### 2. 前台启动

```bash
export MSSQLHA_DATA_DIR=/var/lib/mssql-ha
export MSSQL_INSTALL_MODE=podman        # 容器 SQL 时使用；原生 SQL 可留空或 native
export MSSQL_CONTAINER_RUNTIME=podman   # 容器 SQL 时使用；Docker 用 docker
sudo -E /usr/local/bin/ha-agent serve --port 18630 --data-dir /var/lib/mssql-ha
```

Linux 未设置 `HA_SELF_IP` 时，会优先按默认路由网卡解析本机 IPv4，再回退到 UDP 探测；多网卡或特殊路由环境请显式设置 `HA_SELF_IP=<节点局域网IP>`。

### 3. 安装为 systemd 服务

```bash
sudo MSSQLHA_DATA_DIR=/var/lib/mssql-ha /usr/local/bin/ha-agent install --port 18630
systemctl status mssqlha-agent
journalctl -u mssqlha-agent -f
sudo /usr/local/bin/ha-agent uninstall
```

说明：

- 生成 `/etc/systemd/system/mssqlha-agent.service`，以 root 运行，`ExecStart` 中固化 `--port` 和 `--data-dir`。
- 若 SQL Server 在容器中，安装命令不会自动把临时环境变量写入 unit。请创建 systemd drop-in 配置：

```bash
sudo mkdir -p /etc/systemd/system/mssqlha-agent.service.d
sudo tee /etc/systemd/system/mssqlha-agent.service.d/env.conf >/dev/null <<'EOF'
[Service]
Environment=MSSQLHA_DATA_DIR=/var/lib/mssql-ha
Environment=MSSQL_INSTALL_MODE=podman
Environment=MSSQL_CONTAINER_RUNTIME=podman
# 可选：Environment=MSSQL_SA_PASSWORD=<SQL Server SA 密码>
# 可选：Environment=HA_SELF_IP=192.168.1.11
EOF
sudo systemctl daemon-reload
sudo systemctl restart mssqlha-agent
```

- 原生 SQL Server 初始化依赖本机安装的 `mssql-server` 和 `/opt/mssql/bin/mssql-conf`；容器 SQL 请使用 `MSSQL_INSTALL_MODE=podman|docker` 并确保 SQL 端口可连通。
- Linux 上 Agent 使用 netlink 绑定/解绑 VIP，需要 root 或 `CAP_NET_ADMIN`（systemd 服务默认 root，满足要求）；同时需手动配置宿主机防火墙放行 `1433/TCP`、`18630/TCP`、`18631/UDP`。

---

## Linux 容器部署（方案 A）

> **仅支持 Linux 宿主机。** 不支持在 Windows 的 WSL2、Docker Desktop 或 Podman machine 中运行 Agent 容器；这类环境的容器内核带有 Windows/WSL 标记，`ha-agent` 会直接退出（exit 1）。Windows 请改用上面的原生 Agent。

方案 A 要求：

1. Linux 宿主机使用 **rootful Docker 或 rootful Podman**（rootless 无法操作宿主机网卡绑定 VIP）。
2. Agent 容器使用 `network_mode: host` 共享宿主机网络命名空间。
3. 添加 `NET_ADMIN` 能力，否则 netlink 绑定 VIP 会报 `RTNETLINK Operation not permitted`。
4. 挂载容器运行时 socket，使 Agent 能发现/读取 SQL 容器信息（SA 密码也可由 Agent 环境变量提供，但容器发现、`exec`/`cp` 仍需要 CLI/socket）。
5. SQL Server 容器端口必须在宿主机 `127.0.0.1:<端口>` 可访问（例如容器使用 host 网络，或使用 `-p 127.0.0.1:1433:1433` 发布端口）。
6. Agent 数据持久化到 `/data` 卷。

### 1. 快速启动（Docker 宿主机）

```bash
docker compose up -d --build
docker compose ps
docker logs -f mssqlha-agent
```

默认 Compose 配置：

- 服务名 `ha-agent`，容器名 `mssqlha-agent`
- 镜像 `mssqlha-agent:latest`（由根目录 `Dockerfile` 多阶段构建）
- `network_mode: host`、`cap_add: [NET_ADMIN]`、`restart: unless-stopped`
- 挂载 `/var/run/docker.sock:/var/run/docker.sock` 和命名卷 `mssqlha-agent-data:/data`
- 环境变量：`MSSQL_INSTALL_MODE=docker`、`MSSQL_CONTAINER_RUNTIME=docker`、`CONTAINER_HOST=unix:///var/run/docker.sock`、`MSSQLHA_DATA_DIR=/data`
- 命令：`serve --port 18630 --data-dir /data`

可选环境变量在项目根目录 `.env` 中设置，例如：

```dotenv
MSSQL_INSTALL_MODE=docker
MSSQL_CONTAINER_RUNTIME=docker
# 多网卡/特殊路由时指定节点实际 LAN IP；留空则自动检测
HA_SELF_IP=192.168.1.11
```

### 2. Podman 宿主机

编辑 `docker-compose.yml`，将宿主机 socket 路径改为 rootful Podman 的 socket（容器内路径保持 `/var/run/docker.sock`）：

```yaml
volumes:
  - /run/podman/podman.sock:/var/run/docker.sock
  - mssqlha-agent-data:/data
```

并在 `.env` 中设置：

```dotenv
MSSQL_INSTALL_MODE=podman
MSSQL_CONTAINER_RUNTIME=podman
# HA_SELF_IP=192.168.1.11
```

启动（使用已安装的 `podman compose` 或兼容 provider）：

```bash
podman compose up -d --build
podman ps
podman logs -f mssqlha-agent
```

### 3. 镜像构建参数（网络受限环境）

`Dockerfile` 支持通过 build-arg 替换基础镜像和 CLI 下载源：

- `RUST_IMAGE`：构建阶段 Rust 镜像，默认 `rust:1-bookworm`
- `RUNTIME_IMAGE`：运行阶段镜像，默认 `debian:bookworm-slim`
- `PODMAN_REMOTE_BASE`：Podman remote 下载基础地址，默认 `https://github.com/podman-container-tools/podman/releases/download`
- `DOCKER_CLI_BASE`：Docker 静态 CLI 下载基础地址，默认 `https://download.docker.com/linux/static/stable/x86_64`

示例：

```bash
docker build \
  --build-arg RUST_IMAGE=registry.example.com/library/rust:1-bookworm \
  --build-arg RUNTIME_IMAGE=registry.example.com/library/debian:bookworm-slim \
  --build-arg PODMAN_REMOTE_BASE=https://mirror.example.com/podman/releases/download \
  --build-arg DOCKER_CLI_BASE=https://mirror.example.com/docker/linux/static/stable/x86_64 \
  -t mssqlha-agent:latest .
docker compose up -d
```

镜像内包含：

- `/usr/local/bin/ha-agent`
- `/usr/local/bin/podman-remote` 及 `/usr/local/bin/podman` 软链接
- `/usr/local/bin/docker`
- `ca-certificates`、OpenSSL 运行库

### 4. 容器内 SQL Server 示例

同一台 Linux 宿主机部署多个 SQL Server 实例时，为每个实例发布不同的宿主机端口，并只绑定本机回环地址，由 host 网络中的 Agent 访问 `127.0.0.1:<端口>`：

```bash
docker run -d --name sql01 --restart unless-stopped \
  -p 127.0.0.1:1433:1433 \
  -e ACCEPT_EULA=Y \
  -e MSSQL_SA_PASSWORD='<StrongPassword>' \
  mcr.microsoft.com/mssql/server:2022-latest

docker run -d --name sql02 --restart unless-stopped \
  -p 127.0.0.1:1434:1433 \
  -e ACCEPT_EULA=Y \
  -e MSSQL_SA_PASSWORD='<StrongPassword>' \
  mcr.microsoft.com/mssql/server:2022-latest
```

SQL 容器的端口需要出现在 Agent 的实例发现结果中，控制端即可看到 `1433`、`1434` 等实例端口。

### 5. 容器 Agent 读取 SQL 容器 SA 密码

当 `ha-agent` 和 SQL Server 都运行在容器中时：

- Agent 优先使用调用方传入的 `saPassword` 或 Agent 自己环境变量中的 `MSSQL_SA_PASSWORD`。
- 若两者都未提供，且 Agent 容器挂载了 `/var/run/docker.sock`（或 `DOCKER_SOCKET` 指定路径），Agent 会通过容器运行时 API 查找映射到目标 SQL 端口的容器，读取其 `Config.Env` 中的 `MSSQL_SA_PASSWORD` / `SA_PASSWORD`；API 不可用时再回退到 `docker/podman inspect` CLI。
- 密码只用于初始化/修复 `ha_sys`、`ha_admin` 等集群账号，不写入运行日志。
- **安全提醒**：挂载 Docker/Podman socket 等价于授予容器操作宿主机容器引擎的高权限，必须只允许可信 Agent 容器挂载，并限制 socket 权限。

### 6. 停止、清理与升级

- `docker compose stop` / `podman stop mssqlha-agent` 会发送 SIGTERM，Agent 收到后优雅退出并清理本机 VIP；Compose 中已配置 `stop_grace_period: 20s`。
- `SIGKILL`、断电等强制退出可能残留 VIP，下一次启动时会按集群状态清理/重新绑定，或由新主接管 VIP。
- 卸载容器但保留数据：`docker compose down`（不要加 `-v`，否则会删除 `mssqlha-agent-data` 数据卷）。
- 升级镜像：重新构建/拉取镜像后执行 `docker compose up -d --build`，数据卷保留；不建议在容器内依赖在线替换升级 Agent。

---

## 控制端安装与启动

Windows 运行 `MssqlHA_Console_<version>_x64-setup.exe`，按向导完成安装（默认当前用户安装）。控制端：

- 单实例：已有一个窗口时再次启动会直接激活/还原已有窗口，然后新进程退出。
- 首次启动自动扫描局域网已有集群；也可以手动输入 `VIP[:18630]` 或 `节点IP[:18630]` 连接。
- 控制端证书使用 TOFU pin，连接时无需手动信任自签证书；自签证书指纹保存于 `%LOCALAPPDATA%\MssqlHA\console-tls-pins.json`。VIP 漂移到另一节点导致证书变化时会拒绝连接，需确认节点重装/漂移并在删除对应旧 pin 后重连。

---

## 使用说明

### 1. 创建集群并加入第一台节点

1. 在控制端首页点击 **新建集群**，填写集群名称、集群密码（至少 12 位，建议使用高强度密码）并确认。
2. 进入草稿集群后点击 **加入节点**：
   - 控制端会并行扫描可加入节点和未加入的 SQL 实例；
   - 也可在列表中直接选择节点/实例，或手动输入 `host[:port]`；
   - 首次加入会把草稿集群的名称和密码同步到该节点。
3. Agent 会自动尝试初始化 SQL Server 并创建集群使用的 `ha_sys` 账号（需要时创建 `ha_admin`）：
   - 原生 Windows SQL Server：Agent 自动设置登录模式、固定 TCP 端口、重启服务并配置防火墙；
   - 原生 Linux SQL Server：需本机 `mssql-server` + `mssql-conf` 可用；
   - 容器 SQL Server：跳过系统配置，直接用目标端口和 SA 凭据登录并修复/创建账号；
   - SA 凭据优先级：流程中传入的 `saPassword` > Agent 环境变量 `MSSQL_SA_PASSWORD` > 从 SQL 容器环境变量读取（容器 socket/CLI 可用时）。若都没有且账号初始化失败，请先配置其中一个来源。
4. 确认节点列表状态和 SQL 实例已初始化完成。

### 2. 加入其余节点 / SQL 实例

1. 在其他节点先启动 Agent（保持 `clusterId` 尚未写入或在所需集群的发现范围内）。
2. 控制端在 **集群管理** 中点击 **加入节点** → **发现节点**；列表会展示可发现的节点及未加入实例，也可手动输入节点地址。
3. 选择节点/实例后执行加入；加入成功后控制端会把集群配置同步到新节点。
4. 每个 SQL 实例均需完成初始化/加入后，节点状态才会就绪。

> 如果 SQL 容器 Agent 运行在受限网络（例如 WSL2 的 NAT 命名空间），UDP 广播可能无法到达控制端；控制端仍会尝试通过 HTTPS `18630` 探测本机/本机 IP 列表，也可以手动输入可访问的 Agent 地址。**但这只是容器环境限制的兼容路径，Windows 容器 Agent 本身仍不受支持。**

### 3. 启动集群与 VIP

1. 当所有节点均在线、SQL Server 已部署且数据库运行正常时，点击 **开始集群**，集群进入运行态（`operational`）。
2. 点击集群信息旁的编辑按钮可设置/修改：
   - `VIP_RW`、`VIP_RO`、子网掩码 `mask`、网关 `gateway`；
   - 运行态修改 VIP 时 Agent 会自动解绑旧 VIP 并绑定新 VIP（只处理本机当前角色对应的 VIP）。
3. 启动后集群会选主并分配角色：主节点持有 `VIP_RW`，只读备节点持有 `VIP_RO`；Agent 内置代理分别监听 `VIP:1433 -> 127.0.0.1:<SQL实例端口>` 与 `VIP:18630 -> 127.0.0.1:<Agent端口>`。

验证建议：

- 应用连接串使用 `Server=<VIP_RW>,1433` 做写入，`Server=<VIP_RO>,1433` 做只读查询。
- 控制端连接 `VIP:18630` 或节点 `IP:18630` 都能进入集群管理。
- 在 Linux 上确保宿主机防火墙放行 VIP 所在接口的 `1433/TCP`、`18630/TCP`。

### 4. 集群管理

**集群管理** 页包含：

- 节点列表：IP、端口、系统、角色（主/备）、状态、SQL 部署情况、同步状态和延迟。
- 节点操作：**刷新节点状态**、**切换为主**（手动 failover，需目标节点已部署且集群处于运行态）、**节点详情**（查看/初始化/移除 SQL 实例）、**移除节点**。
- 同步操作：**同步设置**、**立即全量**、**暂停同步**、**启动同步**。
- **账号管理**：
  - `ha_sys`：集群内部账号，由系统生成并同步；
  - `ha_admin`：管理账号，可重置密码；
  - 自定义账号：按数据库授权，权限可选只读（`db_datareader`）/读写（增加 `db_datawriter`）；修改会同步到运行中节点。
- **停止集群**：集群退出运行态，停止对外高可用服务；再次启动需重新满足所有节点就绪条件。

### 5. 备份文件与时间点恢复（PITR）

点击侧边栏 **备份文件**：

- **备份文件** 列表：展示文件名、数据库、修改时间、类型（`Full` / `Log`）、大小、SHA256 前 12 位；支持分页、搜索/刷新。
- **手动备份**：选择数据库后执行一次 `FULL` 备份（`COPY_ONLY + CHECKSUM`），不影响日志链。
- **下载**：将所选备份文件下载到控制端本机。
- **清理旧数据**：按保留天数清理不再需要的历史备份。
- **恢复历史**：查看历次恢复的目标、数据库、时间、耗时和结果。
- **恢复**：点击 **恢复到新库**：
  1. 选择/确认源数据库、源实例端口；
  2. 目标时间由最早可用全备时间到最后备份时间限制，时间选择器会禁用无效范围；
  3. 输入新数据库名；
  4. 系统展示恢复链计划（全备/日志数量、实际恢复时间点、是否可用），确认后执行恢复；
  5. 恢复是**恢复到新数据库名**，不会覆盖或修改原数据库；原库可继续用于同步/服务。
- 恢复成功后可继续用控制端连接新库做业务验证。

### 6. 维护计划

点击侧边栏 **维护计划**：

- 可创建以下任务类型：**数据备份**、**索引维护**、**日志维护**、**DBCC 完整性检查**、**备份校验**、**过期清理**。
- 可配置任务名称、数据库、执行周期（天，1~30 天）、启用状态；日志维护可设置日志使用率阈值（%）和目标大小（MB），过期清理可设置保留天数。
- 保存后计划会同步到集群中各节点，由各节点定时调度；**立即执行** 可在当前节点马上运行一次。
- **执行记录** 页签查看每次触发方式（手动/定时）、耗时、成功/失败及信息。

### 7. 运行日志

侧边栏 **运行日志** 展示 Agent 运行日志：

- 支持按分类、级别（info/warn/error/debug）和关键字筛选；
- 支持选择每页条数、首页/上一页/下一页/末页分页；
- 页面打开时每 3 秒自动刷新，也可点击 **刷新日志** 手动刷新。

### 8. 关于应用与在线更新

侧边栏 **关于应用**：

- 顶部 **检查更新** 卡片：代理加速输入框前有下拉选项 **Http代理** / **前缀代理**（默认前缀代理）：
  - 前缀代理：填写下载加速前缀（如 `https://ghproxy.net/`）或 `{url}` 模板（如 `https://ghproxy.net/{url}`），清单和安装包 URL 都会被重写。
  - Http代理：填写 HTTP 代理地址（如 `http://127.0.0.1:7890`），读取更新清单及下载更新包时通过该 HTTP 代理发送请求，不改写资产 URL。
  - 点击“检查更新”读取 `latest.json`，比较当前控制端/各在线节点 Agent 版本。
- **发现新版本** 后列出“控制端”和“agent 端”，点击对应 **更新** 按钮：
  - 控制端：下载安装包并自动校验 SHA256，再由更新 helper 等待旧进程退出、静默卸载旧版、静默安装新版并启动新控制端，无需人工点击安装向导。
  - agent 端：先将各平台对应的多平台 agent 与 updater 更新包下载到控制端本机缓存，再分片分发给所有在线原生 agent 节点执行更新；容器节点（Podman/Docker）会跳过并提示重建镜像。节点上的 `ha-updater` 完成 SHA256 校验、二进制替换、重启和失败回滚。Linux 更新会设置可执行权限；Windows 服务模式会通过服务控制器重启。
- 在线更新前提：节点 Agent 同目录存在对应平台的 `ha-updater`；Linux 容器部署建议通过重建镜像升级。

---

## 配置与环境变量

| 变量 | 默认值 | 说明 |
|---|---|---|
| `MSSQLHA_DATA_DIR` | Windows：`%LOCALAPPDATA%\MssqlHA\agent`；Linux：用户数据目录下的 `MssqlHA/agent` | Agent 数据目录；`serve --data-dir` 优先于该变量。容器示例使用 `/data` |
| `HA_SELF_IP` | 自动检测 | 覆盖 Agent 认定的本机节点 IPv4；多网卡、容器 host 网络或自动检测不符时显式设置 |
| `MSSQL_INSTALL_MODE` | 空（自动判断） | `native` / `docker` / `podman` / `container` / `auto`（空或未知时自动检测）；容器 SQL 建议显式指定 `docker` 或 `podman` |
| `MSSQL_CONTAINER_RUNTIME` | `docker` | 容器运行时 CLI：`docker` 或 `podman` |
| `MSSQL_PORT` | `1433` | 默认 SQL Server 端口（原生/初始实例探测使用） |
| `MSSQL_SA_PASSWORD` | 无 | Agent 自身环境变量中的 SA 密码，用作优先于容器读取的兜底凭据 |
| `DOCKER_SOCKET` | `/var/run/docker.sock`、`/run/podman/podman.sock`、`/run/user/<uid>/podman/podman.sock` | 容器 Agent 读取 SQL 容器 SA 密码时使用的运行时 socket；显式设置后只尝试该路径 |
| `CONTAINER_HOST` | 无（CLI fallback 可用时） | 容器内 `podman-remote` CLI 访问运行时 socket 的地址，例如 `unix:///var/run/docker.sock` |

> `--port` 可修改 Agent 端口，但 `VIP:18630` 代理固定转发到 18630；变更默认端口时需自行处理控制端/防火墙/VIP 访问策略，生产建议保持 18630。

### 数据目录内容

数据目录保存 Agent 和集群运行所需状态，包括但不限于：

- `cluster.json`、`nodes.json`、`plan.json`、`accounts.json` 等集群/计划/账号配置；
- `tls-cert.pem`、`tls-key.pem`、`tls-pins.json`：HTTPS 自签证书及证书指纹；
- 配对/节点指纹与设备标识文件；
- 同步文件、备份文件及恢复需要的元数据（`sync/`、`backups/` 等）；
- `updates/`、运行日志和审计日志。

**备份/迁移 Agent**：

1. 停止 Agent 服务/进程，确认无写入；
2. 完整复制整个数据目录（包含证书、指纹和同步/备份文件）；
3. 恢复时保持目录路径/权限一致，再启动 Agent；
4. 数据目录包含密码哈希、证书私钥和数据库备份，请限制访问权限并纳入安全备份，不要提交到 Git 或发送给无关人员。

> 普通数据库业务备份请使用 **备份文件** 页面或维护计划中的备份任务；数据目录备份主要用于 Agent 状态/配置/证书和整机迁移。

---

## 升级与版本同步

### 原生部署升级

- 推荐通过控制端 **关于应用** 的在线更新；请保持 `ha-agent` 和 `ha-updater` 在同一目录。
- 离线升级：停止服务，替换 `ha-agent` 和 `ha-updater` 二进制，再启动服务；数据目录保持不变。
- Windows 服务升级前请先 `Stop-Service MssqlHAAgent`，升级后再启动；Linux 原生服务使用 `systemctl stop/start mssqlha-agent`。

### 容器部署升级

重新构建或拉取新版本镜像，然后：

```bash
docker compose up -d --build
# 或 Podman
podman compose up -d --build
```

数据卷 `mssqlha-agent-data` 会保留。

### 发布版本号

发布包版本号由 Git tag 决定（例如 `v0.1.5`）。发布工作流会在构建前运行 `.github/scripts/sync-version.mjs` 同步：

- `ha-agent/Cargo.toml`
- `ha-console/src-tauri/Cargo.toml`、`tauri.conf.json`
- `ha-console/web/package.json`、`package-lock.json`
- 构建产出的安装包文件名 `MssqlHA_Console_<version>_x64-setup.exe`、`MssqlHA_Agent_<version>_x64-setup.exe`
- 构建产出的 Linux 压缩包文件名 `MssqlHA_Agent_<version>_linux_x64.tar.gz`

不要把安装包版本号手工改成与 tag 不一致。

---

## 安全说明

- **网络边界**：MssqlHA 面向可信局域网设计。不要把 `1433`、`18630`、`18631` 暴露到公网；使用防火墙限制来源 IP。
- **密码**：集群密码、SQL `sa` 密码、应用账号密码应使用高强度随机密码；不要写进脚本或提交到仓库。
- **数据目录**：`cluster.json` 含密码哈希，证书私钥和备份文件也在数据目录中，请限制为服务账户/root 可读。
- **容器 socket**：挂载 Docker/Podman socket 允许容器控制宿主机容器引擎，权限等同高权限运维入口；仅挂载给可信 Agent，且不要对公网暴露容器网络。
- **传输安全**：Agent RPC 使用 HTTPS 自签证书，客户端首次连接以 TOFU 记录证书指纹，后续指纹变化一律拒绝连接；RPC 在设置集群密码后要求 Bearer Token。VIP 故障切换后如证书变化，需确认后手动清除旧 pin 并重连。
- **操作审计**：Agent 会将关键 RPC 操作写入数据目录审计日志；排查问题时可查看，但不要公开传播包含内部地址和账号信息的日志。

---

## 常见问题排查

| 现象 | 可能原因 | 处理 |
|---|---|---|
| 容器内启动 Agent 立即退出并提示“不支持在 Windows 主机上的容器中运行” | 运行在 WSL2 / Docker Desktop / Podman machine 的容器中，且内核为 Windows/WSL | 按“Windows 原生 Agent 部署”迁回原生运行；Windows 上仅 SQL Server 可使用容器 |
| Linux 容器绑 VIP 时报 `RTNETLINK Operation not permitted` 或 `Operation not permitted` | rootless Podman/Docker、缺少 `--cap-add NET_ADMIN`，或未使用 host 网络 | 使用 rootful 运行时 + `--network host` + `--cap-add NET_ADMIN`；rootless 不能用于 VIP 漂移 |
| 容器部署后 Agent 启动报端口/网络错误 | 使用 bridge 网络，`127.0.0.1` 在容器内不是宿主机回环 | 改为 `--network host`；SQL 容器需发布到宿主机 `127.0.0.1:<端口>` |
| 控制端发现不到节点/VIP | UDP 18631 广播被 VLAN/防火墙/容器 NAT 阻断；节点尚未就绪；mDNS 不可用 | 放行 UDP 18631 和 TCP 18630；或手动输入 `节点IP:18630` / `VIP:18630`；确认 Agent 已启动、集群处于运行态 |
| 控制端提示 `error sending request for url (https://VIP:18630/rpc)` | VIP 未绑定/漂移中、VIP 与节点不同网段、防火墙阻止 18630、旧证书 pin 不匹配，或节点未运行 | 检查 VIP 是否在当前主节点网卡上、防火墙是否放行；确认运行态和节点在线；使用当前版本控制端（会自动更新证书 pin）或重启控制端后重试 |
| SQL Server 初始化失败 | TCP 未开启/端口未发布；容器未设置 `MSSQL_SA_PASSWORD` 或 Agent 读不到；Linux 缺少 `mssql-server`/`mssql-conf`；SA 密码错误 | 本机 `127.0.0.1:<port>` TCP 探测；容器设置 `ACCEPT_EULA=Y` 和 `MSSQL_SA_PASSWORD` 并确认端口映射；在 Agent 环境变量/控制台中提供 SA 凭据；查看 Agent 运行日志 |
| 尝试绑定/切换 VIP 后连接超时 | VIP 不在当前节点接口，ARP/二层隔离，VIP 冲突，防火墙未放行，或在多网卡主机选错网卡 | 确认 VIP 未被占用且与节点同网段；设置 `HA_SELF_IP` 指向正确网卡 IP；检查 `1433/TCP`、`18630/TCP` 入站规则 |
| Windows 服务启动失败或数据不一致 | 未以管理员安装；服务未继承终端环境变量；数据目录权限不足或更换了数据目录 | 重新以管理员 `install`；容器 SQL 的变量写成系统环境变量后重启；查看服务状态和数据目录日志 |
| 控制端显示 `localhost 拒绝连接` / `ERR_CONNECTION_REFUSED` | 运行了旧版或普通 `cargo build --release` 构建的控制端 exe（开发模式，会加载 `http://localhost:5174`） | 安装新版本控制端安装包，或使用 `ha-console/build.ps1` / `tauri build` 重新构建生产版 exe；不要单独分发 `cargo build --release` 产物 |
| 再次启动控制端没有新窗口 | 单实例机制：已存在主窗口时会激活原窗口并退出新进程 | 正常行为，不需要处理 |
| 控制端界面卡在连接状态 | Agent 不可达、证书/网络异常、VIP 正在切换 | 先用 `https://节点IP:18630/rpc` 检查可达性，再查看 Agent 运行日志和防火墙 |

调试时可查看：

- Windows 数据目录：`%LOCALAPPDATA%\MssqlHA\agent\` 下的运行日志、`audit.log`、`vip.log` 等；
- Linux 原生：`journalctl -u mssqlha-agent -f` 和 `/var/lib/mssql-ha/` 下日志；
- 容器：`docker logs -f mssqlha-agent` 或 `podman logs -f mssqlha-agent`。

---

## 从源码构建

### 依赖

- Rust stable（Cargo）
- Node.js 20+、npm
- Linux 构建 `ha-agent` 额外需要：`pkg-config`、`libssl-dev`（Debian/Ubuntu）
- Windows 构建需要 MSVC 工具链及 WebView2（Tauri 运行依赖）

### 构建 Agent

```bash
cargo build --release --manifest-path ha-agent/Cargo.toml --bin ha-agent --bin ha-updater
```

产物：

- Windows：`ha-agent/target/release/ha-agent.exe`、`ha-updater.exe`
- Linux：`ha-agent/target/release/ha-agent`、`ha-updater`

### 构建控制端

控制端发布版必须通过 Tauri CLI 构建，才能启用 `custom-protocol` 并把前端资源内嵌到可执行文件中：

```powershell
npm --prefix ha-console/web ci
pwsh -File ha-console/build.ps1
```

`build.ps1` 会调用 `tauri build`，并把产物复制为 `ha-console/dist/MssqlHA.exe`。也可以进入 `ha-console/web` 手动执行 `npx tauri build`。

> 不要使用 `cargo build --release --manifest-path ha-console/src-tauri/Cargo.toml` 构建发布版：普通 cargo release 未启用 Tauri `custom-protocol`，生成的 exe 会加载 `http://localhost:5174`，Vite 未运行时显示“localhost 拒绝连接”。源码中已对该错误构建方式加入编译期拦截。

前端开发模式（仅开发调试时使用）：

```bash
npm --prefix ha-console/web run dev
```

Windows Agent/控制端 NSIS 安装包和 Linux Agent 压缩包由 tag 触发的 `.github/workflows/release.yml` 构建；发布前可先本地同步版本：

```bash
node .github/scripts/sync-version.mjs vX.Y.Z
```

推送到 `origin` 的 `vX.Y.Z` tag 会生成/更新对应 GitHub Release 资产。

---

## 相关文档

- [mssql-ha-solution.md](mssql-ha-solution.md)：原始方案与架构设计说明。
- `.github/workflows/release.yml`：发行包构建、版本同步和发布资产清单。
