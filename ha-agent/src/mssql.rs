//! MSSQL 内置访问层：全部通过 TDS（tiberius）直连 127.0.0.1:<port>，不依赖任何外部 SQL 命令行工具。
//! 支持 SQL 账号登录，Windows 下支持当前 Windows 身份（Integrated）登录。

use std::time::Duration;
use tiberius::{AuthMethod, Client, ColumnData, Config};
use tokio::net::TcpStream;
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};

type SqlClient = Client<Compat<TcpStream>>;

const SQL_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const SQL_QUERY_TIMEOUT: Duration = Duration::from_secs(6 * 3600);

async fn connect_tcp(config: &Config) -> Result<TcpStream, String> {
    tokio::time::timeout(SQL_CONNECT_TIMEOUT, TcpStream::connect(config.get_addr()))
        .await
        .map_err(|_| "TCP 连接超时".to_string())?
        .map_err(|e| format!("TCP 连接失败：{}", e))
}

async fn login(client_config: Config, tcp: TcpStream, label: &str) -> Result<SqlClient, String> {
    tokio::time::timeout(SQL_CONNECT_TIMEOUT, Client::connect(client_config, tcp.compat_write()))
        .await
        .map_err(|_| format!("{}超时", label))?
        .map_err(|e| format!("{}：{}", label, e))
}

/// 可长期持有的数据库连接（指定当前数据库），用于防止 AUTO_CLOSE 库空闲关闭导致探针查不到行
pub(crate) struct DbConn {
    _client: SqlClient,
}

impl DbConn {
    pub(crate) async fn connect(port: u16, db: &str, user: &str, pass: &str) -> Result<Self, String> {
        let mut config = Config::new();
        config.host("127.0.0.1");
        config.port(port);
        config.database(db);
        config.authentication(AuthMethod::sql_server(user, pass));
        config.trust_cert();
        let tcp = connect_tcp(&config).await?;
        tcp.set_nodelay(true).ok();
        let client = login(config, tcp, "TDS 登录失败").await?;
        Ok(Self { _client: client })
    }

    #[cfg(target_os = "windows")]
    pub(crate) async fn connect_integrated(port: u16, db: &str) -> Result<Self, String> {
        let mut config = Config::new();
        config.host("127.0.0.1");
        config.port(port);
        config.database(db);
        config.authentication(AuthMethod::Integrated);
        config.trust_cert();
        let tcp = connect_tcp(&config).await?;
        tcp.set_nodelay(true).ok();
        let client = login(config, tcp, "Windows 身份 TDS 登录失败").await?;
        Ok(Self { _client: client })
    }

    #[cfg(not(target_os = "windows"))]
    pub(crate) async fn connect_integrated(_port: u16, _db: &str) -> Result<Self, String> {
        Err("本机 Windows 身份登录仅在 Windows 上可用".into())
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

fn runtime_env_override() -> Option<String> {
    let v = std::env::var("MSSQL_CONTAINER_RUNTIME").ok()?.trim().to_ascii_lowercase();
    if v == "docker" || v == "podman" { Some(v) } else { None }
}

/// 容器运行时命令（默认 docker；本机是 podman 就设 podman）
pub fn runtime_from_env() -> String {
    runtime_env_override().unwrap_or_else(|| "docker".into())
}

fn runtime_candidates(rt: &str) -> Vec<std::path::PathBuf> {
    use std::path::PathBuf;
    let mut out = Vec::new();
    #[cfg(windows)]
    {
        let exe = if rt == "podman" { "podman.exe" } else { "docker.exe" };
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            if rt == "podman" {
                out.push(PathBuf::from(&local).join(r"Programs\Podman\podman.exe"));
            }
        }
        if rt == "podman" {
            out.push(PathBuf::from(r"C:\Program Files\RedHat\Podman\podman.exe"));
            out.push(PathBuf::from(r"C:\Program Files\Podman\podman.exe"));
            out.push(PathBuf::from(r"C:\ProgramData\chocolatey\bin\podman.exe"));
            if let Ok(users) = std::fs::read_dir(r"C:\Users") {
                for u in users.flatten() {
                    out.push(u.path().join(r"AppData\Local\Programs\Podman\podman.exe"));
                }
            }
        } else {
            out.push(PathBuf::from(r"C:\Program Files\Docker\Docker\resources\bin\docker.exe"));
        }
        if let Some(path) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path) {
                out.push(dir.join(exe));
            }
        }
    }
    #[cfg(not(windows))]
    {
        for dir in ["/usr/local/bin", "/usr/bin", "/bin", "/snap/bin"] {
            out.push(PathBuf::from(dir).join(rt));
        }
        if let Some(path) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path) {
                out.push(dir.join(rt));
            }
        }
    }
    out
}

fn resolve_runtime_executable(rt: &str) -> Option<std::path::PathBuf> {
    runtime_candidates(rt).into_iter().find(|p| p.is_file())
}

/// 解析容器 CLI 的绝对路径，兼容服务账户 PATH 不完整；逻辑运行时名保持不变。
pub fn runtime_executable(rt: &str) -> std::path::PathBuf {
    resolve_runtime_executable(rt).unwrap_or_else(|| std::path::PathBuf::from(rt))
}

pub async fn runtime_available(runtime: &str) -> bool {
    let mut c = tokio::process::Command::new(runtime_executable(runtime));
    c.args(["info"]);
    #[cfg(windows)]
    {
        c.creation_flags(0x08000000);
    }
    tokio::time::timeout(Duration::from_secs(15), c.output())
        .await.ok().and_then(|r| r.ok()).map(|o| o.status.success()).unwrap_or(false)
}

async fn connect_sql(port: u16, user: &str, pass: &str) -> Result<SqlClient, String> {
    let mut config = Config::new();
    config.host("127.0.0.1");
    config.port(port);
    config.authentication(AuthMethod::sql_server(user, pass));
    config.trust_cert();
    let tcp = connect_tcp(&config).await?;
    tcp.set_nodelay(true).ok();
    login(config, tcp, "TDS 登录失败").await
}

#[cfg(target_os = "windows")]
async fn connect_integrated(port: u16) -> Result<SqlClient, String> {
    let mut config = Config::new();
    config.host("127.0.0.1");
    config.port(port);
    config.authentication(AuthMethod::Integrated);
    config.trust_cert();
    let tcp = connect_tcp(&config).await?;
    tcp.set_nodelay(true).ok();
    login(config, tcp, "Windows 身份 TDS 登录失败").await
}

#[cfg(not(target_os = "windows"))]
async fn connect_integrated(_port: u16) -> Result<SqlClient, String> {
    Err("本机 Windows 身份登录仅在 Windows 上可用".into())
}

fn cell_string(d: ColumnData<'static>) -> String {
    match d {
        ColumnData::String(Some(s)) => s.into_owned(),
        ColumnData::String(None) => String::new(),
        ColumnData::Bit(Some(v)) => if v { "1".into() } else { "0".into() },
        ColumnData::I32(Some(v)) => v.to_string(),
        ColumnData::I64(Some(v)) => v.to_string(),
        ColumnData::I16(Some(v)) => v.to_string(),
        ColumnData::U8(Some(v)) => v.to_string(),
        other => format!("{:?}", other),
    }
}

async fn query_rows_with(mut client: SqlClient, sql: &str) -> Result<Vec<Vec<String>>, String> {
    let stream = tokio::time::timeout(SQL_QUERY_TIMEOUT, client.simple_query(sql))
        .await
        .map_err(|_| "SQL 执行超时".to_string())?
        .map_err(|e| format!("SQL 执行失败：{}", e))?;
    let results = tokio::time::timeout(SQL_QUERY_TIMEOUT, stream.into_results())
        .await
        .map_err(|_| "SQL 读取结果超时".to_string())?
        .map_err(|e| format!("SQL 执行失败：{}", e))?;
    let _ = client.close().await;
    let mut out = Vec::new();
    for result in results {
        for row in result {
            out.push(row.into_iter().map(cell_string).collect());
        }
    }
    Ok(out)
}

async fn query_rows_sql(port: u16, user: &str, pass: &str, sql: &str) -> Result<Vec<Vec<String>>, String> {
    let client = connect_sql(port, user, pass).await?;
    query_rows_with(client, sql).await
}

async fn query_rows_integrated(port: u16, sql: &str) -> Result<Vec<Vec<String>>, String> {
    let client = connect_integrated(port).await?;
    query_rows_with(client, sql).await
}

fn format_rows(rows: &[Vec<String>], sep: &str) -> String {
    rows.iter()
        .map(|r| r.iter().map(|c| c.trim()).collect::<Vec<_>>().join(sep))
        .collect::<Vec<_>>()
        .join("\n")
}

/// 执行一批 SQL（忽略结果集）；用于 DDL/DML
async fn exec_sql(port: u16, user: &str, pass: &str, sql: &str) -> Result<(), String> {
    query_rows_sql(port, user, pass, sql).await.map(|_| ())
}

async fn exec_sql_integrated(port: u16, sql: &str) -> Result<(), String> {
    query_rows_integrated(port, sql).await.map(|_| ())
}

/// 本地 SQL 执行（指定 SQL 账号），返回结果集文本（行换行、列用 sep 连接）
pub async fn sql_exec_sep(port: u16, login: &str, pw: &str, sql: &str, sep: &str) -> Result<String, String> {
    let rows = query_rows_sql(port, login, pw, sql).await?;
    Ok(format_rows(&rows, sep))
}

pub async fn sql_exec(port: u16, login: &str, pw: &str, sql: &str) -> Result<String, String> {
    let rows = query_rows_sql(port, login, pw, sql).await?;
    Ok(format_rows(&rows, ""))
}

/// Windows 本机身份执行 SQL（Integrated）
pub async fn sql_exec_windows_auth(port: u16, sql: &str) -> Result<String, String> {
    #[cfg(windows)]
    let rows = match query_rows_integrated(port, sql).await {
        Ok(rows) => rows,
        Err(e) => match query_rows_integrated_console_user(port, sql).await {
            Ok(rows) => rows,
            Err(e2) => return Err(format!("{}；当前登录用户执行失败：{}", e, e2)),
        },
    };
    #[cfg(not(windows))]
    let rows = query_rows_integrated(port, sql).await?;
    Ok(format_rows(&rows, ""))
}

#[cfg(windows)]
async fn query_rows_integrated_console_user(port: u16, sql: &str) -> Result<Vec<Vec<String>>, String> {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{ImpersonateLoggedOnUser, RevertToSelf};
    use windows::Win32::System::RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken};

    struct Guard(HANDLE);
    impl Drop for Guard {
        fn drop(&mut self) {
            unsafe {
                let _ = RevertToSelf();
                let _ = CloseHandle(self.0);
            }
        }
    }

    let sql = sql.to_string();
    tokio::task::spawn_blocking(move || unsafe {
        let active = WTSGetActiveConsoleSessionId();
        let mut ids = vec![active];
        ids.extend((0..=10u32).filter(|sid| *sid != active));
        let mut token = HANDLE::default();
        let mut last_err = String::new();
        for sid in ids {
            let mut t = HANDLE::default();
            match WTSQueryUserToken(sid, &mut t) {
                Ok(()) => { token = t; break; }
                Err(e) => last_err = e.to_string(),
            }
        }
        if token.0.is_null() {
            return Err(format!("没有可用的交互登录会话令牌：{}", last_err));
        }
        ImpersonateLoggedOnUser(token).map_err(|e| {
            let _ = CloseHandle(token);
            format!("模拟当前登录 Windows 用户失败：{}", e)
        })?;
        let _guard = Guard(token);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("创建 SQL 执行运行时失败：{}", e))?;
        rt.block_on(query_rows_integrated(port, &sql))
    })
    .await
    .map_err(|e| format!("模拟登录用户执行 SQL 任务失败：{}", e))?
}

#[cfg(windows)]
async fn exec_sql_integrated_console_user(port: u16, sql: &str) -> Result<(), String> {
    query_rows_integrated_console_user(port, sql).await.map(|_| ())
}

async fn tiberius_login(port: u16, user: &str, pass: &str) -> Result<String, String> {
    let rows = query_rows_sql(port, user, pass, "SET NOCOUNT ON; SELECT @@VERSION;").await?;
    let ver = rows.iter().flat_map(|r| r.iter()).next().cloned().unwrap_or_default();
    if ver.is_empty() { Err("empty version".into()) } else { Ok(first_line(&ver, 160)) }
}

async fn tiberius_exec(port: u16, user: &str, pass: &str, sql: &str) -> Result<(), String> {
    exec_sql(port, user, pass, sql).await
}

/// 获取该端口 SQL 实例的 SA 密码：优先 Agent 自身环境变量，其次从挂载的 docker.sock/容器运行时读取 SQL 容器环境变量。
pub async fn sa_password(port: u16) -> Option<String> {
    if let Some(s) = std::env::var("MSSQL_SA_PASSWORD").ok().filter(|s| !s.is_empty()) {
        return Some(s);
    }
    crate::docker_api::sql_container_sa_password(port).await
}

/// 确保指定端口的 Ha 用户可用：
/// 1) 先用 (login, password) 直登；
/// 2) 失败走特权通道修库：SA 当前密码（调用方现填优先，回落 Agent/SQL 容器环境变量）或 Windows 本机身份；
/// 3) 特权通道不可用 → needs_sa=true，控制端向用户要 SA 凭证后重试。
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

    if let Ok(ver) = tiberius_login(port, login, pw).await {
        return (mk(true, format!("{} 登录成功", login), ver), false);
    }

    let sa_cred = match sa_pass.filter(|s| !s.is_empty()) {
        Some(s) => Some(s.to_string()),
        None => sa_password(port).await,
    };

    let sql = ensure_sql(login, pw);
    let mut last_err = String::new();
    let mut privileged_ok = false;

    if let Some(sa) = sa_cred {
        if tiberius_login(port, sa_user, &sa).await.is_ok() {
            match tiberius_exec(port, sa_user, &sa, &sql).await {
                Ok(_) => privileged_ok = true,
                Err(e) => last_err = e,
            }
        } else {
            last_err = format!("SA 账户 {} 登录失败（密码不对或无权限）", sa_user);
        }
    }

    if !privileged_ok {
        match exec_sql_integrated(port, &sql).await {
            Ok(_) => privileged_ok = true,
            Err(e) => { if last_err.is_empty() { last_err = e; } }
        }
    }
    #[cfg(windows)]
    if !privileged_ok {
        match exec_sql_integrated_console_user(port, &sql).await {
            Ok(_) => privileged_ok = true,
            Err(e) => tracing::warn!("以当前登录 Windows 用户身份初始化 SQL 账号失败: {}", e),
        }
    }

    if !privileged_ok {
        let msg = if last_err.is_empty() {
            format!("{} 不存在或密码不对；自动创建需要当前 SA 凭证", login)
        } else {
            format!("{} 登录失败且无法自动修复（{}）", login, last_err)
        };
        return (mk(false, msg, String::new()), true);
    }

    match tiberius_login(port, login, pw).await {
        Ok(ver) => (mk(true, format!("账号不存在或密码已重置，已自动创建/更新 {} 并验证通过", login), ver), false),
        Err(_) => (mk(false, format!("已尝试建账户/重置密码但 {} 登录仍失败", login), String::new()), false),
    }
}

/// 幂等确保批：没有则建（含 CHECK_POLICY）→ 密码统一改成配置密码 → 授 sysadmin
fn ensure_sql(login: &str, pw: &str) -> String {
    format!(
        "IF NOT EXISTS (SELECT 1 FROM sys.server_principals WHERE name=N'{0}') CREATE LOGIN [{0}] WITH PASSWORD='{1}', CHECK_POLICY=OFF, CHECK_EXPIRATION=OFF; ALTER LOGIN [{0}] WITH PASSWORD='{1}', CHECK_POLICY=OFF, CHECK_EXPIRATION=OFF; IF IS_SRVROLEMEMBER('sysadmin', N'{0}') = 0 ALTER SERVER ROLE sysadmin ADD MEMBER [{0}];",
        tsql_ident(login),
        tsql_quote(pw),
    )
}

fn tsql_quote(pw: &str) -> String {
    pw.replace('\'', "''")
}

fn tsql_ident(name: &str) -> String {
    name.replace(']', "]]")
}

/// 取 @@VERSION 输出首行并限长（首行含完整 build 号，避免中途截断）
fn first_line(s: &str, max: usize) -> String {
    s.lines().next().unwrap_or("").trim().chars().take(max).collect()
}

/// `ps -a` 解析出 (容器名, 是否运行中, 端口映射原文)
async fn container_ps_ports(rt: &str) -> Vec<(String, bool, String)> {
    let mut tries: Vec<Option<&str>> = vec![None];
    #[cfg(windows)]
    if rt == "docker" {
        tries.extend([
            Some("npipe:////./pipe/dockerDesktopLinuxEngine"),
            Some("npipe:////./pipe/docker_engine_linux"),
            Some("npipe:////./pipe/docker_engine"),
        ]);
    }
    let mut last_err = String::new();
    for host in tries {
        let mut c = tokio::process::Command::new(runtime_executable(rt));
        if let Some(h) = host {
            c.args(["-H", h]);
        }
        // 只列运行中容器；使用简单分隔符避免不同环境对制表符转义的差异
        c.args(["ps", "--format", "{{.Names}}|{{.Status}}|{{.Ports}}"]);
        #[cfg(windows)]
        {
            c.creation_flags(0x08000000);
        }
        let out = tokio::time::timeout(Duration::from_secs(10), c.output()).await;
        let out = match out {
            Ok(Ok(o)) if o.status.success() => o,
            Ok(Ok(o)) => {
                last_err = format!("{:?}: {}", host, String::from_utf8_lossy(&o.stderr).trim());
                continue;
            }
            Ok(Err(e)) => { last_err = e.to_string(); continue; }
            Err(_) => { last_err = format!("{:?}: timeout", host); continue; }
        };
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let list: Vec<(String, bool, String)> = text.lines().filter_map(|l| {
            let mut parts = l.splitn(3, '|');
            let name = parts.next()?.trim().to_string();
            let status = parts.next().unwrap_or("").trim_start();
            let ports = parts.next().unwrap_or("").trim().to_string();
            if name.is_empty() { return None; }
            Some((name, status.starts_with("Up"), ports))
        }).collect();
        if !list.is_empty() { return list; }
        last_err = format!("{:?}: 空容器列表", host);
    }
    if !last_err.is_empty() {
        static ONCE: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        if ONCE.set(()).is_ok() {
            tracing::warn!("获取 {} 容器列表失败：{}", rt, last_err);
        }
    }
    Vec::new()
}

fn port_mapped(ports: &str, port: u16) -> bool {
    let needle = format!(":{}->", port);
    ports.split(',').any(|p| p.trim().contains(&needle))
}

/// 本机端口对应的运行中 MSSQL 容器（容器化部署时）；返回 (容器名, 运行时)
pub async fn container_for_port(port: u16) -> Option<(String, String)> {
    let mut candidates: Vec<String> = Vec::new();
    if let Some(rt) = runtime_env_override() {
        candidates.push(rt);
    }
    for rt in ["docker", "podman"] {
        if !candidates.iter().any(|c| c == rt) {
            candidates.push(rt.to_string());
        }
    }
    for rt in candidates {
        let list = container_ps_ports(&rt).await;
        if let Some((n, _, _)) = list.into_iter().find(|(_, up, ports)| *up && port_mapped(ports, port)) {
            return Some((n, rt));
        }
    }
    None
}

/// 容器内执行 shell（建目录等）；非容器直接返回 Ok
pub async fn container_shell(port: u16, cmd: &str) -> Result<(), String> {
    let Some((name, rt)) = container_for_port(port).await else { return Ok(()); };
    let mut c = tokio::process::Command::new(runtime_executable(&rt));
    c.args(["exec", &name, "sh", "-c", cmd]);
    #[cfg(windows)]
    {
        c.creation_flags(0x08000000);
    }
    let out = tokio::time::timeout(Duration::from_secs(60), c.output())
        .await.map_err(|_| "容器命令超时".to_string())?
        .map_err(|e| format!("容器命令启动失败：{}", e))?;
    if out.status.success() { Ok(()) } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

/// 宿主机文件 → 本机容器（非容器无需拷贝）
pub async fn container_copy_in(port: u16, host: &std::path::Path, container_path: &str) -> Result<(), String> {
    let Some((name, rt)) = container_for_port(port).await else { return Ok(()); };
    let mut c = tokio::process::Command::new(runtime_executable(&rt));
    c.args(["cp", &host.to_string_lossy().to_string(), &format!("{}:{}", name, container_path)]);
    #[cfg(windows)]
    {
        c.creation_flags(0x08000000);
    }
    let out = tokio::time::timeout(Duration::from_secs(300), c.output())
        .await.map_err(|_| "容器文件拷贝超时".to_string())?
        .map_err(|e| format!("容器文件拷贝失败：{}", e))?;
    if out.status.success() { Ok(()) } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

/// 本机容器 → 宿主机文件（非容器无需拷贝）
pub async fn container_copy_out(port: u16, container_path: &str, host: &std::path::Path) -> Result<(), String> {
    let Some((name, rt)) = container_for_port(port).await else { return Ok(()); };
    if let Some(p) = host.parent() { let _ = std::fs::create_dir_all(p); }
    let mut c = tokio::process::Command::new(runtime_executable(&rt));
    c.args(["cp", &format!("{}:{}", name, container_path), &host.to_string_lossy().to_string()]);
    #[cfg(windows)]
    {
        c.creation_flags(0x08000000);
    }
    let out = tokio::time::timeout(Duration::from_secs(300), c.output())
        .await.map_err(|_| "容器文件拷贝超时".to_string())?
        .map_err(|e| format!("容器文件拷贝失败：{}", e))?;
    if out.status.success() { Ok(()) } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

/// 查找空闲宿主机端口（从 start 开始递增）
pub async fn find_free_port(start: u16) -> u16 {
    for offset in 0..32u16 {
        let port = start.saturating_add(offset);
        if port == 0 { continue; }
        if tokio::net::TcpListener::bind(("127.0.0.1", port)).await.is_ok() {
            return port;
        }
    }
    start
}

async fn command_exists(cmd: &str) -> bool {
    let mut c = tokio::process::Command::new(runtime_executable(cmd));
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
                if let Ok(p) = left[colon + 1..].parse::<u16>() { return p; }
            } else if let Ok(p) = left.parse::<u16>() { return p; }
        }
    }
    0
}

async fn list_container_instances(rt: &str) -> Vec<crate::model::DbInstance> {
    let mut c = tokio::process::Command::new(runtime_executable(rt));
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
        if id.is_empty() { continue; }
        let low = format!("{} {}", name, image).to_lowercase();
        if !(low.contains("mssql") || low.contains("sqlserver") || low.contains("sql-server")) { continue; }
        if !status.to_lowercase().starts_with("up") { continue; }
        let host_port = parse_container_host_port(&ports);
        if host_port == 0 { continue; }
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
            ..Default::default()
        });
    }
    res
}

#[cfg(windows)]
#[derive(Clone)]
struct WinSqlInst {
    svc: String,
    #[allow(dead_code)]
    inst: String,
    base: String,
    tcp_key: String,
    ipall: String,
    preferred: u16,
    tcp_enabled: bool,
    port: u16,
    connected: bool,
}

#[cfg(windows)]
async fn tcp_port_free(port: u16) -> bool {
    if tokio::time::timeout(Duration::from_millis(300), TcpStream::connect(("127.0.0.1", port)))
        .await.map(|r| r.is_ok()).unwrap_or(false)
    {
        return false;
    }
    tokio::net::TcpListener::bind(("127.0.0.1", port)).await.is_ok()
}

#[cfg(windows)]
async fn next_free_port(start: u16, used: &std::collections::HashSet<u16>) -> u16 {
    let mut p = start.max(1024);
    for _ in 0..2000 {
        if !used.contains(&p) && tcp_port_free(p).await { return p; }
        p = p.saturating_add(1);
    }
    start
}

/// 枚举运行中的 Windows SQL 实例并分配唯一端口：
/// 已启用 TCP 的实例优先保留自身端口；未启用的实例优先用原配置端口（未被占用时），否则自动选空闲端口。
#[cfg(windows)]
async fn native_service_configs() -> Vec<WinSqlInst> {
    let services = match crate::sys::list_sql_services() {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    if services.is_empty() { return Vec::new(); }
    let mut list: Vec<WinSqlInst> = Vec::new();
    for svc in services {
        let inst = svc.strip_prefix("MSSQL$").unwrap_or("MSSQLSERVER").to_string();
        let iid = crate::sys::reg_get_sz(r"HKLM\SOFTWARE\Microsoft\Microsoft SQL Server\Instance Names\SQL", &inst).unwrap_or_default();
        if !iid.starts_with("MSSQL") { continue; }
        let base = format!(r"HKLM\SOFTWARE\Microsoft\Microsoft SQL Server\{}\MSSQLServer", iid);
        let tcp_key = format!(r"{}\SuperSocketNetLib\Tcp", base);
        let ipall = format!(r"{}\IPAll", tcp_key);
        let static_port: u16 = crate::sys::reg_get_sz(&ipall, "TcpPort").and_then(|s| s.trim().parse().ok()).unwrap_or(0);
        let dyn_port: u16 = crate::sys::reg_get_sz(&ipall, "TcpDynamicPorts").and_then(|s| s.split(',').next().and_then(|x| x.trim().parse().ok())).unwrap_or(0);
        let tcp_enabled = crate::sys::reg_get_dword(&tcp_key, "Enabled").map(|v| v != 0).unwrap_or(false);
        let preferred = if static_port > 0 { static_port } else if dyn_port > 0 { dyn_port } else { 1433 };
        list.push(WinSqlInst {
            svc, inst, base, tcp_key, ipall, preferred, tcp_enabled,
            port: 0, connected: false,
        });
    }
    let mut used = std::collections::HashSet::new();
    for item in list.iter_mut() {
        let chosen = if item.tcp_enabled {
            if !used.contains(&item.preferred) { item.preferred }
            else { next_free_port(1433, &used).await }
        } else if !used.contains(&item.preferred) && tcp_port_free(item.preferred).await {
            item.preferred
        } else {
            next_free_port(1433, &used).await
        };
        used.insert(chosen);
        item.port = chosen;
        item.connected = tokio::time::timeout(Duration::from_millis(700), TcpStream::connect(("127.0.0.1", chosen)))
            .await.map(|r| r.is_ok()).unwrap_or(false);
    }
    list
}

/// 新装 Windows SQL 可能还没启用 TCP：加入/建集群前自动开启所选实例的 TCP 并重启服务。
/// 多实例时每个实例分配不冲突的端口，只启用被选中的那个实例；若目标端口被占用会自动换空闲端口并返回实际端口。
pub async fn ensure_native_tcp(port: u16) -> Result<Option<u16>, String> {
    #[cfg(windows)]
    {
        if tokio::time::timeout(Duration::from_millis(700), TcpStream::connect(("127.0.0.1", port)))
            .await.map(|r| r.is_ok()).unwrap_or(false)
        {
            return Ok(None);
        }
        let configs = native_service_configs().await;
        if configs.is_empty() { return Ok(None); }
        let idx = configs.iter().position(|c| c.port == port)
            .or_else(|| configs.iter().position(|c| !c.connected))
            .unwrap_or(0);
        let actual = {
            // 如果选中实例分配到的端口仍被其他进程占用，重新找空闲端口
            if configs[idx].connected { configs[idx].port } else {
                let mut used: std::collections::HashSet<u16> = configs.iter().enumerate()
                    .filter(|(i, _)| *i != idx).map(|(_, c)| c.port).collect();
                if tcp_port_free(configs[idx].port).await { configs[idx].port }
                else {
                    let np = next_free_port(1433, &used).await;
                    used.insert(np);
                    np
                }
            }
        };
        let c = &configs[idx];
        crate::sys::reg_set_dword(&c.base, "LoginMode", 2)?;
        crate::sys::reg_set_dword(&c.tcp_key, "Enabled", 1)?;
        crate::sys::reg_set_sz(&c.ipall, "TcpPort", &actual.to_string())?;
        crate::sys::reg_set_sz(&c.ipall, "TcpDynamicPorts", "")?;
        crate::sys::restart_service(&c.svc)?;
        let rule = format!("MSSQLHA-{}", actual);
        let _ = crate::sys::firewall_delete(&rule);
        crate::sys::firewall_ensure(&rule, actual)?;
        for _ in 0..30 {
            if tokio::time::timeout(Duration::from_millis(700), TcpStream::connect(("127.0.0.1", actual)))
                .await.map(|r| r.is_ok()).unwrap_or(false)
            {
                return Ok(Some(actual));
            }
            tokio::time::sleep(Duration::from_millis(600)).await;
        }
        Err(format!("已尝试开启 TCP（服务 {} 端口 {}），但端口仍未就绪，请检查 SQL Server 服务状态", c.svc, actual))
    }
    #[cfg(not(windows))]
    {
        let _ = port;
        Ok(None)
    }
}

#[cfg(windows)]
async fn list_native_instances() -> Vec<crate::model::DbInstance> {
    let configs = native_service_configs().await;
    let mut res = Vec::new();
    for c in configs {
        res.push(crate::model::DbInstance {
            id: format!("native:{}", c.inst),
            kind: "native".into(),
            runtime: String::new(),
            name: c.inst,
            ip: crate::rpc::local_ip(),
            container_id: String::new(),
            image: String::new(),
            host_port: c.port,
            container_port: c.port,
            running: true,
            version: String::new(),
            selectable: true,
            note: if c.connected { String::new() } else { "TCP 未启用（加入时自动开启）".into() },
            ..Default::default()
        });
    }
    res
}

#[cfg(not(windows))]
async fn list_native_instances() -> Vec<crate::model::DbInstance> {
    let port: u16 = std::env::var("MSSQL_PORT").ok().and_then(|s| s.parse().ok()).unwrap_or(1433);
    if tokio::time::timeout(Duration::from_secs(2), TcpStream::connect(("127.0.0.1", port)))
        .await.map(|r| r.is_ok()).unwrap_or(false)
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
            ..Default::default()
        }]
    } else { Vec::new() }
}

pub async fn list_db_instances() -> Vec<crate::model::DbInstance> {
    let docker = async { if command_exists("docker").await { list_container_instances("docker").await } else { Vec::new() } };
    let podman = async { if command_exists("podman").await { list_container_instances("podman").await } else { Vec::new() } };
    let native = list_native_instances();
    let (d, p, n) = tokio::join!(docker, podman, native);
    let mut out: Vec<crate::model::DbInstance> = Vec::new();
    for rt in [d, p] { out.extend(rt); }
    for x in n {
        if !out.iter().any(|y| y.host_port == x.host_port) { out.push(x); }
    }
    let mut seen = std::collections::HashSet::new();
    out.retain(|x| seen.insert(x.host_port));
    out
}

