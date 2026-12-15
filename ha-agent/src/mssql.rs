//! MSSQL 查找与登录确保（加入节点/配置时用；单机单库；安装/部署功能已删除）。
//!
//! - 容器模式：`ps` 解析端口映射，找到宿主机端口对应的运行中容器，进容器执行 sqlcmd；
//! - 原生模式：本机 sqlcmd 直连 127.0.0.1,<port>。
//! - 密码只进内存，不记日志不回传。

use std::sync::OnceLock;
use std::time::Duration;

/// 解析 sqlcmd 可执行文件路径。
///
/// 启动 agent 的进程可能没带上 SQL 安装时追加的 PATH（例如装完 SQL 没重启、或用别的方式拉起的服务），
/// 直接 `Command::new("sqlcmd")` 就会 "program not found"。所以这里在 PATH 之外，
/// 还去 SQL Server 客户端工具的标准目录里找一遍。结果缓存，进程内只探测一次。
pub fn sqlcmd_path() -> String {
    static CACHE: OnceLock<Option<String>> = OnceLock::new();
    CACHE
        .get_or_init(resolve_sqlcmd)
        .clone()
        .unwrap_or_else(|| "sqlcmd".into())
}

fn resolve_sqlcmd() -> Option<String> {
    // 显式指定优先：MSSQL_SQLCMD=C:\...\sqlcmd.exe
    if let Ok(p) = std::env::var("MSSQL_SQLCMD") {
        let p = p.trim().to_string();
        if !p.is_empty() && std::path::Path::new(&p).is_file() {
            return Some(p);
        }
    }
    if let Some(p) = which_sqlcmd() {
        return Some(p);
    }
    #[cfg(windows)]
    {
        // %ProgramFiles%\Microsoft SQL Server\{150,160,170,...}\Tools\Binn\SQLCMD.EXE
        for root in win_sql_roots() {
            for file in ["SQLCMD.EXE", "sqlcmd.exe"] {
                let c = root.join("Tools").join("Binn").join(file);
                if c.is_file() {
                    return Some(c.to_string_lossy().into_owned());
                }
            }
        }
        // %ProgramFiles%\Microsoft SQL Server\Client SDK\ODBC\<ver>\Tools\Binn\sqlcmd.exe
        for root in win_sql_roots() {
            if let Ok(rd) = std::fs::read_dir(root.join("Client SDK").join("ODBC")) {
                for e in rd.flatten() {
                    let c = e.path().join("Tools").join("Binn").join("sqlcmd.exe");
                    if c.is_file() {
                        return Some(c.to_string_lossy().into_owned());
                    }
                }
            }
        }
    }
    #[cfg(not(windows))]
    {
        for c in ["/opt/mssql-tools18/bin/sqlcmd", "/opt/mssql-tools/bin/sqlcmd"] {
            if std::path::Path::new(c).is_file() {
                return Some(c.into());
            }
        }
    }
    None
}

/// 只在 PATH 里找（不调外部命令，避免又一层依赖）
fn which_sqlcmd() -> Option<String> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        #[cfg(windows)]
        let names: &[&str] = &["sqlcmd.exe", "SQLCMD.EXE"];
        #[cfg(not(windows))]
        let names: &[&str] = &["sqlcmd"];
        for n in names {
            let c = dir.join(n);
            if c.is_file() {
                return Some(c.to_string_lossy().into_owned());
            }
        }
    }
    None
}

/// SQL Server 安装根目录候选：Program Files 下的 SQL Server 本体及其版本子目录
#[cfg(windows)]
fn win_sql_roots() -> Vec<std::path::PathBuf> {
    let mut v: Vec<std::path::PathBuf> = Vec::new();
    for key in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Ok(base) = std::env::var(key) {
            let root = std::path::PathBuf::from(base).join("Microsoft SQL Server");
            if !v.contains(&root) {
                v.push(root.clone());
            }
            if let Ok(rd) = std::fs::read_dir(&root) {
                for e in rd.flatten() {
                    let p = e.path();
                    if p.is_dir() && !v.contains(&p) {
                        v.push(p);
                    }
                }
            }
        }
    }
    v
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

/// 确保指定端口的 Ha 用户可用（加入节点/建集群时自动调用，忽略调用方填的 Ha 凭证）：
/// 1) 先用 (login, password) 直登；
/// 2) 失败走特权通道修库：Win 原生 -E（agent 须管理员）；容器/原生用 SA 账户 + 当前 SA 密码
///    （调用方现填优先，回落 agent 环境变量 MSSQL_SA_PASSWORD，只进内存）；
/// 3) 特权通道不可用或 SA 密码不对 → needs_sa=true，由控制端向用户要 SA 账户与密码后重试。
/// 返回 (验证结果, 是否缺 SA 凭证)。密码不记日志不回传。
pub async fn ensure_login(
    port: u16,
    login: &str,
    pw: &str,
    sa_user: &str,
    sa_pass: Option<&str>,
) -> (crate::model::MssqlCheck, bool) {
    use crate::model::MssqlCheck;
    let mk = |ok: bool, message: String, version: String| MssqlCheck {
        port, container: String::new(), login: login.into(), ok, message, version,
    };

    // 1) 先用 (login, password) 直登
    if let Ok(ver) = tiberius_login(port, login, pw).await {
        return (mk(true, format!("{} 登录成功", login), ver), false);
    }

    // 2) 特权通道：SA 凭证（调用方现填优先，回落环境变量）
    let sa_cred = sa_pass.filter(|s| !s.is_empty()).map(|s| s.to_string())
        .or_else(|| std::env::var("MSSQL_SA_PASSWORD").ok().filter(|s| !s.is_empty()));

    let Some(sa) = sa_cred else {
        return (mk(false, format!("{} 不存在或密码不对；自动创建需要当前 SA 凭证", login), String::new()), true);
    };

    // 3) SA 登录
    if tiberius_login(port, sa_user, &sa).await.is_err() {
        return (mk(false, format!("SA 账户 {} 登录失败（密码不对或无权限）", sa_user), String::new()), true);
    }

    // 4) 幂等确保批
    let sql = ensure_sql(login, pw);
    if let Err(e) = tiberius_exec(port, sa_user, &sa, &sql).await {
        return (mk(false, format!("{} 登录失败且自动修复失败（{}）", login, e), String::new()), false);
    }

    // 5) 重试登录
    match tiberius_login(port, login, pw).await {
        Ok(ver) => (mk(true, format!("账号不存在或密码已重置，已自动创建/更新 {} 并验证通过", login), ver), false),
        Err(_) => (mk(false, format!("已尝试建账户/重置密码但 {} 登录仍失败", login), String::new()), false),
    }
}

async fn tiberius_connect(port: u16, user: &str, pass: &str) -> Result<tiberius::Client<tokio_util::compat::Compat<tokio::net::TcpStream>>, String> {
    use tiberius::{AuthMethod, Client, Config};
    use tokio::net::TcpStream;
    use tokio_util::compat::TokioAsyncWriteCompatExt;
    let mut config = Config::new();
    config.host("127.0.0.1");
    config.port(port);
    config.authentication(AuthMethod::sql_server(user, pass));
    config.trust_cert();
    let tcp = TcpStream::connect(config.get_addr())
        .await
        .map_err(|e| format!("TCP 连接失败：{}", e))?;
    tcp.set_nodelay(true).ok();
    Client::connect(config, tcp.compat_write())
        .await
        .map_err(|e| format!("TDS 登录失败：{}", e))
}

async fn tiberius_login(port: u16, user: &str, pass: &str) -> Result<String, String> {
    let mut client = tiberius_connect(port, user, pass).await?;
    let stream = client.query("SET NOCOUNT ON; SELECT @@VERSION;", &[])
        .await
        .map_err(|e| e.to_string())?;
    let row = stream.into_row().await.map_err(|e| e.to_string())?;
    let ver = row.and_then(|r| r.get::<&str, _>(0).map(|s| s.to_string()))
        .unwrap_or_default();
    let _ = client.close().await;
    if ver.is_empty() { Err("empty version".into()) } else { Ok(ver.chars().take(60).collect()) }
}

async fn tiberius_exec(port: u16, user: &str, pass: &str, sql: &str) -> Result<(), String> {
    let mut client = tiberius_connect(port, user, pass).await?;
    client.execute(sql, &[]).await.map_err(|e| e.to_string())?;
    let _ = client.close().await;
    Ok(())
}

/// 密码拼进 T-SQL 字符串：单引号双写转义
fn tsql_quote(pw: &str) -> String {
    pw.replace('\'', "''")
}

/// Ha用户拼进标识符位置：右方括号双写转义后套方括号（调用方已校验非空与长度）
fn tsql_ident(name: &str) -> String {
    name.replace(']', "]]")
}

/// 幂等确保批：没有则建（含 CHECK_POLICY）→ 密码统一改成配置密码 → 授 sysadmin
fn ensure_sql(login: &str, pw: &str) -> String {
    format!(
        "IF NOT EXISTS (SELECT 1 FROM sys.server_principals WHERE name=N'{0}') CREATE LOGIN [{0}] WITH PASSWORD='{1}', CHECK_POLICY=OFF, CHECK_EXPIRATION=OFF; ALTER LOGIN [{0}] WITH PASSWORD='{1}', CHECK_POLICY=OFF, CHECK_EXPIRATION=OFF; IF IS_SRVROLEMEMBER('sysadmin', N'{0}') = 0 ALTER SERVER ROLE sysadmin ADD MEMBER [{0}];",
        tsql_ident(login),
        tsql_quote(pw),
    )
}

/// 查登录是否存在：返回 1/0（None 表示特权通道本身不通）
fn exists_sql(login: &str) -> String {
    format!("SET NOCOUNT ON; SELECT CASE WHEN EXISTS (SELECT 1 FROM sys.server_principals WHERE name=N'{}') THEN 1 ELSE 0 END;", login.replace('\'', "''"))
}

/// Windows 原生：sqlcmd -E（Windows 身份，须管理员）跑管理语句，返回 stdout
#[cfg(windows)]
async fn run_sqlcmd_e(port: u16, sql: &str) -> Result<String, String> {
    let mut c = tokio::process::Command::new(sqlcmd_path());
    c.args(["-S", &format!("127.0.0.1,{}", port), "-E", "-Q", sql, "-h", "-1", "-W"]);
    c.creation_flags(0x08000000);
    let out = tokio::time::timeout(Duration::from_secs(60), c.output())
        .await
        .map_err(|_| "sqlcmd 执行超时（60s）".to_string())?
        .map_err(|e| format!("sqlcmd 启动失败：{}", e))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        let tail = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        let short: String = tail.chars().rev().take(300).collect::<String>().chars().rev().collect();
        Err(short.replace('\n', " ").trim().to_string())
    }
}

/// Windows 原生：特权通道查登录是否存在
#[cfg(windows)]
async fn native_login_exists(port: u16, login: &str) -> Option<bool> {
    run_sqlcmd_e(port, &exists_sql(login)).await.ok().map(|o| o.lines().next().unwrap_or("").trim() == "1")
}

/// Windows 原生：-E 跑幂等确保批
#[cfg(windows)]
async fn native_ensure(port: u16, login: &str, pw: &str) -> Result<(), String> {
    run_sqlcmd_e(port, &ensure_sql(login, pw)).await.map(|_| ())
}

/// 进容器以指定登录跑 SQL（tools18 优先，需 -C），成功返回 stdout
async fn run_container(name: &str, login: &str, pw: &str, rt: &str, sql: &str) -> Result<String, String> {
    for (tool, trust) in [("/opt/mssql-tools18/bin/sqlcmd", true), ("/opt/mssql-tools/bin/sqlcmd", false)] {
        let mut c = tokio::process::Command::new(rt);
        c.args(["exec", name, tool, "-S", "localhost", "-U", login, "-P", pw]);
        if trust {
            c.arg("-C");
        }
        c.args(["-Q", sql, "-h", "-1", "-W"]);
        #[cfg(windows)]
        {
            c.creation_flags(0x08000000);
        }
        if let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(60), c.output()).await {
            if out.status.success() {
                return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
            }
            let tail = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            let short: String = tail.chars().rev().take(200).collect::<String>().chars().rev().collect();
            let msg = short.replace('\n', " ").trim().to_string();
            // 登录失败就别试另一个 tools 了，直接报
            if msg.contains("18456") || msg.to_lowercase().contains("login failed") {
                return Err(msg);
            }
        }
    }
    Err("容器内 SQL 语句执行失败（登录密码错或 SQL 未就绪）".into())
}

/// 容器：查登录是否存在（通道不通按不存在处理，ensure 批本身幂等）
async fn container_login_exists(name: &str, login: &str, sa_user: &str, sa_pw: &str, rt: &str) -> bool {
    run_container(name, sa_user, sa_pw, rt, &exists_sql(login))
        .await.ok()
        .and_then(|o| o.lines().next().map(|l| l.trim() == "1"))
        .unwrap_or(false)
}

/// 容器：SA 跑幂等确保批
async fn container_ensure(name: &str, login: &str, pw: &str, sa_user: &str, sa_pw: &str, rt: &str) -> Result<(), String> {
    run_container(name, sa_user, sa_pw, rt, &ensure_sql(login, pw)).await.map(|_| ())
}

/// `ps -a` 解析出 (容器名, 是否运行中, 端口映射原文)
async fn container_ps_ports(rt: &str) -> Vec<(String, bool, String)> {
    let mut c = tokio::process::Command::new(rt);
    c.args(["ps", "-a", "--format", "{{.Names}}\t{{.Status}}\t{{.Ports}}"]);
    #[cfg(windows)]
    {
        c.creation_flags(0x08000000);
    }
    let out = tokio::time::timeout(Duration::from_secs(20), c.output()).await.ok().and_then(|r| r.ok());
    let text = out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
    text.lines().filter_map(|l| {
        let mut parts = l.splitn(3, '\t');
        let name = parts.next()?.trim().to_string();
        let status = parts.next().unwrap_or("").trim_start();
        let ports = parts.next().unwrap_or("").trim().to_string();
        if name.is_empty() { return None; }
        Some((name, status.starts_with("Up"), ports))
    }).collect()
}

/// 宿主机端口是否映射到该容器（`0.0.0.0:1433->1433/tcp` 这类条目，逗号分隔多条）
fn port_mapped(ports: &str, port: u16) -> bool {
    let needle = format!(":{}->", port);
    ports.split(',').any(|p| p.trim().contains(&needle))
}

/// 进容器执行 sqlcmd 验登录，成功返回版本首行（tools18 优先，需 -C 跳自签校验）
async fn container_login(name: &str, login: &str, pw: &str, rt: &str) -> Option<String> {
    let out = run_container(name, login, pw, rt, "SET NOCOUNT ON; SELECT @@VERSION;").await.ok()?;
    let t = out.lines().next().unwrap_or("").trim().to_string();
    if t.is_empty() { None } else { Some(t.chars().take(60).collect()) }
}

/// 原生模式：sqlcmd 直连指定端口执行 SQL（先不带 -C，不通再带 -C 试 tools18）
async fn native_sql(port: u16, login: &str, pw: &str, sql: &str) -> Result<String, String> {
    let mut last = String::new();
    for trust in [false, true] {
        let mut c = tokio::process::Command::new(sqlcmd_path());
        c.args(["-S", &format!("127.0.0.1,{}", port), "-U", login, "-P", pw]);
        if trust {
            c.arg("-C");
        }
        c.args(["-Q", sql, "-h", "-1", "-W"]);
        #[cfg(windows)]
        {
            c.creation_flags(0x08000000);
        }
        match tokio::time::timeout(Duration::from_secs(60), c.output()).await {
            Ok(Ok(out)) if out.status.success() => {
                return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
            }
            Ok(Ok(out)) => {
                let tail = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
                last = tail.chars().rev().take(200).collect::<String>().chars().rev().collect();
                // 密码错就别再试另一种信任模式了
                if last.contains("18456") || last.to_lowercase().contains("login failed") {
                    return Err(last.replace('\n', " ").trim().to_string());
                }
            }
            Ok(Err(e)) => last = format!("sqlcmd 启动失败：{}", e),
            Err(_) => last = "sqlcmd 执行超时（60s）".into(),
        }
    }
    Err(last.replace('\n', " ").trim().to_string())
}

/// 原生模式：本机 sqlcmd 直连指定端口验登录
async fn native_login(port: u16, login: &str, pw: &str) -> Option<String> {
    let out = native_sql(port, login, pw, "SET NOCOUNT ON; SELECT @@VERSION;").await.ok()?;
    let t = out.lines().next().unwrap_or("").trim().to_string();
    if t.is_empty() { None } else { Some(t.chars().take(60).collect()) }
}

/// 查找空闲宿主机端口（从 start 开始递增）
pub async fn find_free_port(start: u16) -> u16 {
    for offset in 0..32u16 {
        let port = start.saturating_add(offset);
        if port == 0 {
            continue;
        }
        if tokio::net::TcpListener::bind(("127.0.0.1", port)).await.is_ok() {
            return port;
        }
    }
    start
}

/// 命令是否存在
async fn command_exists(cmd: &str) -> bool {
    let mut c = tokio::process::Command::new(cmd);
    c.arg("--version");
    #[cfg(windows)]
    {
        c.creation_flags(0x08000000);
    }
    tokio::time::timeout(Duration::from_secs(5), c.output())
        .await
        .map(|r| r.map(|o| o.status.success()).unwrap_or(false))
        .unwrap_or(false)
}

fn parse_container_host_port(ports: &str) -> u16 {
    for part in ports.split(',') {
        let part = part.trim();
        if let Some(idx) = part.find("->") {
            let left = part[..idx].trim();
            if let Some(colon) = left.rfind(':') {
                if let Ok(p) = left[colon + 1..].parse::<u16>() {
                    return p;
                }
            } else if let Ok(p) = left.parse::<u16>() {
                return p;
            }
        }
    }
    0
}

async fn list_container_instances(rt: &str) -> Vec<crate::model::DbInstance> {
    let mut c = tokio::process::Command::new(rt);
    c.args(["ps", "--format", "{{.ID}}\t{{.Names}}\t{{.Image}}\t{{.Status}}\t{{.Ports}}"]);
    #[cfg(windows)]
    {
        c.creation_flags(0x08000000);
    }
    let out = match tokio::time::timeout(Duration::from_secs(20), c.output()).await {
        Ok(Ok(o)) => o,
        _ => return Vec::new(),
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut res = Vec::new();
    for line in text.lines() {
        let mut parts = line.splitn(5, '\t');
        let id = parts.next().unwrap_or("").trim().to_string();
        let name = parts.next().unwrap_or("").trim().to_string();
        let image = parts.next().unwrap_or("").trim().to_string();
        let status = parts.next().unwrap_or("").trim().to_string();
        let ports = parts.next().unwrap_or("").trim().to_string();
        if id.is_empty() {
            continue;
        }
        let low = format!("{} {}", name, image).to_lowercase();
        if !(low.contains("mssql") || low.contains("sqlserver") || low.contains("sql-server")) {
            continue;
        }
        if !status.to_lowercase().starts_with("up") {
            continue;
        }
        let host_port = parse_container_host_port(&ports);
        if host_port == 0 {
            continue;
        }
        res.push(crate::model::DbInstance {
            id: format!("{}:{}", rt, id),
            kind: rt.to_string(),
            runtime: rt.to_string(),
            name: if name.is_empty() { id.clone() } else { name },
            ip: crate::rpc::local_ip(),
            container_id: id,
            image,
            host_port,
            container_port: 1433,
            running: true,
            version: String::new(),
            selectable: true,
            note: String::new(),
        });
    }
    res
}

#[cfg(windows)]
async fn list_native_instances() -> Vec<crate::model::DbInstance> {
    use std::process::Command as StdCommand;
    // 运行中的 SQL Server 服务
    let out = tokio::process::Command::new("powershell")
        .args(["-NoProfile", "-Command", "(Get-Service 'MSSQL*' | Where-Object {$_.Status -eq 'Running'}).Name"])
        .creation_flags(0x08000000)
        .output()
        .await;
    let services = match out {
        Ok(o) => String::from_utf8_lossy(&o.stdout).to_string(),
        Err(_) => return Vec::new(),
    };
    // 没有 sqlservr 进程时，直接判定无原生实例，不再读注册表
    let proc_check = tokio::process::Command::new("powershell")
        .args(["-NoProfile", "-Command", "if (Get-Process sqlservr -ErrorAction SilentlyContinue) { 'yes' } else { 'no' }"])
        .creation_flags(0x08000000)
        .output()
        .await;
    let has_proc = proc_check.ok().map(|o| String::from_utf8_lossy(&o.stdout).contains("yes")).unwrap_or(false);
    if !has_proc {
        return Vec::new();
    }
    let mut res = Vec::new();
    for svc in services.lines().map(|s| s.trim()).filter(|s| !s.is_empty()) {
        let inst = svc.strip_prefix("MSSQL$").unwrap_or("MSSQLSERVER").to_string();
        // 实例 ID
        let reg = tokio::process::Command::new("reg")
            .args(["query", r"HKLM\SOFTWARE\Microsoft\Microsoft SQL Server\Instance Names\SQL", "/v", &inst])
            .creation_flags(0x08000000)
            .output()
            .await;
        let iid = reg.ok().and_then(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .find(|l| l.contains("REG_SZ"))
                .and_then(|l| l.split_whitespace().last().map(|s| s.to_string()))
                .filter(|s| s.starts_with("MSSQL"))
        }).unwrap_or_default();
        if iid.is_empty() {
            continue;
        }
        let base = format!(r"HKLM\SOFTWARE\Microsoft\Microsoft SQL Server\{}\MSSQLServer", iid);
        let tcp_key = format!(r"{}\SuperSocketNetLib\IPAll", base);
        let port_reg = tokio::process::Command::new("reg")
            .args(["query", &tcp_key, "/v", "TcpPort"])
            .creation_flags(0x08000000)
            .output()
            .await;
        let mut port: u16 = port_reg.ok().and_then(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .find(|l| l.contains("REG_SZ"))
                .and_then(|l| l.split_whitespace().last())
                .and_then(|s| s.parse().ok())
        }).unwrap_or(0);
        // SQL Express 等可能只配了动态端口，回退读 TcpDynamicPorts
        if port == 0 {
            let dyn_reg = tokio::process::Command::new("reg")
                .args(["query", &tcp_key, "/v", "TcpDynamicPorts"])
                .creation_flags(0x08000000)
                .output()
                .await;
            port = dyn_reg.ok().and_then(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .find(|l| l.contains("REG_SZ"))
                    .and_then(|l| l.split_whitespace().last())
                    .and_then(|s| s.split(',').next())
                    .and_then(|s| s.trim().parse().ok())
            }).unwrap_or(0);
        }
        // 仍为 0 时，尝试常见端口 1433
        if port == 0 {
            port = 1433;
        }
        if port == 0 { continue; }
        // 只保留运行中且端口可连的实例
        if tokio::time::timeout(Duration::from_secs(2), tokio::net::TcpStream::connect(("127.0.0.1", port)))
            .await
            .map(|r| r.is_ok())
            .unwrap_or(false)
        {
            res.push(crate::model::DbInstance {
                id: format!("native:{}", inst),
                kind: "native".into(),
                runtime: String::new(),
                name: inst,
                ip: crate::rpc::local_ip(),
                container_id: String::new(),
                image: String::new(),
                host_port: port,
                container_port: port,
                running: true,
                version: String::new(),
                selectable: true,
                note: String::new(),
            });
        }
    }
    // 兜底：若未发现任何实例但 1433 可连，视为默认实例
    if res.is_empty() {
        if tokio::time::timeout(Duration::from_secs(2), tokio::net::TcpStream::connect(("127.0.0.1", 1433u16)))
            .await
            .map(|r| r.is_ok())
            .unwrap_or(false)
        {
            res.push(crate::model::DbInstance {
                id: "native:MSSQLSERVER".into(),
                kind: "native".into(),
                runtime: String::new(),
                name: "MSSQLSERVER".into(),
                ip: crate::rpc::local_ip(),
                container_id: String::new(),
                image: String::new(),
                host_port: 1433,
                container_port: 1433,
                running: true,
                version: String::new(),
                selectable: true,
                note: String::new(),
            });
        }
    }
    res
}

#[cfg(not(windows))]
async fn list_native_instances() -> Vec<crate::model::DbInstance> {
    // Linux：仅当 mssql-server 服务 active 且端口可连时返回
    let active = tokio::process::Command::new("systemctl")
        .args(["is-active", "mssql-server"])
        .output()
        .await
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !active {
        return Vec::new();
    }
    let port: u16 = std::env::var("MSSQL_PORT").ok().and_then(|s| s.parse().ok()).unwrap_or(1433);
    if tokio::time::timeout(Duration::from_secs(2), tokio::net::TcpStream::connect(("127.0.0.1", port)))
        .await
        .map(|r| r.is_ok())
        .unwrap_or(false)
    {
        vec![crate::model::DbInstance {
            id: "native:mssql-server".into(),
            kind: "native".into(),
            runtime: String::new(),
            name: "mssql-server".into(),
            ip: crate::rpc::local_ip(),
            container_id: String::new(),
            image: String::new(),
            host_port: port,
            container_port: port,
            running: true,
            version: String::new(),
            selectable: true,
            note: String::new(),
        }]
    } else {
        Vec::new()
    }
}

pub async fn list_db_instances() -> Vec<crate::model::DbInstance> {
    // 容器实例优先，避免与宿主机 native 1433 重复
    let mut out: Vec<crate::model::DbInstance> = Vec::new();
    for rt in ["docker", "podman"] {
        if command_exists(rt).await {
            out.extend(list_container_instances(rt).await);
        }
    }
    let native = list_native_instances().await;
    for n in native {
        if !out.iter().any(|x| x.host_port == n.host_port) {
            out.push(n);
        }
    }
    // 去重：同 host_port 只保留一条（容器优先）
    let mut seen = std::collections::HashSet::new();
    out.retain(|x| seen.insert(x.host_port));
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn sqlcmd_resolver_prints() {
        println!("resolved sqlcmd = {}", super::sqlcmd_path());
    }
}
