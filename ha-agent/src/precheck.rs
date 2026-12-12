//! precheck：单节点部署前的真实环境检测（Win/Linux 双实现，无第三方依赖）。
//! 语义：ok=false + fatal=true 才是硬失败（阻断安装）；其余只告警，写入运行日志。
//! 被 cluster.precheck / deploySelf / 联合部署屏障复用，结果同时记入 AppState::last_precheck。

use std::net::ToSocketAddrs;
use std::path::Path;
use std::time::Duration;

use crate::model::{PrecheckItem, PrecheckReport};
use crate::rpc::parse_host_port;

fn item(id: &str, ok: bool, fatal: bool, detail: String) -> PrecheckItem {
    PrecheckItem { id: id.into(), ok, fatal, detail }
}

/// 带超时的外部命令，成功返回 stdout（trim 后），失败/超时返回 None。
async fn cmd_out(prog: &str, args: &[&str]) -> Option<String> {
    let mut c = tokio::process::Command::new(prog);
    c.args(args);
    #[cfg(windows)]
    {
        c.creation_flags(0x08000000); // CREATE_NO_WINDOW，后台 agent 不弹窗
    }
    let out = tokio::time::timeout(Duration::from_secs(8), c.output()).await.ok()?.ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        None
    }
}

fn hostname() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "unknown".into())
}

/// data_dir 所在盘符/挂载点的可用空间（GB）；拿不到返回 None（按告警不阻断）。
async fn disk_free_gb(data_dir: &Path) -> Option<f64> {
    #[cfg(windows)]
    {
        let drive = data_dir.to_string_lossy().chars().next().unwrap_or('C');
        let ps = format!("[Math]::Round((Get-PSDrive {}).Free/1GB,1)", drive);
        let out = cmd_out("powershell", &["-NoProfile", "-Command", &ps]).await?;
        out.parse::<f64>().ok()
    }
    #[cfg(not(windows))]
    {
        let out = cmd_out("df", &["-k", "--output=avail", &data_dir.to_string_lossy()]).await?;
        let kb: f64 = out.lines().last()?.trim().parse().ok()?;
        Some((kb / 1024.0 / 1024.0 * 10.0).round() / 10.0)
    }
}

async fn admin_check() -> PrecheckItem {
    #[cfg(windows)]
    {
        // net session 仅管理员能成功（域/工作组通用，无需解析输出）
        match cmd_out("cmd", &["/C", "net session"]).await {
            Some(_) => item("admin", true, false, "当前为管理员权限".into()),
            None => item("admin", false, false,
                "非管理员运行：真实安装 MSSQL 会失败，请以管理员身份运行 agent 后重试".into()),
        }
    }
    #[cfg(not(windows))]
    {
        match cmd_out("id", &["-u"]).await {
            Some(uid) if uid == "0" => item("admin", true, false, "当前为 root".into()),
            _ => item("admin", false, false,
                "非 root 运行：真实安装 mssql-server 会失败，请用 sudo/服务方式运行".into()),
        }
    }
}

async fn mssql_check() -> (bool, PrecheckItem) {
    // 安装模式：显式容器走容器检测；auto 则运行时可用也走容器（与安装侧 resolve_mode 一致）
    let mode_req = std::env::var("MSSQL_INSTALL_MODE").unwrap_or_default().to_lowercase();
    let rt = crate::mssql::runtime_from_env();
    let use_docker = ["docker", "podman", "container"].contains(&mode_req.as_str())
        || (mode_req != "native" && crate::mssql::runtime_available(&rt).await);
    if use_docker {
        return mssql_check_container(&mode_req, &rt).await;
    }
    #[cfg(windows)]
    {
        // 先看服务是否在跑，再看注册表是否有实例残留
        if let Some(out) = cmd_out("sc", &["query", "MSSQLSERVER"]).await {
            if out.contains("RUNNING") {
                return (true, item("mssql", true, false, "MSSQLSERVER 服务运行中，安装步骤可跳过".into()));
            }
            return (true, item("mssql", true, false, "检测到 MSSQL 实例但服务未运行，安装步骤先尝试拉起".into()));
        }
        if cmd_out("reg", &["query", r"HKLM\SOFTWARE\Microsoft\Microsoft SQL Server\Instance Names\SQL"]).await.is_some() {
            return (true, item("mssql", true, false, "注册表有 MSSQL 具名实例残留，安装步骤先尝试拉起".into()));
        }
        (false, item("mssql", false, false, "未检测到 MSSQL，部署时将执行全新安装".into()))
    }
    #[cfg(not(windows))]
    {
        if Path::new("/opt/mssql/bin/sqlservr").exists() {
            if let Some(st) = cmd_out("systemctl", &["is-active", "mssql-server"]).await {
                if st == "active" {
                    return (true, item("mssql", true, false, "mssql-server 运行中，安装步骤可跳过".into()));
                }
            }
            return (true, item("mssql", true, false, "检测到 sqlservr 但服务未激活，安装步骤先尝试拉起".into()));
        }
        (false, item("mssql", false, false, "未检测到 mssql-server，部署时将执行全新安装".into()))
    }
}

/// 容器模式的 MSSQL 检测：容器运行中→复用；存在未跑→拉起；都没有→拉镜像创建
async fn mssql_check_container(mode_req: &str, rt: &str) -> (bool, PrecheckItem) {
    let name = std::env::var("MSSQL_CONTAINER_NAME").unwrap_or_else(|_| "mssqlha".into());
    match cmd_out(rt, &["ps", "-a", "--format", "{{.Names}}\t{{.Status}}"]).await {
        None => (false, item("mssql", false, false, if ["docker", "podman", "container"].contains(&mode_req) {
            format!("容器运行时 {} 不可用：显式容器模式部署将被阻断，请先启动它", rt)
        } else {
            format!("容器运行时 {} 不可用：auto 模式部署时自动回落原生安装", rt)
        })),
        Some(text) => {
            for line in text.lines() {
                if let Some((n, status)) = line.split_once('\t') {
                    if n.trim() == name {
                        if status.trim_start().starts_with("Up") {
                            return (true, item("mssql", true, false,
                                format!("容器 {} 运行中，安装步骤复用", name)));
                        }
                        return (true, item("mssql", true, false,
                            format!("容器 {} 已存在但未运行，安装步骤先 docker start 拉起", name)));
                    }
                }
            }
            (false, item("mssql", false, false,
                format!("未检测到容器 {}，部署时将拉镜像创建（首次约1.5GB）", name)))
        }
    }
}

/// 本机环境 + 对端连通性检测。peers 为 (节点id, ip或host:port)。
pub async fn run_precheck(data_dir: &Path, self_ip: &str, peers: Vec<(String, String)>) -> PrecheckReport {
    let mut items = vec![
        item("os", true, false, format!("{}/{} 主机名={} 本机IP={}",
            std::env::consts::OS, std::env::consts::ARCH, hostname(), self_ip)),
        admin_check().await,
    ];
    let (mssql_found, mssql_item) = mssql_check().await;
    items.push(mssql_item);

    match disk_free_gb(data_dir).await {
        Some(gb) if gb >= 10.0 => items.push(item("disk", true, false, format!("数据盘可用 {:.1}GB", gb))),
        Some(gb) => items.push(item("disk", false, false,
            format!("数据盘仅剩 {:.1}GB（建议≥10GB），安装可能失败，请先清理", gb))),
        None => items.push(item("disk", false, false, "未能获取磁盘余量，请人工确认数据盘≥10GB".into())),
    }

    // 数据目录可写：唯一的硬失败项（写不下其它全白搭）
    let probe = data_dir.join(".writetest");
    match std::fs::write(&probe, b"1").and_then(|_| std::fs::remove_file(&probe)) {
        Ok(_) => items.push(item("datadir", true, true,
            format!("数据目录可写：{}", data_dir.to_string_lossy()))),
        Err(e) => items.push(item("datadir", false, true,
            format!("数据目录不可写（{}）：{}，已阻断安装", data_dir.to_string_lossy(), e))),
    }

    // 端口：MSSQL 在用属正常占用，否则告警冲突（端口可配 MSSQL_PORT，默认 1433）
    let sql_port: u16 = std::env::var("MSSQL_PORT").ok().and_then(|v| v.parse().ok()).unwrap_or(1433);
    match std::net::TcpListener::bind(format!("0.0.0.0:{}", sql_port)) {
        Ok(_) => items.push(item("port1433", true, false, format!("{} 空闲", sql_port))),
        Err(_) if mssql_found => items.push(item("port1433", true, false, format!("{} 被占用（MSSQL 在用，正常）", sql_port))),
        Err(_) => items.push(item("port1433", false, false, format!("{} 被占用但未检测到 MSSQL，请排查端口冲突", sql_port))),
    }

    // 对端 agent 连通性（2s 超时逐个测，节点少可接受串行）
    if peers.is_empty() {
        items.push(item("peers", true, false, "单节点，无对端可测".into()));
    } else {
        let mut parts = Vec::new();
        let mut all_ok = true;
        for (id, ip) in &peers {
            let (h, p) = parse_host_port(ip);
            let addr = format!("{}:{}", h, p);
            // IP 直连秒回；主机名走系统解析，解析失败按不可达计
            let ok = addr.as_str().to_socket_addrs().ok()
                .and_then(|mut it| it.next())
                .and_then(|sa| std::net::TcpStream::connect_timeout(&sa, Duration::from_secs(2)).ok())
                .is_some();
            if !ok { all_ok = false; }
            parts.push(format!("{} {} {}", id, addr, if ok { "可达" } else { "超时(2s)" }));
        }
        items.push(item("peers", all_ok, false, parts.join("；")));
    }

    let ok = items.iter().all(|i| i.ok || !i.fatal);
    PrecheckReport {
        ok,
        items,
        checked_at: chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
    }
}
