mod accounts;
mod backup;
mod discover;
mod docker_api;
mod model;
mod net;
mod maintenance;
mod mssql;
mod pairing;
mod proxy;
mod registry;
mod rpc;
mod security;
mod setup;
mod sync;
mod sys;
mod update;
mod util;
#[cfg(windows)]
mod winservice;

use clap::{Parser, Subcommand};
use std::net::SocketAddr;

/// 单设备单 Agent 互斥锁：同一台机器只允许一个 agent 运行
pub(crate) fn acquire_single_instance_lock() -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        #[link(name = "kernel32")]
        extern "system" {
            fn CreateMutexW(attrs: *mut c_void, owner: i32, name: *const u16) -> *mut c_void;
            fn GetLastError() -> u32;
        }
        let name: Vec<u16> = "Global\\MssqlHA-Agent\0".encode_utf16().collect();
        let h = unsafe { CreateMutexW(std::ptr::null_mut(), 0, name.as_ptr()) };
        if h.is_null() { return Err("创建 agent 互斥锁失败".into()); }
        if unsafe { GetLastError() } == 183 {
            return Err("检测到本机已有 agent 正在运行，禁止重复启动".into());
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        use std::os::fd::AsRawFd;
        let dir = std::path::PathBuf::from("/var/lib/mssql-ha");
        std::fs::create_dir_all(&dir).map_err(|e| format!("创建锁目录失败：{}", e))?;
        let lock = dir.join("agent.lock");
        let f = std::fs::OpenOptions::new().read(true).write(true).create(true).open(&lock)
            .map_err(|e| format!("打开锁文件失败：{}", e))?;
        let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::WouldBlock {
                return Err("检测到本机已有 agent 正在运行，禁止重复启动".into());
            }
            return Err(format!("获取 agent 单实例锁失败：{}", err));
        }
        std::mem::forget(f);
        Ok(())
    }
}

#[derive(Parser)]
#[command(name = "ha-agent", version)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// 启动 :18630 联合服务（前台；注册为 Service/systemd 后由系统拉起）
    Serve {
        #[arg(long, default_value_t = 18630)]
        port: u16,
        /// 数据目录覆盖（Windows 服务安装时显式传入安装用户的数据目录）
        #[arg(long)]
        data_dir: Option<String>,
    },
    /// 本机状态速查
    Status,
    /// 安装并启动系统服务（Windows 服务 / Linux systemd），需管理员/root 身份
    Install {
        #[arg(long, default_value_t = 18630)]
        port: u16,
    },
    /// 卸载系统服务，需管理员/root 身份
    Uninstall,
}

fn main() -> anyhow::Result<()> {
    // rustls 同时启用了 aws-lc-rs 与 ring，需显式安装进程级默认 provider，否则 builder()/握手时 panic
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    // SQL Server 容器使用自签证书，tiberius trust_cert 每次连接都会打 trust 警告；只保留其 error 日志
    tracing_subscriber::fmt().with_env_filter("info,tiberius=error").try_init().ok();
    let cli = Cli::parse();
    let dir = match &cli.cmd {
        Cmd::Status | Cmd::Uninstall => data_dir(18630),
        Cmd::Serve { port, data_dir: dd } => dd.as_ref()
            .filter(|s| !s.trim().is_empty())
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| data_dir(*port)),
        Cmd::Install { port } => data_dir(*port),
    };
    let data_dir = dir;
    std::fs::create_dir_all(&data_dir).ok();
    security::set_data_dir(&data_dir);

    match cli.cmd {
        Cmd::Status => {
            let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
            rt.block_on(async {
                let st = rpc::AppState::new(data_dir, 18630);
                let c = st.cluster.read().await;
                println!("{}", serde_json::to_string_pretty(&*c).unwrap());
            });
        }
        Cmd::Serve { port, .. } => {
            run_serve_entry(port, data_dir)?;
        }
        Cmd::Install { port } => {
            if let Some(reason) = unsupported_container_reason() {
                eprintln!("{}", reason);
                std::process::exit(1);
            }
            if let Err(e) = service_install(port, &data_dir.to_string_lossy()) {
                eprintln!("{}", e);
                std::process::exit(1);
            }
        }
        Cmd::Uninstall => {
            if let Err(e) = service_uninstall() {
                eprintln!("{}", e);
                std::process::exit(1);
            }
        }
    }
    Ok(())
}

/// 前台/服务统一入口：Windows 先尝试 SCM 服务模式，交互式（1063）回落前台；随后获取单实例锁。
fn run_serve_entry(port: u16, data_dir: std::path::PathBuf) -> anyhow::Result<()> {
    if let Some(reason) = unsupported_container_reason() {
        eprintln!("{}", reason);
        std::process::exit(1);
    }
    #[cfg(windows)]
    {
        if winservice::try_run_as_service(port, data_dir.clone()).map_err(anyhow::Error::msg)? {
            return Ok(());
        }
    }
    if let Err(e) = acquire_single_instance_lock() {
        eprintln!("{}", e);
        std::process::exit(1);
    }
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let stop = std::sync::Arc::new(tokio::sync::Notify::new());
    let stop_sig = stop.clone();
    rt.spawn(async move {
        wait_shutdown_signal().await;
        tracing::info!("收到退出信号，准备停止");
        stop_sig.notify_one();
    });
    rt.block_on(serve_inner(port, data_dir, Some(stop)))
}

/// 容器运行时（SIGTERM）与交互运行（Ctrl+C）优雅退出信号。
async fn wait_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).ok();
        let mut int = signal(SignalKind::interrupt()).ok();
        if let Some(t) = term.as_mut() {
            if let Some(i) = int.as_mut() {
                tokio::select! { _ = t.recv() => {}, _ = i.recv() => {} }
            } else {
                t.recv().await;
            }
        } else if let Some(i) = int.as_mut() {
            i.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// 退出前摘掉本进程绑定的 VIP，避免容器停止后宿主机网卡残留。
async fn cleanup_vips(st: &std::sync::Arc<rpc::AppState>) {
    let (vip, vip_ro) = {
        let c = st.cluster.read().await;
        (c.vip_rw.clone(), c.vip_ro.clone())
    };
    let mut seen = std::collections::HashSet::new();
    for v in [vip, vip_ro] {
        let v = v.trim().to_string();
        if v.is_empty() || !seen.insert(v.clone()) { continue; }
        match crate::net::unbind_vip(&v) {
            Ok(msg) => tracing::info!("退出清理 VIP {}: {}", v, msg),
            Err(e) => tracing::warn!("退出清理 VIP {} 失败: {}", v, e),
        }
    }
}

async fn serve_listener(
    listener: tokio::net::TcpListener,
    app: axum::Router,
    cfg: axum_server::tls_rustls::RustlsConfig,
) {
    match listener.into_std() {
        Ok(std_listener) => {
            let _ = axum_server::from_tcp_rustls(std_listener, cfg)
                .serve(app.into_make_service_with_connect_info::<SocketAddr>())
                .await;
        }
        Err(e) => tracing::warn!("listener 转换失败：{}", e),
    }
}

async fn bind_lan_listener(
    ip: &str,
    port: u16,
    app: &axum::Router,
    cfg: &axum_server::tls_rustls::RustlsConfig,
) -> Option<tokio::task::JoinHandle<()>> {
    let Ok(ip) = ip.parse::<std::net::IpAddr>() else { return None; };
    if ip.is_loopback() { return None; }
    let addr = SocketAddr::new(ip, port);
    match tokio::net::TcpListener::bind(addr).await {
        Ok(listener) => Some(tokio::spawn(serve_listener(listener, app.clone(), cfg.clone()))),
        Err(e) => {
            tracing::warn!("节点地址 {} 绑定失败：{}", addr, e);
            None
        }
    }
}

/// 联合服务主体；stop 为 Windows 服务控制处理器用于请求退出的通知。
pub(crate) async fn serve_inner(
    port: u16,
    data_dir: std::path::PathBuf,
    stop: Option<std::sync::Arc<tokio::sync::Notify>>,
) -> anyhow::Result<()> {
    // 等待本机局域网 IP 就绪后再初始化状态和绑定监听，避免缓存回退地址或只监听回环
    let mut self_ip = rpc::local_ip();
    for _ in 0..60 {
        if !self_ip.is_empty() && self_ip != "127.0.0.1" && self_ip != "::1" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        self_ip = rpc::local_ip();
    }
    if self_ip.is_empty() || self_ip == "127.0.0.1" || self_ip == "::1" {
        return Err(anyhow::anyhow!("本机局域网 IP 尚未就绪，推迟启动等待重试"));
    }
    // 放行 Agent RPC 与 UDP 广播发现端口，避免重装系统后防火墙默认拦截导致无法发现
    #[cfg(windows)]
    {
        if let Err(e) = crate::sys::firewall_ensure(&format!("MssqlHA-Agent-{}", port), port) {
            tracing::warn!("放行 Agent TCP {} 防火墙规则失败: {}", port, e);
        }
        if let Err(e) = crate::sys::firewall_ensure_udp(
            &format!("MssqlHA-Agent-{}", discover::DISCOVER_PORT),
            discover::DISCOVER_PORT,
        ) {
            tracing::warn!("放行发现 UDP {} 防火墙规则失败: {}", discover::DISCOVER_PORT, e);
        }
    }
    let st = rpc::AppState::new(data_dir.clone(), port);
    // 进程重启后恢复 VIP（仅运行态），避免 VIP 因重启丢失
    tokio::spawn(rpc::restore_vip_on_boot(st.clone()));
    // UDP :18631 广播发现应答 + mDNS 发布：只对“未入集群”的节点生效，
    // 加入集群后自动闭嘴（集群通过 VIP 访问，不再暴露节点）。
    tokio::spawn(discover::spawn_responder(st.clone()));
    tokio::spawn(discover::spawn_mdns(st.clone()));
    // 节点健康巡检 + 自动选主：5 秒一轮刷新各节点在线/数据库运行状态（重装库 → 未就绪）
    tokio::spawn(rpc::spawn_peer_watch(st.clone()));
    // 数据同步（日志传送）后台循环：主节点备份日志，从节点拉取并还原
    tokio::spawn(sync::spawn_sync(st.clone()));
    // 维护计划调度：定时备份/索引/日志/完整性检查/备份校验/清理，仅主节点执行
    tokio::spawn(maintenance::spawn_scheduler(st.clone()));
    // 启动时补登记本机实例归属到共享注册表
    tokio::spawn(rpc::backfill_ownership(st.clone()));
    // 老版本升级：拆分 ha_admin 管理账户 / ha_sys 集群通信账户
    tokio::spawn(rpc::migrate_legacy_hasy(st.clone()));
    // VIP 统一入口：VIP:1433 转发到本机 SQL 实例端口；VIP:18630 固定转发到本机 agent 实际端口
    tokio::spawn(proxy::spawn_vip_proxy(st.clone()));
    let app = rpc::router(st.clone());
    // TLS 自签证书 + 客户端 pin：所有 RPC 走 HTTPS，杜绝局域网明文调用/嗅探
    let mut sans = vec![self_ip.clone()];
    {
        let c = st.cluster.read().await;
        if !c.vip_rw.is_empty() { sans.push(c.vip_rw.clone()); }
        if !c.vip_ro.is_empty() { sans.push(c.vip_ro.clone()); }
    }
    let (cert_pem, key_pem) = match security::load_or_create_identity(&data_dir, sans) {
        Ok(v) => v,
        Err(e) => return Err(anyhow::anyhow!("TLS 证书初始化失败：{}", e)),
    };
    let tls_cfg = match security::server_config(&cert_pem, &key_pem) {
        Ok(c) => c,
        Err(e) => return Err(anyhow::anyhow!("TLS 服务端配置失败：{}", e)),
    };
    let rustls_cfg = axum_server::tls_rustls::RustlsConfig::from_config(std::sync::Arc::new(tls_cfg));
    let loopback = SocketAddr::from(([127, 0, 0, 1], port));
    let mut loopback_handle = match tokio::net::TcpListener::bind(loopback).await {
        Ok(listener) => Some(tokio::spawn(serve_listener(listener, app.clone(), rustls_cfg.clone()))),
        Err(e) => { tracing::warn!("loopback {} 监听失败: {}", loopback, e); None }
    };
    let mut active_ip = String::new();
    let mut lan_handle = match bind_lan_listener(&self_ip, port, &app, &rustls_cfg).await {
        Some(h) => { active_ip = self_ip.clone(); Some(h) }
        None => None,
    };
    if loopback_handle.is_none() && lan_handle.is_none() {
        return Err(anyhow::anyhow!("无法监听任何 agent 地址 :{}", port));
    }
    tracing::info!("ha-agent listening (HTTPS) on loopback/node ip port {}", port);
    // 定时检测主 IP 变化，网络切换后自动在新地址重绑监听，避免旧 IP 缓存导致失联
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(2));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let stop_wait = async move {
        match stop {
            Some(s) => s.notified().await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(stop_wait);
    loop {
        tokio::select! {
            _ = &mut stop_wait => {
                tracing::info!("收到服务停止请求，准备退出");
                break;
            }
            _ = tick.tick() => {
                let _ = rpc::refresh_local_ip();
                let want = rpc::local_ip();
                if !want.is_empty() && want != active_ip && want != "127.0.0.1" && want != "::1" {
                    if let Some(h) = bind_lan_listener(&want, port, &app, &rustls_cfg).await {
                        let old = lan_handle.replace(h);
                        if let Some(old) = old { old.abort(); }
                        tracing::info!("本机 IP 变化 {} -> {}，已重绑监听", if active_ip.is_empty() { "-" } else { active_ip.as_str() }, want);
                        active_ip = want;
                    }
                }
            }
        }
    }
    if let Some(h) = loopback_handle.take() { h.abort(); }
    if let Some(h) = lan_handle.take() { h.abort(); }
    cleanup_vips(&st).await;
    Ok(())
}

/// 安装并启动本机系统服务（Windows SCM / Linux systemd），需管理员/root 身份。
/// data_dir 显式写入服务命令行，避免 LocalSystem 服务落到系统 profile 目录读不到当前集群数据。
fn service_install(port: u16, data_dir: &str) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("获取可执行文件路径失败：{}", e))?;
    let exe_str = exe.display().to_string();
    #[cfg(windows)]
    {
        const NAME: &str = "MssqlHAAgent";
        crate::sys::service_install(NAME, "MssqlHA Agent", &exe_str, port, data_dir)?;
        println!("已安装并启动 Windows 服务 {}（{} serve --port {} --data-dir \"{}\"）", NAME, exe_str, port, data_dir);
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        crate::sys::service_install("mssqlha-agent", "MssqlHA Agent", &exe_str, port, data_dir)?;
        println!("已安装并启用 systemd 服务 mssqlha-agent.service（{} serve --port {} --data-dir \"{}\"）", exe_str, port, data_dir);
        Ok(())
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = (exe_str, data_dir);
        Err("当前平台不支持服务安装，仅支持 Windows / Linux systemd".into())
    }
}

/// 卸载本机系统服务（Windows SCM / Linux systemd），需要管理员/root 权限。
fn service_uninstall() -> Result<(), String> {
    #[cfg(windows)]
    {
        const NAME: &str = "MssqlHAAgent";
        crate::sys::service_uninstall(NAME)?;
        println!("已卸载 Windows 服务 {}", NAME);
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        crate::sys::service_uninstall("mssqlha-agent")?;
        println!("已卸载 systemd 服务 mssqlha-agent.service");
        Ok(())
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        Err("当前平台不支持服务卸载，仅支持 Windows / Linux systemd".into())
    }
}

fn data_dir(_port: u16) -> std::path::PathBuf {
    if let Ok(v) = std::env::var("MSSQLHA_DATA_DIR") {
        let v = v.trim().to_string();
        if !v.is_empty() {
            return std::path::PathBuf::from(v);
        }
    }
    let base = dirs::data_local_dir().map(|d| d.join("MssqlHA")).unwrap_or_else(|| std::path::PathBuf::from("./data"));
    let dir = base.join("agent");
    if !dir.exists() {
        let legacy = if base.join("agents").join("18630").join("cluster.json").exists() {
            base.join("agents").join("18630")
        } else { base.clone() };
        if legacy.join("cluster.json").exists() || legacy.join("nodes.json").exists() {
            let _ = std::fs::create_dir_all(&dir);
            for f in ["cluster.json", "nodes.json", "plan.json", "sync.json", "accounts.json", "node_fp.txt"] {
                let src = legacy.join(f);
                if src.is_file() { let _ = std::fs::copy(&src, dir.join(f)); }
            }
        }
    }
    dir
}

#[cfg(any(target_os = "linux", test))]
const WINDOWS_CONTAINER_UNSUPPORTED: &str = "不支持在 Windows 主机上的容器中运行 ha-agent（WSL2/Docker Desktop/Podman machine 等）。请改用原生 Windows 服务部署：ha-agent.exe install 或 ha-agent.exe serve；Windows 上仅 SQL Server 实例可以使用容器部署（MSSQL_INSTALL_MODE=docker|podman）。";

/// 仅当明确处于容器内且内核来自 Windows/WSL 时拒绝；原生 Linux 或非容器环境不受影响。
#[cfg(any(target_os = "linux", test))]
fn windows_container_block(osrelease: &str, proc_version: &str, in_container: bool) -> Option<&'static str> {
    if !in_container {
        return None;
    }
    let osrelease = osrelease.to_ascii_lowercase();
    let proc_version = proc_version.to_ascii_lowercase();
    let windows_kernel = osrelease.contains("microsoft")
        || osrelease.contains("wsl")
        || proc_version.contains("microsoft")
        || proc_version.contains("wsl");
    windows_kernel.then_some(WINDOWS_CONTAINER_UNSUPPORTED)
}

#[cfg(target_os = "linux")]
fn unsupported_container_reason() -> Option<&'static str> {
    let proc1_env = std::fs::read("/proc/1/environ").unwrap_or_default();
    let container_env = proc1_env
        .split(|b| *b == 0)
        .any(|kv| kv == b"container=podman" || kv == b"container=docker");
    let in_container = std::path::Path::new("/.dockerenv").exists()
        || std::path::Path::new("/run/.containerenv").exists()
        || container_env
        || std::fs::read_to_string("/proc/1/cgroup")
            .map(|s| {
                let s = s.to_ascii_lowercase();
                s.contains("docker") || s.contains("podman") || s.contains("kubepods") || s.contains("libpod")
            })
            .unwrap_or(false);
    if !in_container {
        return None;
    }
    let osrelease = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
    let version = std::fs::read_to_string("/proc/version").unwrap_or_default();
    windows_container_block(&osrelease, &version, true)
}

#[cfg(not(target_os = "linux"))]
fn unsupported_container_reason() -> Option<&'static str> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_container_on_windows_wsl_kernel() {
        assert!(windows_container_block(
            "6.18.58.1-microsoft-standard-WSL2",
            "Linux version 6.18.58.1-microsoft-standard-WSL2",
            true
        )
        .is_some());
        assert!(windows_container_block("5.15.0-wsl2", "", true).is_some());
    }

    #[test]
    fn allows_linux_and_non_container() {
        assert!(windows_container_block("6.8.0-1018-azure", "Linux version 6.8.0", true).is_none());
        assert!(windows_container_block(
            "6.18.58.1-microsoft-standard-WSL2",
            "Linux version 6.18.58.1-microsoft-standard-WSL2",
            false
        )
        .is_none());
    }
}
