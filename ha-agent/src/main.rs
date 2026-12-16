mod accounts;
mod backup;
mod discover;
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
mod update;
mod util;

use clap::{Parser, Subcommand};
use std::net::SocketAddr;

/// 单设备单 Agent 互斥锁：同一台机器只允许一个 agent 运行
fn acquire_single_instance_lock() -> Result<(), String> {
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
        use std::io::Write;
        let dir = std::path::PathBuf::from("/var/lib/mssql-ha");
        std::fs::create_dir_all(&dir).map_err(|e| format!("创建锁目录失败：{}", e))?;
        let lock = dir.join("agent.lock");
        for _ in 0..2 {
            match std::fs::OpenOptions::new().write(true).create_new(true).open(&lock) {
                Ok(mut f) => {
                    let _ = write!(f, "{}", std::process::id());
                    return Ok(());
                }
                Err(_) => {
                    let pid = std::fs::read_to_string(&lock).unwrap_or_default().trim().to_string();
                    let alive = !pid.is_empty() && std::path::Path::new(&format!("/proc/{}", pid)).exists();
                    if alive {
                        return Err("检测到本机已有 agent 正在运行，禁止重复启动".into());
                    }
                    let _ = std::fs::remove_file(&lock);
                }
            }
        }
        Err("获取 agent 单实例锁失败".into())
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

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // rustls 同时启用了 aws-lc-rs 与 ring，需显式安装进程级默认 provider，否则 builder()/握手时 panic
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    tracing_subscriber::fmt().with_env_filter("info").try_init().ok();
    let cli = Cli::parse();
    let (port, dir) = match &cli.cmd {
        Cmd::Status => (18630u16, data_dir(18630)),
        Cmd::Serve { port } => (*port, data_dir(*port)),
        Cmd::Install { port } => (*port, data_dir(*port)),
        Cmd::Uninstall => (18630u16, data_dir(18630)),
    };
    let data_dir = dir;
    std::fs::create_dir_all(&data_dir).ok();
    if matches!(cli.cmd, Cmd::Serve { .. }) {
        if let Err(e) = acquire_single_instance_lock() {
            eprintln!("{}", e);
            std::process::exit(1);
        }
    }

    match cli.cmd {
        Cmd::Status => {
            let st = rpc::AppState::new(data_dir, 18630);
            let c = st.cluster.read().await;
            println!("{}", serde_json::to_string_pretty(&*c).unwrap());
        }
        Cmd::Serve { port } => {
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
            let mut listeners = Vec::new();
            let loopback = SocketAddr::from(([127, 0, 0, 1], port));
            match tokio::net::TcpListener::bind(loopback).await {
                Ok(l) => listeners.push(l),
                Err(e) => tracing::warn!("loopback {} 监听失败: {}", loopback, e),
            }
            if let Ok(ip) = rpc::local_ip().parse::<std::net::IpAddr>() {
                if !ip.is_loopback() {
                    let lan = SocketAddr::new(ip, port);
                    match tokio::net::TcpListener::bind(lan).await {
                        Ok(l) => listeners.push(l),
                        Err(e) => tracing::warn!("节点地址 {} 监听失败: {}", lan, e),
                    }
                }
            }
            if listeners.is_empty() {
                return Err(anyhow::anyhow!("无法监听任何 agent 地址 :{}", port));
            }
            // TLS 自签证书 + 客户端 pin：所有 RPC 走 HTTPS，杜绝局域网明文调用/嗅探
            let mut sans = vec![rpc::local_ip()];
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
            let mut join_handles = Vec::new();
            for listener in listeners {
                let app_c = app.clone();
                let cfg = rustls_cfg.clone();
                join_handles.push(tokio::spawn(async move {
                    match listener.into_std() {
                        Ok(std_listener) => {
                            let _ = axum_server::from_tcp_rustls(std_listener, cfg)
                                .serve(app_c.into_make_service_with_connect_info::<SocketAddr>())
                                .await;
                        }
                        Err(e) => tracing::warn!("listener 转换失败：{}", e),
                    }
                }));
            }
            tracing::info!("ha-agent listening (HTTPS) on loopback/node ip port {}", port);
            for h in join_handles {
                let _ = h.await;
            }
        }
        Cmd::Install { port } => {
            if let Err(e) = service_install(port) {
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

/// 安装并启动本机系统服务（Windows SCM / Linux systemd），需管理员/root 身份。
fn service_install(port: u16) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("获取可执行文件路径失败：{}", e))?;
    let exe_str = exe.display().to_string();
    #[cfg(windows)]
    {
        const NAME: &str = "MssqlHAAgent";
        let bin = format!("\"{}\" serve --port {}", exe_str, port);
        let _ = std::process::Command::new("sc.exe").args(["stop", NAME]).output();
        let _ = std::process::Command::new("sc.exe").args(["delete", NAME]).output();
        let out = std::process::Command::new("sc.exe")
            .args(["create", NAME, "binPath=", &bin, "start=", "auto", "DisplayName=", "MssqlHA Agent"])
            .output()
            .map_err(|e| format!("调用 sc.exe 失败：{}", e))?;
        if !out.status.success() {
            return Err(format!("创建 Windows 服务失败（请以管理员身份运行）：{}", String::from_utf8_lossy(&out.stderr).trim()));
        }
        let out = std::process::Command::new("sc.exe").args(["start", NAME]).output()
            .map_err(|e| format!("启动服务失败：{}", e))?;
        if !out.status.success() {
            return Err(format!("启动 Windows 服务失败：{}", String::from_utf8_lossy(&out.stderr).trim()));
        }
        println!("已安装并启动 Windows 服务 {}（{} serve --port {}）", NAME, exe_str, port);
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        const UNIT: &str = "/etc/systemd/system/mssqlha-agent.service";
        let unit = format!(
            "[Unit]\nDescription=MssqlHA Agent\nAfter=network.target\n\n[Service]\nType=simple\nExecStart=\"{}\" serve --port {}\nRestart=always\nRestartSec=3\n\n[Install]\nWantedBy=multi-user.target\n",
            exe_str, port
        );
        std::fs::write(UNIT, unit)
            .map_err(|e| format!("写入 systemd 单元失败（请以 root 身份运行）：{}", e))?;
        let st = std::process::Command::new("systemctl").args(["daemon-reload"]).status()
            .map_err(|e| format!("调用 systemctl 失败：{}", e))?;
        if !st.success() { return Err("systemctl daemon-reload 失败".into()); }
        let st = std::process::Command::new("systemctl").args(["enable", "--now", "mssqlha-agent.service"]).status()
            .map_err(|e| format!("调用 systemctl 失败：{}", e))?;
        if !st.success() { return Err("启用 systemd 服务 mssqlha-agent.service 失败".into()); }
        println!("已安装并启动 systemd 服务 mssqlha-agent.service（{} serve --port {}）", exe_str, port);
        Ok(())
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = (exe, port);
        Err("当前平台不支持服务安装（仅支持 Windows / Linux systemd）".into())
    }
}

/// 卸载本机系统服务（Windows SCM / Linux systemd），需管理员/root 身份。
fn service_uninstall() -> Result<(), String> {
    #[cfg(windows)]
    {
        const NAME: &str = "MssqlHAAgent";
        let _ = std::process::Command::new("sc.exe").args(["stop", NAME]).output();
        let out = std::process::Command::new("sc.exe").args(["delete", NAME]).output()
            .map_err(|e| format!("调用 sc.exe 失败：{}", e))?;
        if !out.status.success() {
            return Err(format!("卸载 Windows 服务失败（请以管理员身份运行）：{}", String::from_utf8_lossy(&out.stderr).trim()));
        }
        println!("已卸载 Windows 服务 {}", NAME);
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        const UNIT: &str = "/etc/systemd/system/mssqlha-agent.service";
        let _ = std::process::Command::new("systemctl").args(["disable", "--now", "mssqlha-agent.service"]).status();
        match std::fs::remove_file(UNIT) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("删除 systemd 单元失败（请以 root 身份运行）：{}", e)),
        }
        let _ = std::process::Command::new("systemctl").args(["daemon-reload"]).status();
        println!("已卸载 systemd 服务 mssqlha-agent.service");
        Ok(())
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        Err("当前平台不支持服务卸载（仅支持 Windows / Linux systemd）".into())
    }
}

/// 单设备单 agent 统一数据目录；首次升级从旧 agents/18630 或旧根目录迁移配置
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

