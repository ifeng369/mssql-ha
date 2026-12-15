use serde_json::Value;
use std::sync::Mutex;
use tauri::Manager;

// 当前管理的 agent 目标（控制台入口选定后切换；控制端与 agent 独立部署，启动时无默认目标）
struct AgentTarget(Mutex<String>);

fn target_of(app: &tauri::AppHandle) -> Option<String> {
    app.state::<AgentTarget>().0.lock().ok().map(|t| t.clone()).filter(|t| !t.is_empty())
}

/// 解析用户输入的 host[:port]，缺省 18630；与 agent 端 parse_host_port 口径一致
fn parse_target(raw: &str) -> Result<(String, u16), String> {
    let t = raw.trim().to_string();
    if t.is_empty() || t.len() > 64 {
        return Err("目标地址为空或过长".into());
    }
    if !t.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == ':' || c == '-' || c == '_') {
        return Err("目标地址非法".into());
    }
    let (host, port) = match t.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() && !p.is_empty() => {
            let port: u16 = p.parse().map_err(|_| "端口非法".to_string())?;
            (h.to_string(), port)
        }
        _ => (t.clone(), 18630),
    };
    if host.is_empty() {
        return Err("目标地址非法".into());
    }
    Ok((host, port))
}

#[tauri::command]
async fn set_agent_target(app: tauri::AppHandle, ip: String) -> Result<String, String> {
    // 仅允许 host[:port] 字符，防 SSRF 到 unix socket 之类；端口缺省 18630
    let (host, port) = parse_target(&ip)?;
    let url = format!("http://{}:{}/rpc", host, port);
    *app.state::<AgentTarget>().0.lock().map_err(|_| "state locked".to_string())? = url.clone();
    Ok(url)
}

#[tauri::command]
async fn rpc(app: tauri::AppHandle, method: String, params: Value) -> Result<Value, String> {    // 转发到当前选定的 agent（入口选集群后切换），控制台本身不存业务状态
    let url = match target_of(&app) {
        Some(u) => u,
        None => {
            // 冷启动：尚未选定目标时，仅允许带地址的 cluster.probe 直连（手动添加第一个节点就靠它）
            if method == "cluster.probe" {
                let raw = params.get("ip").and_then(|v| v.as_str()).unwrap_or("");
                if raw.trim().is_empty() {
                    return Err("未选择管理目标，请先在选集群页添加节点".into());
                }
                let (host, port) = parse_target(raw)?;
                format!("http://{}:{}/rpc", host, port)
            } else {
                return Err("未选择管理目标，请先在选集群页添加节点并进入".into());
            }
        }
    };
    let client = reqwest::Client::new();
    let resp = client
        .post(url)
        .json(&serde_json::json!({ "method": method, "params": params }))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let v: Value = resp.json().await.map_err(|e| e.to_string())?;
    if let Some(err) = v.get("error").and_then(|e| e.as_str()) {
        return Err(err.to_string());
    }
    Ok(v)
}

#[tauri::command]
fn window_minimize(win: tauri::Window) -> Result<(), String> {
    win.minimize().map_err(|e| e.to_string())
}

#[tauri::command]
fn window_close(win: tauri::Window) -> Result<(), String> {
    win.close().map_err(|e| e.to_string())
}

/// 管理端自更新：下载更新包 → 验 SHA → 脱离本进程拉起安装器 → 直接退出。
/// 不用 PS 等待脚本：安装器是独立进程，本进程退出后它才接管，不存在“自己替换自己”的竞态，也不怕 AV/执行策略拦截。
/// 发布资产建议用安装器（.exe）；若资产本身就是绿色版主程序，拉起后即以新版本运行。
#[tauri::command]
async fn update_console(url: String, sha256: String, name: String) -> Result<String, String> {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err("更新地址非法".into());
    }
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        return Err("文件名非法".into());
    }
    let dir = std::env::temp_dir().join("mssqlha-console-update");
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建更新目录失败：{e}"))?;
    let target = dir.join(&name);
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(60))
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client
        .get(&url)
        .header("User-Agent", "MssqlHA-console")
        .send()
        .await
        .map_err(|e| format!("下载失败：{e}"))?;
    let mut resp = resp.error_for_status().map_err(|e| format!("下载失败：{e}"))?;
    let mut file = tokio::fs::File::create(&target).await.map_err(|e| format!("创建更新文件失败：{e}"))?;
    use tokio::io::AsyncWriteExt;
    loop {
        match resp.chunk().await.map_err(|e| format!("下载中断：{e}"))? {
            Some(c) => file.write_all(&c).await.map_err(|e| format!("写入更新文件失败：{e}"))?,
            None => break,
        }
    }
    file.flush().await.ok();
    drop(file);
    if !sha256.trim().is_empty() {
        let bytes = std::fs::read(&target).map_err(|e| format!("读取更新包失败：{e}"))?;
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(&bytes);
        let digest = format!("{:x}", h.finalize());
        if !digest.eq_ignore_ascii_case(sha256.trim()) {
            let _ = std::fs::remove_file(&target);
            return Err("控制台更新包 SHA256 校验失败".into());
        }
    }
    let target_str = target.to_string_lossy().to_string();
    // 安装器脱离本进程拉起后直接退出，由安装器接管后续；本函数成功时不再返回。
    std::process::Command::new("cmd.exe")
        .args(["/c", "start", "", &target_str])
        .spawn()
        .map_err(|e| format!("启动更新包失败：{e}"))?;
    std::process::exit(0);
}

/// 本机各网卡 IPv4（回环/链路本地除外）；Win 走 powershell 取数，Linux/mac 走 hostname/ip，兜底 UDP 技巧
fn local_ipv4s() -> Vec<String> {
    let mut ips: Vec<String> = Vec::new();
    #[cfg(target_os = "windows")]
    {
        if let Ok(out) = std::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", "Get-NetIPAddress -AddressFamily IPv4 | Where-Object { $_.IPAddress -notlike '127.*' -and $_.IPAddress -notlike '169.254.*' } | Select-Object -ExpandProperty IPAddress"])
            .output()
        {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                let t = line.trim();
                if !t.is_empty() && t.contains('.') && t.chars().all(|c| c.is_ascii_digit() || c == '.') {
                    ips.push(t.to_string());
                }
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        if let Ok(out) = std::process::Command::new("sh")
            .args(["-c", "hostname -I 2>/dev/null; ip -4 -o addr show 2>/dev/null | awk '{print $4}' | cut -d/ -f1"])
            .output()
        {
            for tok in String::from_utf8_lossy(&out.stdout).split_whitespace() {
                let t = tok.trim();
                if !t.is_empty() && !t.starts_with("127.") && !t.starts_with("169.254.") && t.contains('.') {
                    ips.push(t.to_string());
                }
            }
        }
    }
    if ips.is_empty() {
        if let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0") {
            if sock.connect("8.8.8.8:80").is_ok() {
                if let Ok(addr) = sock.local_addr() {
                    let ip = addr.ip().to_string();
                    if !ip.starts_with("127.") {
                        ips.push(ip);
                    }
                }
            }
        }
    }
    ips.sort();
    ips.dedup();
    ips
}

/// 本机各子网（IP + 前缀长），供 UDP 定向广播用；Win 取 PrefixLength，非 Win 沿用已有枚举并按 /24 计
fn local_subnets(known_ips: &[String]) -> Vec<(std::net::Ipv4Addr, u8)> {
    use std::net::Ipv4Addr;
    let mut out: Vec<(Ipv4Addr, u8)> = Vec::new();
    #[cfg(target_os = "windows")]
    {
        if let Ok(o) = std::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", "Get-NetIPAddress -AddressFamily IPv4 | Select-Object IPAddress,PrefixLength | ForEach-Object { '{0} {1}' -f $_.IPAddress,$_.PrefixLength }"])
            .output()
        {
            for line in String::from_utf8_lossy(&o.stdout).lines() {
                let mut it = line.split_whitespace();
                let (ip, plen) = (it.next().unwrap_or(""), it.next().unwrap_or(""));
                if let (Ok(a), Ok(p)) = (ip.parse::<Ipv4Addr>(), plen.parse::<u8>()) {
                    if !a.is_loopback() && !ip.starts_with("169.254.") && (1..=32).contains(&p) {
                        out.push((a, p));
                    }
                }
            }
        }
    }
    if out.is_empty() {
        for s in known_ips {
            if let Ok(a) = s.parse::<Ipv4Addr>() {
                out.push((a, 24));
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// 子网定向广播地址（ip 置主机位全 1）；/31+/32 无广播域，退回受限广播
fn directed_broadcast(ip: std::net::Ipv4Addr, plen: u8) -> std::net::Ipv4Addr {
    if plen >= 31 {
        return std::net::Ipv4Addr::BROADCAST;
    }
    let mask = !0u32 << (32 - plen);
    std::net::Ipv4Addr::from(u32::from(ip) & mask | !mask)
}

/// 子网缓存：局域网拓扑不常变，缓存 5 分钟，重复扫描省掉每次起 powershell
static SUBNET_CACHE: std::sync::OnceLock<tokio::sync::Mutex<Option<(tokio::time::Instant, Vec<String>, Vec<(std::net::Ipv4Addr, u8)>)>>> =
    std::sync::OnceLock::new();

async fn cached_self_net() -> (Vec<String>, Vec<(std::net::Ipv4Addr, u8)>) {
    let now = tokio::time::Instant::now();
    if let Some(m) = SUBNET_CACHE.get() {
        if let Some((t, ips, subs)) = m.lock().await.clone() {
            if now.saturating_duration_since(t) < std::time::Duration::from_secs(300) {
                return (ips, subs);
            }
        }
    }
    let ips = local_ipv4s();
    let subs = local_subnets(&ips);
    if let Some(m) = SUBNET_CACHE.get() {
        *m.lock().await = Some((now, ips.clone(), subs.clone()));
    } else {
        let _ = SUBNET_CACHE.set(tokio::sync::Mutex::new(Some((now, ips.clone(), subs.clone()))));
    }
    (ips, subs)
}

/// UDP 定向广播收包（窗口 1.0s；与 mDNS 并发跑，总耗时取两者最大）
async fn broadcast_collect(
    subnets: &[(std::net::Ipv4Addr, u8)],
    self_ips: &[String],
) -> Vec<Value> {
    use std::net::Ipv4Addr;
    let mut out: Vec<Value> = Vec::new();
    let Ok(sock) = tokio::net::UdpSocket::bind("0.0.0.0:0").await else { return out };
    if sock.set_broadcast(true).is_err() {
        return out;
    }
    for (ip, plen) in subnets {
        let bcast = directed_broadcast(*ip, *plen);
        let _ = sock.send_to(b"MSSQLHA_DISCOVER/1 scan", (bcast, 18631u16)).await;
    }
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(1000);
    let mut seen = std::collections::HashSet::new();
    let mut buf = [0u8; 1024];
    loop {
        let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remain.is_zero() {
            break;
        }
        match tokio::time::timeout(remain, sock.recv_from(&mut buf)).await {
            Ok(Ok((n, _peer))) => {
                let v: Value = match serde_json::from_slice(&buf[..n]) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                if v.get("proto").and_then(|x| x.as_str()) != Some("mssqlha-discover/1") {
                    continue; // 非本协议回包忽略
                }
                let rip = v.get("ip").and_then(|x| x.as_str()).unwrap_or("").to_string();
                let rport = v.get("port").and_then(|x| x.as_u64()).unwrap_or(18630) as u16;
                let rfp = v.get("fp").and_then(|x| x.as_str()).unwrap_or("").to_string();
                // 同一 agent 经多网卡/多子网广播会回多包：按 (fp,port) 去重，无 fp 才回落 (ip,port)
                let dkey = if rfp.is_empty() { format!("ip:{}", rip) } else { format!("fp:{}", rfp) };
                if rip.is_empty() || rip.parse::<Ipv4Addr>().is_err() || !seen.insert((dkey, rport)) {
                    continue;
                }
                let ip = if rport == 18630 { rip.clone() } else { format!("{}:{}", rip, rport) };
                out.push(serde_json::json!({
                    "ip": ip,
                    "fp": rfp,
                    "clusterName": v.get("clusterName").and_then(|x| x.as_str()).unwrap_or(""),
                    "hasPassword": v.get("hasPassword").and_then(|x| x.as_bool()).unwrap_or(false),
                    "phase": v.get("phase").and_then(|x| x.as_str()).unwrap_or(""),
                    "nodeCount": v.get("nodeCount").and_then(|x| x.as_u64()).unwrap_or(0),
                    "factory": v.get("factory").and_then(|x| x.as_bool()).unwrap_or(false),
                    "isSelf": self_ips.iter().any(|s| s == &rip),
                }));
            }
            _ => break, // 收包超时 → 本轮收齐
        }
    }
    out
}

/// mDNS 浏览（窗口 2.0s；与广播并发跑）
fn mdns_collect() -> Vec<Value> {
    use std::time::{Duration, Instant};
    let mut v: Vec<Value> = Vec::new();
    let daemon = match mdns_sd::ServiceDaemon::new() {
        Ok(d) => d,
        Err(_) => return v,
    };
    let rx = match daemon.browse("_mssqlha._tcp.local.") {
        Ok(r) => r,
        Err(_) => return v,
    };
    let deadline = Instant::now() + Duration::from_millis(2000);
    loop {
        let remain = deadline.saturating_duration_since(Instant::now());
        if remain.is_zero() {
            break;
        }
        match rx.recv_timeout(remain) {
            Ok(mdns_sd::ServiceEvent::ServiceResolved(info)) => {
                let rip = info
                    .get_addresses()
                    .iter()
                    .find(|a| a.is_ipv4() && !a.is_loopback())
                    .or_else(|| info.get_addresses().iter().find(|a| a.is_ipv4()))
                    .map(|a| a.to_string())
                    .unwrap_or_default();
                if rip.is_empty() || rip.parse::<std::net::Ipv4Addr>().is_err() {
                    continue;
                }
                let g = |k: &str| info.get_property_val_str(k).unwrap_or("");
                v.push(serde_json::json!({
                    "rip": rip,
                    "rport": info.get_port(),
                    "fp": g("fp"),
                    "clusterName": g("cn"),
                    "hasPassword": g("pw") == "1",
                    "phase": g("ph"),
                    "nodeCount": g("nn").parse::<u64>().unwrap_or(0),
                    "factory": g("fac") == "1",
                }));
            }
            Ok(_) => continue, // 忽略 SearchStarted / ServiceFound 等中间事件，继续等 ServiceResolved
            Err(_) => break,   // 超时或浏览结束 → 本轮收齐
        }
    }
    v // daemon 释放时自动停止浏览
}

/// 控制端独立扫描：向本机各子网发 UDP :18631 定向广播，在线 agent 直接回包（1 包扫全网）。
/// 广播与 mDNS 浏览并发跑，总耗时取两者最大（约 2s）；子网走 5 分钟缓存，不再每次起 powershell。
/// 不依赖任何 agent 中转；跨网段节点用选择页“添加节点”手动补。
#[tauri::command]
async fn scan_online() -> Result<Value, String> {
    let t0 = std::time::Instant::now();
    let (self_ips, subnets) = cached_self_net().await;
    eprintln!("[scan_online] self_net ready: {}ms", t0.elapsed().as_millis());
    if subnets.is_empty() && self_ips.is_empty() {
        return Err("未找到本机局域网地址，无法扫描".into());
    }
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .build()
        .map_err(|e| e.to_string())?;
    // 广播收包 + mDNS 浏览并发跑，总耗时取两者最大（约 2s）
    let (mut out, mdns_found): (Vec<Value>, Vec<Value>) = tokio::join!(
        broadcast_collect(&subnets, &self_ips),
        async { tokio::task::spawn_blocking(mdns_collect).await.unwrap_or_default() }
    );
    eprintln!("[scan_online] broadcast+mdns done: {}ms", t0.elapsed().as_millis());
    // 条目端口：out 里 ip 可能是 "host" 或 "host:port"（本机 IPv4，无歧义）
    let entry_port = |ip: &str| -> u16 {
        match ip.rsplit_once(':') {
            Some((_, p)) => p.parse::<u16>().unwrap_or(18630),
            None => 18630,
        }
    };
    // （广播/mDNS 结果已在上面并发收齐，直接合并去重）
    // （mDNS 结果来自上面的并发收集，直接合并）
    for b in mdns_found {
        let rip = b.get("rip").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let rport = b.get("rport").and_then(|x| x.as_u64()).unwrap_or(18630) as u16;
        let rfp = b.get("fp").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let ip = if rport == 18630 { rip.clone() } else { format!("{}:{}", rip, rport) };
        // 与广播结果按 (fp,port) 去重：同一 agent 经 mDNS 解析出多网卡地址只留一条
        let dup = out.iter().any(|x| {
            let xp = entry_port(x.get("ip").and_then(|y| y.as_str()).unwrap_or(""));
            if xp != rport {
                return false;
            }
            let xfp = x.get("fp").and_then(|y| y.as_str()).unwrap_or("");
            (!rfp.is_empty() && xfp == rfp)
                || x.get("ip").and_then(|y| y.as_str()) == Some(ip.as_str())
        });
        if rip.is_empty() || dup {
            continue; // 广播已回的不重复推
        }
        out.push(serde_json::json!({
            "ip": ip,
            "fp": rfp,
            "clusterName": b.get("clusterName").and_then(|x| x.as_str()).unwrap_or(""),
            "hasPassword": b.get("hasPassword").and_then(|x| x.as_bool()).unwrap_or(false),
            "phase": b.get("phase").and_then(|x| x.as_str()).unwrap_or(""),
            "nodeCount": b.get("nodeCount").and_then(|x| x.as_u64()).unwrap_or(0),
            "factory": b.get("factory").and_then(|x| x.as_bool()).unwrap_or(false),
            "isSelf": self_ips.iter().any(|s| s == &rip),
        }));
    }
    // 本机各 agent（可能非默认端口多开）：并发直连 status 确认在线后再列入；单请求 800ms 封顶，本阶段最多约 1s。
    // 同端口已有本机条目 / 同 ip 已有条目不再重复推（与原串行逻辑一致，只是先并发收齐再合并）
    {
        let mut set = tokio::task::JoinSet::new();
        for sip in &self_ips {
            for port in [18630u16, 18632, 18634, 18640, 18642] {
                let (sip_c, client_c) = (sip.clone(), client.clone());
                set.spawn(async move {
                    let v: Value = match tokio::time::timeout(
                        std::time::Duration::from_millis(800),
                        client_c
                            .post(format!("http://{}:{}/rpc", sip_c, port))
                            .json(&serde_json::json!({ "method": "cluster.status", "params": {} }))
                            .send(),
                    )
                    .await
                    {
                        Ok(Ok(r)) => match r.json().await {
                            Ok(v) => v,
                            Err(_) => return None,
                        },
                        _ => return None, // 超时/拒连都视为该端口无 agent
                    };
                    if v.get("error").is_some() {
                        return None;
                    }
                    let ip = if port == 18630 { sip_c.clone() } else { format!("{}:{}", sip_c, port) };
                    Some(serde_json::json!({
                        "ip": ip,
                        "fp": v.get("fp").and_then(|x| x.as_str()).unwrap_or(""),
                        "clusterName": v.get("clusterName").and_then(|x| x.as_str()).unwrap_or(""),
                        "hasPassword": v.get("hasPassword").and_then(|x| x.as_bool()).unwrap_or(false),
                        "phase": v.get("phase").and_then(|x| x.as_str()).unwrap_or(""),
                        "nodeCount": v.get("nodes").and_then(|x| x.as_array()).map(|a| a.len()).unwrap_or(0),
                        "factory": v.get("factory").and_then(|x| x.as_bool()).unwrap_or(false),
                        "isSelf": true,
                    }))
                });
            }
        }
        while let Some(r) = set.join_next().await {
            if let Ok(Some(b)) = r {
                let ip = b.get("ip").and_then(|x| x.as_str()).unwrap_or("");
                let port = entry_port(ip);
                let dup = out.iter().any(|x| {
                    let x_ip = x.get("ip").and_then(|y| y.as_str()).unwrap_or("");
                    (x.get("isSelf").and_then(|y| y.as_bool()).unwrap_or(false)
                        && entry_port(x_ip) == port)
                        || x_ip == ip
                });
                if !dup {
                    out.push(b);
                }
            }
        }
    }
    eprintln!("[scan_online] localhost done: {}ms total", t0.elapsed().as_millis());
    // 本机优先排前面
    out.sort_by_key(|b| {
        if b.get("isSelf").and_then(|x| x.as_bool()).unwrap_or(false) {
            0
        } else {
            1
        }
    });
    Ok(Value::Array(out))
}

pub fn run() {
    tauri::Builder::default()
        .manage(AgentTarget(Mutex::new(String::new())))
        .invoke_handler(tauri::generate_handler![rpc, set_agent_target, scan_online, update_console, window_minimize, window_close])
        .run(tauri::generate_context!())
        .expect("tauri run failed");
}
