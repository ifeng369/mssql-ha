//! 手动安装的 MSSQL 自动配置：混合验证+TCP+重启+防火墙，最后按Ha用户设密码/建账户并验登录。
//!
//! - 容器模式：账户/TCP 出厂即开，跳过系统配置，直接验登录。
//! - Windows 原生：注册表开混合验证 + TCP，重启服务，sqlcmd（Windows 身份）设 SA 或新建登录，netsh 放行。
//! - Linux 原生：sa 用 mssql-conf 设密码 + 重启服务（尽力而为，逐项上报）；非 sa 只验现成账户。
//! - 密码只进内存，不记日志不回传；复杂度由 SQL Server 自己校验，失败原样上报。

use std::time::Duration;

use crate::model::{MssqlSetupReport, SetupStep};

fn step(id: &str, ok: bool, message: String) -> SetupStep {
    SetupStep { id: id.into(), ok, message }
}

/// 跑一条命令（Windows 下隐藏窗口），超时/非零退出按失败计；成功返回 stdout（trim 后）
async fn run(prog: &str, args: &[&str], secs: u64) -> Result<String, String> {
    let mut c = tokio::process::Command::new(prog);
    c.args(args);
    #[cfg(windows)]
    {
        c.creation_flags(0x08000000);
    }
    let out = tokio::time::timeout(Duration::from_secs(secs), c.output())
        .await
        .map_err(|_| format!("{} 执行超时（{}s）", prog, secs))?
        .map_err(|e| format!("{} 启动失败：{}", prog, e))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        let tail = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        let short: String = tail.chars().rev().take(300).collect::<String>().chars().rev().collect();
        Err(short.replace('\n', " ").trim().to_string())
    }
}

pub async fn run_setup(login: &str, sa_password: &str, port: u16, sa_current: Option<&str>) -> MssqlSetupReport {
    let rt = crate::mssql::runtime_from_env();
    let mode =
        crate::mssql::resolve_mode(&std::env::var("MSSQL_INSTALL_MODE").unwrap_or_default(), &rt)
            .await;
    let mut steps = Vec::new();
    let actual_port = if mode == "container" {
        steps.push(step(
            "mode",
            true,
            format!("容器模式（{}）：账户/TCP 出厂即开，跳过系统配置，直接验登录", rt),
        ));
        port
    } else if cfg!(windows) {
        windows_setup(login, sa_password, port, &mut steps).await
    } else {
        linux_setup(login, sa_password, port, &mut steps).await
    };
    let login_chk = if steps.iter().all(|s| s.ok) {
        // setup 场景：修库凭证就是正在配置的 SA（sa_current 优先，缺省回落环境变量）
        // 服务刚重启时 TCP 可能还在起监听，这里重试几次再定论
        let mut chk = crate::mssql::ensure_login(port, login, sa_password, "sa", sa_current).await.0;
        for _ in 0..4 {
            if chk.ok {
                break;
            }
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

/// SQL 密码拼进 T-SQL 字符串：单引号双写转义
fn tsql_quote(pw: &str) -> String {
    pw.replace('\'', "''")
}

/// Ha用户拼进标识符位置：右方括号双写转义后套方括号（调用方已校验非空与长度）
fn tsql_ident(name: &str) -> String {
    name.replace(']', "]]")
}

async fn windows_setup(login: &str, pw: &str, requested_port: u16, steps: &mut Vec<SetupStep>) -> u16 {
    let mut port = requested_port;
    // 端口被占用时自动换一个空闲端口
    if tokio::net::TcpListener::bind(("127.0.0.1", port)).await.is_err() {
        let new = crate::mssql::find_free_port(port.saturating_add(1)).await;
        steps.push(step("port", true, format!("端口 {} 被占用，改用 {}", port, new)));
        port = new;
    }
    // 0. sqlcmd 必须有（设 SA 全靠它；没有就中止，提示装 mssql-tools）
    let sqlcmd = crate::mssql::sqlcmd_path();
    if let Err(e) = run(&sqlcmd, &["-?"], 15).await {
        steps.push(step("sqlcmd", false, format!("本机无 sqlcmd（{}），无法设置 SA，请先装 mssql-tools", e)));
        return port;
    }
    steps.push(step("sqlcmd", true, format!("sqlcmd 可用（{}）", sqlcmd)));
    // 1. 找 SQL Server 服务名（MSSQL$SQLEXPRESS / MSSQLSERVER）
    let svc = match run(
        "powershell",
        &["-NoProfile", "-Command", "(Get-Service 'MSSQL*').Name"],
        30,
    )
    .await
    {
        Ok(o) => o.lines().map(|l| l.trim().to_string()).find(|l| !l.is_empty()).unwrap_or_default(),
        Err(e) => {
            steps.push(step("service", false, format!("未发现 SQL Server 服务（{}）", e)));
            return port;
        }
    };
    if svc.is_empty() {
        steps.push(step("service", false, "未发现 SQL Server 服务（Get-Service MSSQL* 为空）".into()));
        return port;
    }
    steps.push(step("service", true, format!("服务名 {}", svc)));
    // 实例名：MSSQL$SQLEXPRESS → SQLEXPRESS；MSSQLSERVER → 默认实例
    let inst = svc.strip_prefix("MSSQL$").unwrap_or("MSSQLSERVER").to_string();
    // 2. 实例注册 ID（MSSQL15.SQLEXPRESS 这类），混合验证开关 LoginMode=2 挂它下面
    let q = run(
        "reg",
        &["query", r"HKLM\SOFTWARE\Microsoft\Microsoft SQL Server\Instance Names\SQL", "/v", &inst],
        15,
    )
    .await;
    let iid = q
        .as_ref()
        .ok()
        .and_then(|o| {
            o.lines().find(|l| l.contains("REG_SZ")).and_then(|l| {
                l.split_whitespace().last().filter(|t| t.starts_with("MSSQL")).map(|s| s.to_string())
            })
        })
        .unwrap_or_default();
    if iid.is_empty() {
        steps.push(step("reg", false, format!("注册表查不到实例 {}（上一句：{}）", inst, q.err().unwrap_or_default())));
        return port;
    }
    let base = format!(r"HKLM\SOFTWARE\Microsoft\Microsoft SQL Server\{}\MSSQLServer", iid);
    // 3. 混合验证（LoginMode=2，Windows 装完默认是 1 只认 Windows 身份）
    if let Err(e) = run("reg", &["add", &base, "/v", "LoginMode", "/t", "REG_DWORD", "/d", "2", "/f"], 15).await {
        steps.push(step("loginmode", false, format!("混合验证开关写入失败（{}）", e)));
        return port;
    }
    steps.push(step("loginmode", true, "已切混合验证（LoginMode=2）".into()));
    // 4. 开 TCP：协议总开关 + IPAll 固定端口（清掉动态端口，避免每次重启换端口）
    // 注意：网络库配置挂在实例的 MSSQLServer 子键下（...\<实例ID>\MSSQLServer\SuperSocketNetLib），
    // 少了 MSSQLServer 这一段 reg 写入同样"成功"，但 SQL 读不到——之前 1433 不监听就是这个原因
    let tcp = format!(r"{}\SuperSocketNetLib\Tcp", base);
    let ipall = format!(r"{}\IPAll", tcp);
    for (k, v, t, d) in [
        (tcp.as_str(), "Enabled", "REG_DWORD", "1"),
        (ipall.as_str(), "TcpPort", "REG_SZ", &port.to_string()),
        (ipall.as_str(), "TcpDynamicPorts", "REG_SZ", ""),
    ] {
        if let Err(e) = run("reg", &["add", k, "/v", v, "/t", t, "/d", d, "/f"], 15).await {
            steps.push(step("tcp", false, format!("TCP 注册表 {} 写入失败（{}）", v, e)));
            return port;
        }
    }
    steps.push(step("tcp", true, format!("TCP 已启用，端口固定 {}", port)));
    // 5. 重启服务（注册表改完必须重启才生效）
    if let Err(e) = run(
        "powershell",
        &["-NoProfile", "-Command", &format!("Restart-Service '{}' -Force", svc)],
        120,
    )
    .await
    {
        steps.push(step("restart", false, format!("服务重启失败（{}），请手动重启后重试", e)));
        return port;
    }
    steps.push(step("restart", true, format!("服务 {} 已重启", svc)));
    // 6. 账户：sa 则开 SA + 改密码；其它名则新建 SQL 登录并授予 sysadmin（SA 原样不动）
    let server = if inst == "MSSQLSERVER" { "localhost".to_string() } else { format!("localhost\\{}", inst) };
    if login.eq_ignore_ascii_case("sa") {
        let q = format!("ALTER LOGIN sa WITH PASSWORD='{}'; ALTER LOGIN sa ENABLE;", tsql_quote(pw));
        if let Err(e) = run(&sqlcmd, &["-S", &server, "-E", "-Q", &q], 60).await {
            steps.push(step("sa", false, format!("SA 设置失败（{}，多为密码复杂度不够）", e)));
            return port;
        }
        steps.push(step("sa", true, "SA 已启用并设置密码".into()));
    } else {
        let q = format!(
            "IF NOT EXISTS (SELECT 1 FROM sys.server_principals WHERE name=N'{0}') CREATE LOGIN [{0}] WITH PASSWORD='{1}', CHECK_POLICY=ON; IF IS_SRVROLEMEMBER('sysadmin', N'{0}') = 0 ALTER SERVER ROLE sysadmin ADD MEMBER [{0}];",
            tsql_ident(login),
            tsql_quote(pw),
        );
        if let Err(e) = run(&sqlcmd, &["-S", &server, "-E", "-Q", &q], 60).await {
            steps.push(step("account", false, format!("Ha用户 {} 创建失败（{}，多为密码复杂度不够）", login, e)));
            return port;
        }
        steps.push(step("account", true, format!("Ha用户 {} 已建好并授予 sysadmin（SA 未动）", login)));
    }
    // 7. 防火墙放行（幂等：先删同名规则再加）
    let rule = format!("MSSQLHA-{}", port);
    let _ = run("netsh", &["advfirewall", "firewall", "delete", "rule", &format!("name={}", rule)], 15).await;
    if let Err(e) = run(
        "netsh",
        &["advfirewall", "firewall", "add", "rule", &format!("name={}", rule),
            "dir=in", "action=allow", "protocol=TCP", &format!("localport={}", port)],
        30,
    )
    .await
    {
        steps.push(step("firewall", false, format!("防火墙放行失败（{}），局域网连不上时手动放行", e)));
        return port;
    }
    steps.push(step("firewall", true, format!("防火墙已放行 TCP {}", port)));
    // 8. TCP 就绪探测：重启后监听可能要几秒，这里直接试连，失败把错误原样报出来（排查比猜有用）
    let mut tcp_ok = false;
    let mut tcp_last = String::new();
    for _ in 0..12 {
        match tokio::time::timeout(
            Duration::from_secs(2),
            tokio::net::TcpStream::connect(("127.0.0.1", port)),
        )
        .await
        {
            Ok(Ok(_)) => {
                tcp_ok = true;
                break;
            }
            Ok(Err(e)) => tcp_last = e.to_string(),
            Err(_) => tcp_last = "连接超时".into(),
        }
        tokio::time::sleep(Duration::from_millis(800)).await;
    }
    if tcp_ok {
        steps.push(step("tcpcheck", true, format!("127.0.0.1:{} 已可连接", port)));
    } else {
        // 回读注册表与监听端口，把现场信息带回去，省得再来回猜
        let en = run("reg", &["query", &tcp, "/v", "Enabled"], 15).await.unwrap_or_default();
        let pt = run("reg", &["query", &ipall, "/v", "TcpPort"], 15).await.unwrap_or_default();
        let tag = |o: &str| o.lines().last().unwrap_or("").trim().to_string();
        steps.push(step(
            "tcpcheck",
            false,
            format!(
                "127.0.0.1:{} 无法连接（{}）；注册表现值 Enabled=[{}] TcpPort=[{}]",
                port,
                tcp_last,
                tag(&en),
                tag(&pt)
            ),
        ));
    }
    port
}

/// shell 单引号包裹（Linux 传密码用）
#[cfg(not(windows))]
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

async fn linux_setup(login: &str, pw: &str, requested_port: u16, steps: &mut Vec<SetupStep>) -> u16 {
    let mut port = requested_port;
    if tokio::net::TcpListener::bind(("127.0.0.1", port)).await.is_err() {
        let new = crate::mssql::find_free_port(port.saturating_add(1)).await;
        steps.push(step("port", true, format!("端口 {} 被占用，改用 {}", port, new)));
        port = new;
    }
    // 指定账户已可用就只做确认，不折腾 mssql-conf
    let (probe, _) = crate::mssql::ensure_login(port, login, pw, "sa", None).await;
    if probe.ok {
        steps.push(step("account", true, format!("{} 已可用，无需重置", login)));
        return port;
    }
    // mssql-conf 只能设 SA：非 sa 账户不存在就直说，不乱动 SA
    if !login.eq_ignore_ascii_case("sa") {
        steps.push(step("account", false, format!("{} 登录失败且 Linux 下无法自动建账户，请手动建好后重试", login)));
        return port;
    }
    // mssql-conf 设 SA 密码（两次确认从 stdin 管道喂）
    #[cfg(not(windows))]
    {
        let cmd = format!(
            "printf '%s\\n%s\\n' {} {} | /opt/mssql/bin/mssql-conf set-sa-password",
            sh_quote(pw),
            sh_quote(pw)
        );
        if let Err(e) = run("sh", &["-c", &cmd], 60).await {
            steps.push(step("sa", false, format!("mssql-conf 设 SA 密码失败（{}）", e)));
            return port;
        }
        steps.push(step("sa", true, "SA 密码已写入".into()));
        if let Err(e) = run("systemctl", &["restart", "mssql-server"], 120).await {
            steps.push(step("restart", false, format!("mssql-server 重启失败（{}，无 systemd 时请手动重启）", e)));
            return port;
        }
        steps.push(step("restart", true, "mssql-server 已重启（TCP 1433 默认即开）".into()));
    }
    #[cfg(windows)]
    {
        let _ = pw;
        steps.push(step("sa", false, "Linux 路径不可用".into()));
    }
    port
}
