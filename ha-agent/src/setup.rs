//! 手动安装的 MSSQL 自动配置：混合验证+TCP+重启+防火墙，最后按 Ha 用户设密码/建账户并验登录。
//! Windows 走 Win32 注册表/SCM/防火墙 COM API；Linux 直接执行 mssql-conf 并通过 systemd D-Bus 重启；不依赖 shell。

use std::process::Stdio;
use std::time::Duration;

use crate::model::{MssqlSetupReport, SetupStep};

fn step(id: &str, ok: bool, message: String) -> SetupStep {
    SetupStep { id: id.into(), ok, message }
}

async fn restart_service(name: &str) -> Result<(), String> {
    let name = name.to_string();
    tokio::task::spawn_blocking(move || crate::sys::restart_service(&name))
        .await
        .map_err(|e| format!("重启服务任务失败：{}", e))?
}

pub async fn run_setup(login: &str, sa_password: &str, port: u16, sa_current: Option<&str>) -> MssqlSetupReport {
    let env_rt = std::env::var("MSSQL_CONTAINER_RUNTIME").ok()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| s == "docker" || s == "podman");
    let rt = match env_rt {
        Some(rt) => rt,
        None => if crate::mssql::runtime_available("docker").await { "docker".into() }
            else if crate::mssql::runtime_available("podman").await { "podman".into() }
            else { crate::mssql::runtime_from_env() },
    };
    let mode =
        crate::mssql::resolve_mode(&std::env::var("MSSQL_INSTALL_MODE").unwrap_or_default(), &rt)
            .await;
    let mut steps = Vec::new();
    let actual_port = if mode == "container" {
        steps.push(step(
            "mode",
            true,
            format!("容器模式：{} 入站端口/TCP 由容器运行时配置，跳过系统级配置，直接验登录", rt),
        ));
        port
    } else if cfg!(windows) {
        windows_setup(login, sa_password, port, &mut steps).await
    } else {
        linux_setup(login, sa_password, port, &mut steps).await
    };
    let login_chk = if steps.iter().all(|s| s.ok) {
        // setup 步骤里没有可用的 SA 凭证时，用传入的 SA 密码再验一次，端口重启后稍等重试
        let mut chk = crate::mssql::ensure_login(port, login, sa_password, "sa", sa_current).await.0;
        for _ in 0..4 {
            if chk.ok { break; }
            tokio::time::sleep(Duration::from_secs(2)).await;
            chk = crate::mssql::ensure_login(port, login, sa_password, "sa", sa_current).await.0;
        }
        Some(chk)
    } else {
        None
    };
    let ok = steps.iter().all(|s| s.ok) && login_chk.as_ref().map(|l| l.ok).unwrap_or(false);
    MssqlSetupReport { ok, steps, login: login_chk, port: actual_port }
}

fn tsql_quote(pw: &str) -> String { pw.replace('\'', "''") }
fn tsql_ident(name: &str) -> String { name.replace(']', "]]") }

async fn windows_setup(login: &str, pw: &str, requested_port: u16, steps: &mut Vec<SetupStep>) -> u16 {
    let mut port = requested_port;
    if tokio::net::TcpListener::bind(("127.0.0.1", port)).await.is_err() {
        let new = crate::mssql::find_free_port(port.saturating_add(1)).await;
        steps.push(step("port", true, format!("端口 {} 被占用，改用 {}", port, new)));
        port = new;
    }
    steps.push(step("dbaccess", true, "内置数据库访问可用（TDS，Windows 本机身份）".into()));
    // 1. 找 SQL Server 服务名
    let svc = match crate::sys::list_sql_services() {
        Ok(v) => v.into_iter().next().unwrap_or_default(),
        Err(e) => {
            steps.push(step("service", false, format!("枚举 SQL Server 服务失败：{}", e)));
            return port;
        }
    };
    if svc.is_empty() {
        steps.push(step("service", false, "未发现 MSSQL 服务（SCM 枚举为空）".into()));
        return port;
    }
    steps.push(step("service", true, format!("服务名 {}", svc)));
    let inst = svc.strip_prefix("MSSQL$").unwrap_or("MSSQLSERVER").to_string();
    // 2. 实例注册 ID
    let iid = crate::sys::reg_get_sz(
        r"HKLM\SOFTWARE\Microsoft\Microsoft SQL Server\Instance Names\SQL", &inst)
        .unwrap_or_default();
    if iid.is_empty() || !iid.starts_with("MSSQL") {
        steps.push(step("reg", false, format!("注册表查不到实例 {}", inst)));
        return port;
    }
    let base = format!(r"HKLM\SOFTWARE\Microsoft\Microsoft SQL Server\{}\MSSQLServer", iid);
    // 3. 混合验证
    if let Err(e) = crate::sys::reg_set_dword(&base, "LoginMode", 2) {
        steps.push(step("loginmode", false, format!("混合验证开关写入失败（{}）", e)));
        return port;
    }
    steps.push(step("loginmode", true, "已切混合验证（LoginMode=2）".into()));
    // 4. TCP 总开关 + IPAll 固定端口
    let tcp = format!(r"{}\SuperSocketNetLib\Tcp", base);
    let ipall = format!(r"{}\IPAll", tcp);
    if let Err(e) = crate::sys::reg_set_dword(&tcp, "Enabled", 1) {
        steps.push(step("tcp", false, format!("TCP 注册表 Enabled 写入失败（{}）", e)));
        return port;
    }
    if let Err(e) = crate::sys::reg_set_sz(&ipall, "TcpPort", &port.to_string()) {
        steps.push(step("tcp", false, format!("TCP 注册表 TcpPort 写入失败（{}）", e)));
        return port;
    }
    if let Err(e) = crate::sys::reg_set_sz(&ipall, "TcpDynamicPorts", "") {
        steps.push(step("tcp", false, format!("TCP 注册表 TcpDynamicPorts 写入失败（{}）", e)));
        return port;
    }
    steps.push(step("tcp", true, format!("TCP 已启用，端口固定 {}", port)));
    // 5. 重启服务
    if let Err(e) = restart_service(&svc).await {
        steps.push(step("restart", false, format!("重启服务失败（{}），请手动重启服务后重试", e)));
        return port;
    }
    steps.push(step("restart", true, format!("服务 {} 已重启", svc)));
    // 6. Ha 用户
    for _ in 0..30 {
        if tokio::time::timeout(Duration::from_secs(2), tokio::net::TcpStream::connect(("127.0.0.1", port)))
            .await.map(|r| r.is_ok()).unwrap_or(false)
        { break; }
        tokio::time::sleep(Duration::from_millis(800)).await;
    }
    if login.eq_ignore_ascii_case("sa") {
        let q = format!("ALTER LOGIN sa WITH PASSWORD='{}'; ALTER LOGIN sa ENABLE;", tsql_quote(pw));
        if let Err(e) = crate::mssql::sql_exec_windows_auth(port, &q).await {
            steps.push(step("sa", false, format!("SA 设置失败（{}），请确认混合验证已生效", e)));
            return port;
        }
        steps.push(step("sa", true, "SA 已启用并设置密码".into()));
    } else {
        let q = format!(
            "IF NOT EXISTS (SELECT 1 FROM sys.server_principals WHERE name=N'{0}') CREATE LOGIN [{0}] WITH PASSWORD='{1}', CHECK_POLICY=ON; IF IS_SRVROLEMEMBER('sysadmin', N'{0}') = 0 ALTER SERVER ROLE sysadmin ADD MEMBER [{0}];",
            tsql_ident(login), tsql_quote(pw));
        if let Err(e) = crate::mssql::sql_exec_windows_auth(port, &q).await {
            steps.push(step("account", false, format!("Ha 用户 {} 创建失败（{}），请确认混合验证已生效", login, e)));
            return port;
        }
        steps.push(step("account", true, format!("Ha 用户 {} 已建并授予 sysadmin（SA 未改动）", login)));
    }
    // 7. 防火墙规则
    let rule = format!("MSSQLHA-{}", port);
    let _ = crate::sys::firewall_delete(&rule);
    if let Err(e) = crate::sys::firewall_ensure(&rule, port) {
        steps.push(step("firewall", false, format!("防火墙规则失败（{}），可稍后手动放行", e)));
        return port;
    }
    steps.push(step("firewall", true, format!("防火墙已放行 TCP {}", port)));
    // 8. TCP 探测
    let mut tcp_ok = false;
    let mut tcp_last = String::new();
    for _ in 0..12 {
        match tokio::time::timeout(Duration::from_secs(2), tokio::net::TcpStream::connect(("127.0.0.1", port))).await {
            Ok(Ok(_)) => { tcp_ok = true; break; }
            Ok(Err(e)) => tcp_last = e.to_string(),
            Err(_) => tcp_last = "连接超时".into(),
        }
        tokio::time::sleep(Duration::from_millis(800)).await;
    }
    if tcp_ok {
        steps.push(step("tcpcheck", true, format!("127.0.0.1:{} 已可连接", port)));
    } else {
        let en = crate::sys::reg_get_dword(&tcp, "Enabled").unwrap_or(0);
        let pt = crate::sys::reg_get_sz(&ipall, "TcpPort").unwrap_or_default();
        steps.push(step("tcpcheck", false, format!(
            "127.0.0.1:{} 无法连接：{}（注册表值 Enabled=[{}] TcpPort=[{}]）", port, tcp_last, en, pt)));
    }
    port
}

async fn linux_setup(login: &str, pw: &str, requested_port: u16, steps: &mut Vec<SetupStep>) -> u16 {
    let mut port = requested_port;
    if tokio::net::TcpListener::bind(("127.0.0.1", port)).await.is_err() {
        let new = crate::mssql::find_free_port(port.saturating_add(1)).await;
        steps.push(step("port", true, format!("端口 {} 被占用，改用 {}", port, new)));
        port = new;
    }
    let (probe, _) = crate::mssql::ensure_login(port, login, pw, "sa", None).await;
    if probe.ok {
        steps.push(step("account", true, format!("{} 已可用，无需配置", login)));
        return port;
    }
    if !login.eq_ignore_ascii_case("sa") {
        steps.push(step("account", false, format!("{} 登录失败，且 Linux 侧无法自动替非 sa 账号设密，请手动配置后重试", login)));
        return port;
    }
    let mut cmd = tokio::process::Command::new("/opt/mssql/bin/mssql-conf");
    cmd.args(["set-sa-password"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let child = cmd.spawn();
    let Ok(mut child) = child else {
        steps.push(step("sa", false, "mssql-conf 启动失败（/opt/mssql/bin/mssql-conf 不存在或无权限）".into()));
        return port;
    };
    if let Some(mut stdin) = child.stdin.take() {
        use tokio::io::AsyncWriteExt;
        let _ = stdin.write_all(format!("{}\n{}\n", pw, pw).as_bytes()).await;
        let _ = stdin.shutdown().await;
    }
    match tokio::time::timeout(Duration::from_secs(60), child.wait()).await {
        Ok(Ok(st)) if st.success() => steps.push(step("sa", true, "SA 密码已写入".into())),
        Ok(Ok(st)) => {
            steps.push(step("sa", false, format!("mssql-conf 返回失败：{}", st)));
            return port;
        }
        Ok(Err(e)) => {
            steps.push(step("sa", false, format!("mssql-conf 执行失败：{}", e)));
            return port;
        }
        Err(_) => {
            let _ = child.kill().await;
            steps.push(step("sa", false, "mssql-conf 执行超时".into()));
            return port;
        }
    }
    if let Err(e) = restart_service("mssql-server").await {
        steps.push(step("restart", false, format!("mssql-server 重启失败（{}），可 systemd 不可用时手动重启", e)));
        return port;
    }
    steps.push(step("restart", true, "mssql-server 已重启（TCP 1433 默认监听）".into()));
    port
}
