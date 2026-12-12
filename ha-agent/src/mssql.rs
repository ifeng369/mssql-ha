//! MSSQL 单节点真实安装：precheck 门禁通过后执行。
//!
//! 三种模式（`MSSQL_INSTALL_MODE`：auto/docker/native，默认 auto，有 docker 就用容器）
//! - docker：在 `docker info` 可用时拉镜像起容器（复用已存在容器），数据进命名卷，
//!   1433 映射可配（`MSSQL_PORT`），DEV/联调最快；生产建议原生安装。
//! - Windows 原生：在 `MSSQL_MEDIA_DIR`（默认 `<data>/media`）找 `setup.exe`，无人值守安装，
//!   功能含 `SQLEngine,Replication`（事务复制发布要求主库有 Replication 功能）。
//! - Linux 原生：包管理器装 `mssql-server`（需事先配好微软仓库），再 `mssql-conf -n setup` 初始化。
//! - 安全阀：`MSSQL_INSTALL_DRYRUN` 默认 `1`（只记录完整命令不执行），置 `0` 才真正执行。
//! - 进度全部打进运行日志（控制台“运行日志”页可见），装完复检通过才置 `mssql_deployed`。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::rpc::AppState;

pub struct InstallConfig {
    pub dry_run: bool,
    pub sa_password: String,
    pub media_dir: PathBuf,
    pub edition: String,
    pub timeout_min: u64,
    /// 原始请求：docker | podman | container | native | auto（默认 auto）
    pub mode_req: String,
    /// 容器运行时命令：docker | podman（默认 docker；装 podman 就设 podman）
    pub runtime: String,
    pub docker_image: String,
    pub container_name: String,
    pub port: u16,
    /// 留空则用命名卷 `<容器名>-data`，设置则 bind 到宿主机目录
    pub host_data_dir: Option<PathBuf>,
}

impl InstallConfig {
    pub fn from_env(data_dir: &std::path::Path) -> Result<Self, String> {
        let dry_run = std::env::var("MSSQL_INSTALL_DRYRUN").map(|v| v != "0").unwrap_or(true);
        let sa_password = std::env::var("MSSQL_SA_PASSWORD").unwrap_or_default();
        if !dry_run && sa_password.len() < 8 {
            return Err("MSSQL_SA_PASSWORD 未设置或短于8位（SQL Server 密码策略要求≥8位），已中止".into());
        }
        let media_dir = std::env::var("MSSQL_MEDIA_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| data_dir.join("media"));
        let edition = std::env::var("MSSQL_PID").unwrap_or_else(|_| "Express".into());
        let timeout_min = std::env::var("MSSQL_INSTALL_TIMEOUT_MIN")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(90);
        let mode_req = std::env::var("MSSQL_INSTALL_MODE")
            .map(|v| v.to_lowercase())
            .map(|v| if ["docker", "podman", "container", "native"].contains(&v.as_str()) { v } else { "auto".into() })
            .unwrap_or_else(|_| "auto".into());
        let runtime = std::env::var("MSSQL_CONTAINER_RUNTIME").unwrap_or_else(|_| "docker".into());
        let docker_image = std::env::var("MSSQL_DOCKER_IMAGE")
            .unwrap_or_else(|_| "mcr.microsoft.com/mssql/server:2022-latest".into());
        let container_name = std::env::var("MSSQL_CONTAINER_NAME").unwrap_or_else(|_| "mssqlha".into());
        let port: u16 = std::env::var("MSSQL_PORT").ok().and_then(|v| v.parse().ok()).unwrap_or(1433);
        let host_data_dir = std::env::var("MSSQL_DATA_HOST_DIR").ok().map(PathBuf::from);
        Ok(Self { dry_run, sa_password, media_dir, edition, timeout_min, mode_req, runtime, docker_image, container_name, port, host_data_dir })
    }

    /// RPC 直传覆盖（控制台 deploy 时免去远端设环境变量再重启 agent）：
    /// `saPassword`（≥8位）/`mediaDir`/`installMode`/`dryRun`，缺席则保持环境变量值
    pub fn apply_params(&mut self, params: &serde_json::Value) -> Result<(), String> {
        if let Some(v) = params.get("dryRun") {
            if let Some(b) = v.as_bool() {
                self.dry_run = b;
            } else if let Some(s) = v.as_str() {
                self.dry_run = s != "0";
            }
        }
        if let Some(s) = params.get("saPassword").and_then(|v| v.as_str()) {
            if !s.is_empty() {
                self.sa_password = s.to_string();
            }
        }
        if let Some(s) = params.get("mediaDir").and_then(|v| v.as_str()) {
            if !s.trim().is_empty() {
                self.media_dir = PathBuf::from(s.trim());
            }
        }
        if let Some(s) = params.get("installMode").and_then(|v| v.as_str()) {
            let v = s.to_lowercase();
            if ["docker", "podman", "container", "native", "auto"].contains(&v.as_str()) {
                self.mode_req = v;
            }
        }
        if !self.dry_run && self.sa_password.len() < 8 {
            return Err("SA 密码未给或短于8位（RPC 参数 saPassword 或环境变量 MSSQL_SA_PASSWORD），已中止".into());
        }
        Ok(())
    }
}

/// 生效模式：显式容器/原生直接采用；auto 则运行时可用就用容器，否则回落原生
pub async fn resolve_mode(req: &str, runtime: &str) -> &'static str {
    match req {
        "docker" | "podman" | "container" => "container",
        "native" => "native",
        _ => if runtime_available(runtime).await { "container" } else { "native" },
    }
}

/// 容器运行时命令（默认 docker；本机是 podman 就设 podman）
pub fn runtime_from_env() -> String {
    std::env::var("MSSQL_CONTAINER_RUNTIME").unwrap_or_else(|_| "docker".into())
}

/// 容器运行时是否可用（只读探测，15s 超时；Desktop 未启动/podman 机器未运行都会失败）
pub async fn runtime_available(runtime: &str) -> bool {
    let mut c = tokio::process::Command::new(runtime);
    c.args(["info"]);
    #[cfg(windows)]
    {
        c.creation_flags(0x08000000);
    }
    tokio::time::timeout(Duration::from_secs(15), c.output())
        .await.ok().and_then(|r| r.ok()).map(|o| o.status.success()).unwrap_or(false)
}

/// 后台安装全流程：执行 → 复检 → 置位；结束必清 installing  guard（成功失败都清）
pub async fn run_install(st: Arc<AppState>, cfg: InstallConfig) {
    let mode = resolve_mode(&cfg.mode_req, &cfg.runtime).await;
    let tag = if cfg.dry_run { "dry-run" } else { "real" };
    st.push_log(format!("mssql install start (mode={} runtime={} {})", mode, cfg.runtime, tag)).await;
    let r = if cfg.dry_run {
        dry_run_plan(&st, &cfg, mode).await
    } else if mode == "container" {
        install_container(&st, &cfg).await
    } else if cfg!(windows) {
        install_windows(&st, &cfg).await
    } else {
        install_linux(&st, &cfg).await
    };
    match r {
        Ok(()) => {
            // 安装命令成功 ≠ 服务可用：轮询端口，通了才算数
            match wait_tcp("127.0.0.1", cfg.port, 600).await {
                true => {
                    let cname = if mode == "container" { Some(cfg.container_name.as_str()) } else { None };
                    let ver = detect_version(&cfg, cname).await;
                    let mut c = st.cluster.write().await;
                    if let Some(n) = c.nodes.first_mut() {
                        n.mssql_deployed = true;
                        if !ver.is_empty() {
                            n.mssql_version = ver.clone();
                        }
                    }
                    st.push_log(format!("mssql install done → deployed ({})", ver)).await;
                }
                false => {
                    st.push_log(format!("mssql 安装命令已返回，但 {} 端口 10 分钟未通，请看运行日志与安装日志排障", cfg.port)).await;
                }
            }
        }
        Err(e) => {
            st.push_log(format!("mssql install failed: {}", e)).await;
        }
    }
    st.installing.lock().await.remove("self");
}

/// dry-run：只定位媒体/拼出完整命令记日志，不执行、不置位
async fn dry_run_plan(st: &Arc<AppState>, cfg: &InstallConfig, mode: &str) -> Result<(), String> {
    if mode == "container" {
        st.push_log(format!("dry-run [container/{}]: 将执行 {}", cfg.runtime, mask_pw(&docker_run_cmdline(cfg)))).await;
        st.push_log("dry-run 说明：首次需 pull 镜像（约1.5GB）；数据进命名卷（除非配了 MSSQL_DATA_HOST_DIR 做 bind）；容器已存在则复用/拉起".into()).await;
    } else if cfg!(windows) {
        let setup = locate_setup(&cfg.media_dir).ok_or_else(|| {
            format!("未在 {} 找到 setup.exe（SQL Server 安装媒体解压到该目录，或放 SQLEXPR*.exe 离线包自动解压）", cfg.media_dir.display())
        })?;
        st.push_log(format!("dry-run: 将执行 {}", mask_pw(&windows_cmd(&setup, &cfg.sa_password)))).await;
    } else {
        st.push_log(format!("dry-run: 将执行 apt/yum 安装 mssql-server（{}版）+ mssql-conf 初始化", cfg.edition)).await;
    }
    if cfg.edition.eq_ignore_ascii_case("express") {
        st.push_log("dry-run 提醒：Express 版只能做订阅端，事务复制发布要求 Standard 及以上，生产请置 MSSQL_PID=Standard".into()).await;
    }
    st.push_log("dry-run 未执行任何安装；就绪后置 MSSQL_INSTALL_DRYRUN=0 重按部署即真装（容器模式需运行时可用：docker 启 Desktop，podman 先 machine start）".into()).await;
    Ok(())
}

fn windows_cmd(setup: &std::path::Path, sa: &str) -> String {
    format!(
        "\"{}\" /Q /ACTION=Install /FEATURES=SQLEngine,Replication /INSTANCENAME=MSSQLSERVER \
        /SQLSVCACCOUNT=\"NT Service\\MSSQLSERVER\" /SQLSVCSTARTUPTYPE=Automatic \
        /SQLSYSADMINACCOUNTS=\"BUILTIN\\Administrators\" /SAPWD=\"{}\" /SECURITYMODE=SQL \
        /TCPENABLED=1 /IACCEPTSQLSERVERLICENSETERMS /UPDATEENABLED=False",
        setup.display(), sa
    )
}

fn mask_pw(cmd: &str) -> String {
    // 日志脱敏：/SAPWD="..." 与 *-SA_PASSWORD=... 置 ***
    let mut out = String::new();
    let mut rest = cmd;
    while let Some(i) = rest.find("/SAPWD=\"") {
        out.push_str(&rest[..i + 8]);
        out.push_str("***");
        match rest[i + 8..].find('"') {
            Some(j) => {
                out.push('"');
                rest = &rest[i + 8 + j + 1..];
            }
            None => {
                rest = "";
                break;
            }
        }
    }
    out.push_str(rest);
    // docker -e MSSQL_SA_PASSWORD=xxx / -e SA_PASSWORD=xxx：值截至空白或引号（先长后短，避免子串误伤）
    let mut s = out;
    for marker in ["MSSQL_SA_PASSWORD=", "SA_PASSWORD="] {
        let mut o = String::new();
        let mut r = s.as_str();
        while let Some(i) = r.find(marker) {
            o.push_str(&r[..i + marker.len()]);
            o.push_str("***");
            let tail = &r[i + marker.len()..];
            let end = tail.find(|c: char| c == ' ' || c == '"' || c == '\'').unwrap_or(tail.len());
            r = &tail[end..];
        }
        o.push_str(r);
        s = o;
    }
    s
}

/// docker run 完整参数（display 与真实执行共用一套，避免两张皮）
fn docker_run_args(cfg: &InstallConfig) -> Vec<String> {
    let vol = match &cfg.host_data_dir {
        Some(h) => format!("{}:/var/opt/mssql", h.display()),
        None => format!("{}-data:/var/opt/mssql", cfg.container_name),
    };
    vec![
        "run".into(), "-d".into(), "--name".into(), cfg.container_name.clone(),
        "--restart".into(), "unless-stopped".into(),
        "-e".into(), "ACCEPT_EULA=Y".into(),
        "-e".into(), format!("MSSQL_SA_PASSWORD={}", cfg.sa_password),
        "-e".into(), format!("SA_PASSWORD={}", cfg.sa_password), // 兼容 2019 及更早镜像
        "-e".into(), format!("MSSQL_PID={}", cfg.edition),
        "-p".into(), format!("{}:1433", cfg.port),
        "-v".into(), vol,
        cfg.docker_image.clone(),
    ]
}

fn docker_run_cmdline(cfg: &InstallConfig) -> String {
    format!("{} {}", cfg.runtime, docker_run_args(cfg).join(" "))
}

/// 不进 shell 直接调容器运行时（密码含特殊字符也安全），超时分钟级可配
async fn run_rt(rt: &str, args: &[String], timeout_min: u64) -> Result<std::process::Output, String> {
    let mut c = tokio::process::Command::new(rt);
    c.args(args);
    #[cfg(windows)]
    {
        c.creation_flags(0x08000000);
    }
    let timeout = Duration::from_secs(timeout_min * 60);
    tokio::time::timeout(timeout, c.output())
        .await
        .map_err(|_| format!("{} 命令超时（{}分钟）：{} {}", rt, timeout_min, rt, args.join(" ")))?
        .map_err(|e| format!("启动 {} 失败：{}（确认已安装且 agent 能调到它）", rt, e))
}

/// `ps -a` 解析出 (容器名, 是否运行中)
async fn container_ps_all(rt: &str) -> Vec<(String, bool)> {
    let mut c = tokio::process::Command::new(rt);
    c.args(["ps", "-a", "--format", "{{.Names}}\t{{.Status}}"]);
    #[cfg(windows)]
    {
        c.creation_flags(0x08000000);
    }
    let out = tokio::time::timeout(Duration::from_secs(20), c.output()).await.ok().and_then(|r| r.ok());
    let text = out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
    text.lines().filter_map(|l| {
        let (name, status) = l.split_once('\t')?;
        Some((name.trim().to_string(), status.trim_start().starts_with("Up")))
    }).collect()
}

async fn install_container(st: &Arc<AppState>, cfg: &InstallConfig) -> Result<(), String> {
    let rt = cfg.runtime.as_str();
    if !runtime_available(rt).await {
        return Err(format!("容器运行时 {} 不可用（info 失败）：docker 请先启动 Docker Desktop，podman 请先 podman machine start；DEV/测试推荐容器模式，生产建议原生安装", rt));
    }
    let ps = container_ps_all(rt).await;
    match ps.iter().find(|(n, _)| n == &cfg.container_name) {
        Some((_, true)) => {
            st.push_log(format!("容器 {} 已在运行，直接复用（幂等，不重建）", cfg.container_name)).await;
            return Ok(());
        }
        Some((_, false)) => {
            st.push_log(format!("容器 {} 已存在但未运行，{} start 拉起…", cfg.container_name, rt)).await;
            let out = run_rt(rt, &["start".into(), cfg.container_name.clone()], 5).await?;
            if !out.status.success() {
                return Err(format!("{} start 失败，尾部：{}", rt, tail_text(&out, 1500)));
            }
            return Ok(());
        }
        None => {}
    }
    st.push_log(format!("拉取镜像 {}（首次约1.5GB，请耐心）…", cfg.docker_image)).await;
    let out = run_rt(rt, &["pull".into(), cfg.docker_image.clone()], 30).await?;
    if !out.status.success() {
        return Err(format!("镜像拉取失败（检查镜像名/网络/代理），尾部：{}", tail_text(&out, 1500)));
    }
    st.push_log(format!("exec: {}", mask_pw(&docker_run_cmdline(cfg)))).await;
    let out = run_rt(rt, &docker_run_args(cfg), 5).await?;
    if !out.status.success() {
        return Err(format!("容器启动失败（端口被占最常见，改 MSSQL_PORT 换端口），尾部：{}", tail_text(&out, 1500)));
    }
    st.push_log(format!("容器 {} 已启动，数据卷见 -v 参数；后续轮询 {} 端口", cfg.container_name, cfg.port)).await;
    Ok(())
}

/// media/setup.exe 或 media/*/setup.exe（一层）；只有 SQLEXPR*.exe 离线包时返回 None 由上游解压
fn locate_setup(media: &std::path::Path) -> Option<PathBuf> {
    let direct = media.join("setup.exe");
    if direct.is_file() {
        return Some(direct);
    }
    std::fs::read_dir(media).ok()?.flatten().find_map(|e| {
        let p = e.path().join("setup.exe");
        p.is_file().then_some(p)
    })
}

/// 媒体目录只有 SQLEXPR*.exe 离线包时自动 `/x` 解压到 media/extracted（返回 setup.exe）
async fn ensure_setup(st: &Arc<AppState>, cfg: &InstallConfig) -> Result<PathBuf, String> {
    if let Some(s) = locate_setup(&cfg.media_dir) {
        return Ok(s);
    }
    let mut packs: Vec<PathBuf> = std::fs::read_dir(&cfg.media_dir).map(|rd| rd.flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file() && p.file_name().and_then(|n| n.to_str())
                .map(|n| { let u = n.to_uppercase(); u.starts_with("SQLEXPR") && u.ends_with(".EXE") })
                .unwrap_or(false)
        }).collect()).unwrap_or_default();
    packs.sort();
    let pack = packs.into_iter().next().ok_or_else(|| {
        format!("未在 {} 找到 setup.exe 或 SQLEXPR*.exe（SQL Server 安装媒体解压/放到该目录即可）", cfg.media_dir.display())
    })?;
    let target = cfg.media_dir.join("extracted");
    let setup = target.join("setup.exe");
    if setup.is_file() {
        return Ok(setup);
    }
    st.push_log(format!("发现离线包 {}，自动解压到 {}（约600MB，请耐心）…", pack.display(), target.display())).await;
    let out = tokio::process::Command::new(&pack)
        .arg(format!("/x:{}", target.display()))
        .output().await.map_err(|e| format!("解压离线包失败：{}", e))?;
    if !out.status.success() {
        return Err(format!("离线包解压失败，尾部：{}", tail_text(&out, 1500)));
    }
    if setup.is_file() { Ok(setup) } else {
        Err(format!("解压完成但 {} 下仍无 setup.exe，请检查离线包是否完整", target.display()))
    }
}

async fn install_windows(st: &Arc<AppState>, cfg: &InstallConfig) -> Result<(), String> {
    let setup = ensure_setup(st, cfg).await?;
    st.push_log(format!("exec: {}", mask_pw(&windows_cmd(&setup, &cfg.sa_password)))).await;
    let log_file = install_log_path(&st.data_dir);
    // 注：含空格的值（如服务账户）整段做一个 Arg 传，Windows 下会自动加引号防拆分
    let mut cmd = tokio::process::Command::new(&setup);
    cmd.args(["/Q", "/ACTION=Install", "/FEATURES=SQLEngine,Replication", "/INSTANCENAME=MSSQLSERVER"])
        .arg("/SQLSVCACCOUNT=NT Service\\MSSQLSERVER")
        .args(["/SQLSVCSTARTUPTYPE=Automatic", "/SQLSYSADMINACCOUNTS=BUILTIN\\Administrators"])
        .arg(format!("/SAPWD={}", cfg.sa_password))
        .args(["/SECURITYMODE=SQL", "/TCPENABLED=1", "/IACCEPTSQLSERVERLICENSETERMS", "/UPDATEENABLED=False"]);
    let timeout = std::time::Duration::from_secs(cfg.timeout_min * 60);
    let out = tokio::time::timeout(timeout, cmd.output()).await
        .map_err(|_| format!("安装超时（{}分钟），进程可能仍在后台继续，请查 SQL 安装日志", cfg.timeout_min))?
        .map_err(|e| format!("启动 setup.exe 失败：{}（请确认以管理员运行 agent）", e))?;
    let tail = tail_text(&out, 3000);
    let _ = std::fs::write(&log_file, format!("STDOUT:\n{}\nSTDERR:\n{}",
        String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)));
    st.push_log(format!("setup exit={}，完整输出见 {}", out.status, log_file.display())).await;
    if !out.status.success() {
        return Err(format!("setup 退出码非0，尾部输出：{}", tail));
    }
    Ok(())
}

async fn install_linux(st: &Arc<AppState>, cfg: &InstallConfig) -> Result<(), String> {
    // 已装则跳过，直接初始化检查
    let has_pkg = tokio::process::Command::new("sh")
        .args(["-c", "command -v /opt/mssql/bin/sqlservr || systemctl list-unit-files | grep -q mssql-server"])
        .output().await.map(|o| o.status.success()).unwrap_or(false);
    if !has_pkg {
        let mgr = if cmd_exists("apt-get").await { "apt" } else if cmd_exists("yum").await { "yum" } else { "" };
        if mgr.is_empty() {
            return Err("未找到 apt-get/yum，请手动安装 mssql-server 后重按部署".into());
        }
        st.push_log(format!("{} 安装 mssql-server（需 root + 微软仓库已配置）…", mgr)).await;
        let script = if mgr == "apt" {
            "apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y mssql-server"
        } else {
            "yum install -y mssql-server"
        };
        let out = run_shell(st, script, cfg.timeout_min).await?;
        if !out.status.success() {
            return Err(format!("包管理器安装失败（仓库未配最常见，按微软文档先配 mssql-server 仓库），尾部：{}", tail_text(&out, 1500)));
        }
    }
    st.push_log(format!("mssql-conf 初始化（{}版）…", cfg.edition)).await;
    // -n 非交互：环境变量传 EULA/密码/版本
    let script = "/opt/mssql/bin/mssql-conf -n setup";
    let mut cmd = tokio::process::Command::new("sh");
    cmd.args(["-c", script])
        .env("ACCEPT_EULA", "Y")
        .env("MSSQL_SA_PASSWORD", &cfg.sa_password)
        .env("MSSQL_PID", &cfg.edition);
    let timeout = std::time::Duration::from_secs(20 * 60);
    let out = tokio::time::timeout(timeout, cmd.output()).await
        .map_err(|_| "mssql-conf 初始化超时（20分钟）".to_string())?
        .map_err(|e| format!("启动 mssql-conf 失败：{}", e))?;
    if !out.status.success() {
        return Err(format!("mssql-conf 初始化失败，尾部：{}", tail_text(&out, 1500)));
    }
    // 确保开机自启+当前运行
    let _ = run_shell(st, "systemctl enable --now mssql-server", 5).await;
    Ok(())
}

async fn cmd_exists(bin: &str) -> bool {
    tokio::process::Command::new("sh")
        .args(["-c", &format!("command -v {}", bin)])
        .output().await.map(|o| o.status.success()).unwrap_or(false)
}

async fn run_shell(_st: &Arc<AppState>, script: &str, timeout_min: u64) -> Result<std::process::Output, String> {
    let timeout = std::time::Duration::from_secs(timeout_min * 60);
    tokio::time::timeout(timeout, tokio::process::Command::new("sh").args(["-c", script]).output())
        .await
        .map_err(|_| format!("命令超时（{}分钟）：{}", timeout_min, script))?
        .map_err(|e| format!("执行失败：{}：{}", script, e))
}

/// 轮询 TCP 端口，最长 wait_secs 秒
async fn wait_tcp(host: &str, port: u16, wait_secs: u64) -> bool {
    let addr = format!("{}:{}", host, port);
    let mut waited = 0u64;
    while waited < wait_secs {
        if tokio::time::timeout(std::time::Duration::from_secs(2),
            tokio::net::TcpStream::connect(&addr)).await.ok().and_then(|r| r.ok()).is_some() {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        waited += 5;
    }
    false
}

/// 版本探测：媒体 version.txt → 宿主机 sqlcmd → 容器内 sqlcmd（docker 模式） → 未知
async fn detect_version(cfg: &InstallConfig, container: Option<&str>) -> String {
    if let Ok(s) = std::fs::read_to_string(cfg.media_dir.join("version.txt")) {
        let v = s.lines().next().unwrap_or("").trim().to_string();
        if !v.is_empty() {
            return v;
        }
    }
    if let Some(v) = sqlcmd_version(None, &cfg.sa_password, "").await {
        return v;
    }
    // 容器内工具链：2022 镜像是 tools18（需 -C 跳过自签证书校验），2019 是 tools
    if let Some(name) = container {
        for tool in ["/opt/mssql-tools18/bin/sqlcmd", "/opt/mssql-tools/bin/sqlcmd"] {
            if let Some(v) = sqlcmd_version(Some((name, tool)), &cfg.sa_password, &cfg.runtime).await {
                return v;
            }
        }
    }
    "SQL Server（版本未知）".into()
}

/// 拉起 sqlcmd 查 @@VERSION：本机直调或进容器 exec；不通返回 None
async fn sqlcmd_version(target: Option<(&str, &str)>, sa: &str, rt: &str) -> Option<String> {
    let query = "SET NOCOUNT ON; SELECT @@VERSION;";
    let mut c = tokio::process::Command::new(if target.is_some() { rt } else { "sqlcmd" });
    if let Some((name, tool)) = target {
        c.args(["exec", name, tool, "-S", "localhost", "-U", "sa", "-P", sa]);
        if tool.contains("tools18") {
            c.arg("-C");
        }
        c.args(["-Q", query, "-h", "-1", "-W"]);
    } else {
        c.args(["-S", "localhost", "-U", "sa", "-P", sa, "-Q", query, "-h", "-1", "-W"]);
    }
    #[cfg(windows)]
    {
        c.creation_flags(0x08000000);
    }
    let out = tokio::time::timeout(Duration::from_secs(25), c.output()).await.ok()?.ok()?;
    if !out.status.success() {
        return None;
    }
    let t = String::from_utf8_lossy(&out.stdout).lines().next().unwrap_or("").trim().to_string();
    if t.is_empty() { None } else { Some(t.chars().take(60).collect()) }
}

fn install_log_path(data_dir: &std::path::Path) -> PathBuf {
    data_dir.join(format!("install-{}.log", chrono::Local::now().format("%Y%m%d-%H%M%S")))
}

fn tail_text(out: &std::process::Output, n: usize) -> String {
    let mut s = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    if s.len() > n {
        s = format!("…{}", &s[s.len() - n..]);
    }
    s.replace('\n', " ")
}
