mod security;
mod sys;

use serde_json::Value;
use std::sync::Mutex;
use tauri::Manager;

fn rpc_error_message(v: &Value) -> Option<String> {
    let obj = v.as_object()?;
    if obj.len() != 1 { return None; }
    obj.get("error").and_then(|e| e.as_str()).map(|s| s.to_string())
}

#[cfg(test)]
mod rpc_tests {
    use super::*;
    #[test]
    fn only_single_error_field_is_rpc_error() {
        assert_eq!(rpc_error_message(&serde_json::json!({"error":"未授权"})), Some("未授权".into()));
        assert_eq!(rpc_error_message(&serde_json::json!({
            "current": "0.1.10", "phase": "downloading", "received": 15, "total": 15, "file": "x", "error": ""
        })), None);
        assert_eq!(rpc_error_message(&serde_json::json!({"current":"0.1.10","error":"upload failed"})), None);
    }
    #[test]
    fn parse_target_rejects_port_zero_and_trailing_dot() {
        assert!(parse_target("host:0").is_err());
        assert!(parse_target("host.:18630").is_ok());
        assert!(parse_target("host:18630").is_ok());
    }

    #[test]
    fn proxy_modes_support_http_proxy_and_https_prefix() {
        assert!(update_http_client(Some("http://127.0.0.1:7897"), Some("http"), 5).is_ok());
        assert!(update_http_client(Some("https://127.0.0.1:7897"), Some("http"), 5).is_ok());
        assert!(update_http_client(Some("ftp://127.0.0.1"), Some("http"), 5).is_err());
        assert_eq!(proxied_url("https://g/x", "https://p/").unwrap(), "https://p/https://g/x");
        assert!(proxied_url("https://g/x", "http://p/").is_err());
        assert!(proxied_url("http://g/x", "https://p/").is_err());
    }
}

// 当前管理的 agent 目标（控制台入口选定后切换；控制端与 agent 独立部署，启动时无默认目标）
struct AgentTarget(Mutex<String>);
// 当前集群 RPC token（cluster.auth 成功后写入，随所有 RPC 以 Bearer 发送）
struct AgentToken(Mutex<String>);
// 控制端 TLS pin 状态：pending 只在用户认证成功后提交
struct ConsolePins(std::sync::Arc<Mutex<security::ConsolePinState>>);

fn target_of(app: &tauri::AppHandle) -> Option<String> {
    app.state::<AgentTarget>().0.lock().ok().map(|t| t.clone()).filter(|t| !t.is_empty())
}

/// 解析用户输入的 host[:port]，缺省 18630；与 agent 端 parse_host_port 口径一致
fn parse_target(raw: &str) -> Result<(String, u16), String> {
    let t = raw.trim().trim_end_matches('.').to_string();
    if t.is_empty() || t.len() > 253 {
        return Err("目标地址为空或过长".into());
    }
    if !t.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == ':' || c == '-' || c == '_') {
        return Err("目标地址非法".into());
    }
    let (host, port) = match t.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() && !p.is_empty() => {
            let port: u16 = p.parse().map_err(|_| "端口非法".to_string())?;
            if port == 0 { return Err("端口非法".into()); }
            (h.to_string(), port)
        }
        _ => (t.clone(), 18630),
    };
    if host.is_empty() || !host.chars().next().map(|c| c.is_ascii_alphanumeric()).unwrap_or(false) {
        return Err("目标地址非法".into());
    }
    Ok((host, port))
}

#[tauri::command]
async fn set_agent_target(app: tauri::AppHandle, ip: String) -> Result<String, String> {
    // 仅允许 host[:port] 字符，防 SSRF 到 unix socket 之类；端口缺省 18630
    let (host, port) = parse_target(&ip)?;
    let url = format!("https://{}:{}/rpc", host, port);
    // 同集群多节点轮询/分发会频繁切换目标，不能在这里清 token；
    // 真正的集群切换在 quick_connect 中强制清理并重新认证。
    *app.state::<AgentTarget>().0.lock().map_err(|_| "state locked".to_string())? = url.clone();
    Ok(url)
}

/// 显式清除当前管理 token（会话恢复重新认证、退出/失败路径使用）。
#[tauri::command]
fn clear_agent_token(app: tauri::AppHandle) -> Result<(), String> {
    if let Ok(mut token) = app.state::<AgentToken>().0.lock() { token.clear(); }
    Ok(())
}

#[tauri::command]
async fn rpc(app: tauri::AppHandle, method: String, params: Value, target: Option<String>) -> Result<Value, String> {    // 转发到当前选定的 agent（入口选集群后切换），控制台本身不存业务状态
    let url = if method == "cluster.probe" {
        // 探测目标由参数 ip 决定，直接向该地址发请求，不依赖当前选定/本地 agent
        let raw = params.get("ip").and_then(|v| v.as_str()).unwrap_or("");
        if raw.trim().is_empty() {
            return Err("缺少探测目标地址".into());
        }
        let (host, port) = parse_target(raw)?;
        format!("https://{}:{}/rpc", host, port)
    } else if let Some(t) = target.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
        let (host, port) = parse_target(t)?;
        format!("https://{}:{}/rpc", host, port)
    } else {
        match target_of(&app) {
            Some(u) => u,
            None => return Err("未选择管理目标，请先在选集群页添加节点并进入".into()),
        }
    };
    let token = app.state::<AgentToken>().0.lock().ok().map(|t| t.clone()).unwrap_or_default();
    let pin_state = app.state::<ConsolePins>().0.clone();
    // 普通 RPC 允许临时 pending（不落盘），避免已配置节点因 pin 键名/证书地址变化被全部判离线；
    // pending 只在 cluster.auth 成功后提交，失败或扫描不会污染信任表。
    let remove_host = if method == "cluster.removeNode" {
        params.get("ip").and_then(|x| x.as_str()).map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
    } else {
        None
    };
    let client = security::https_client_with_state(std::time::Duration::from_secs(30), pin_state, true)?;
    let mut req = client
        .post(url)
        .json(&serde_json::json!({ "method": method, "params": params }));
    if !token.is_empty() {
        req = req.header("Authorization", format!("Bearer {}", token));
    }
    let resp = req.send().await.map_err(|e| e.to_string())?;
    let v: Value = resp.json().await.map_err(|e| e.to_string())?;
    // 仅单字段 {"error": "..."} 才是 RPC 错误包；业务结果（如 app.update.status）自身也可能含 error 字段
    if let Some(err) = rpc_error_message(&v) {
        return Err(err);
    }
    // cluster.auth 成功后保存 token，供后续所有 RPC 使用
    if method == "cluster.auth" {
        let pin_state = app.state::<ConsolePins>().0.clone();
        if v.get("ok") == Some(&serde_json::json!(true)) {
            if let Ok(mut s) = pin_state.lock() { let _ = s.commit(); }
        } else if let Ok(mut s) = pin_state.lock() { s.discard(); }
    }
    if method == "cluster.auth" && v.get("ok") == Some(&serde_json::json!(true)) {
        if let Some(t) = v.get("token").and_then(|t| t.as_str()) {
            if let Ok(mut slot) = app.state::<AgentToken>().0.lock() {
                *slot = t.to_string();
            }
        }
    }
    // 已进入集群后刷新各节点 cluster.status 成功时，把该节点临时 TOFU pin 落盘；
    // 这样后续 VIP 漂移到任意已加入节点时，证书指纹都能在信任表中匹配。
    if method == "cluster.status" && !token.is_empty() {
        if let Ok(mut s) = app.state::<ConsolePins>().0.lock() {
            let _ = s.commit();
        }
    }
    if let Some(ip) = remove_host {
        let still_used = v
            .get("nodes")
            .and_then(|x| x.as_array())
            .map(|arr| arr.iter().any(|n| n.get("ip").and_then(|s| s.as_str()) == Some(ip.as_str())))
            .unwrap_or(false);
        if !still_used {
            if let Ok(mut s) = app.state::<ConsolePins>().0.lock() {
                if let Err(e) = s.remove_host(&ip) {
                    eprintln!("[console] 清理节点 {} 的 TLS pin 失败: {}", ip, e);
                }
            }
        }
    }
    Ok(v)
}

/// 快速连接：原子完成“切换目标 + 认证 + 保存 token”，避免前端多次 invoke 时 token 串号。
#[tauri::command]
async fn quick_connect(app: tauri::AppHandle, target: String, password: String) -> Result<Value, String> {
    let (host, port) = parse_target(&target)?;
    let url = format!("https://{}:{}/rpc", host, port);

    // 进入/切换集群：先清掉旧集群 token，认证成功再写入新 token。
    let target_state = app.state::<AgentTarget>();
    {
        let mut t = target_state.0.lock().map_err(|_| "state locked".to_string())?;
        if let Ok(mut token) = app.state::<AgentToken>().0.lock() { token.clear(); }
        *t = url.clone();
    }

    let pin_state = app.state::<ConsolePins>().0.clone();
    let client = security::https_client_with_state(std::time::Duration::from_secs(10), pin_state.clone(), true)?;
    let resp = client
        .post(&url)
        .json(&serde_json::json!({ "method": "cluster.auth", "params": { "password": password } }))
        .send()
        .await
        .map_err(|e| format!("连接 agent 失败：{}", e))?;
    let v: Value = resp.json().await.map_err(|e| format!("读取认证结果失败：{}", e))?;
    if let Some(err) = rpc_error_message(&v) {
        if let Ok(mut s) = pin_state.lock() { s.discard(); }
        return Err(err);
    }
    if v.get("ok") != Some(&serde_json::json!(true)) {
        if let Ok(mut s) = pin_state.lock() { s.discard(); }
        return Err("agent 认证失败".into());
    }
    { let mut s = pin_state.lock().map_err(|_| "state locked".to_string())?; s.commit()?; }
    if let Some(token) = v.get("token").and_then(|x| x.as_str()) {
        let token_state = app.state::<AgentToken>();
        let mut slot = token_state.0.lock().map_err(|_| "state locked".to_string())?;
        *slot = token.to_string();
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

fn b64_encode_bytes(input: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    let mut i = 0;
    while i + 2 < input.len() {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8) | (input[i + 2] as u32);
        out.push(T[(n >> 18) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(T[((n >> 6) & 63) as usize] as char);
        out.push(T[(n & 63) as usize] as char);
        i += 3;
    }
    let rem = input.len() - i;
    if rem == 1 {
        let n = (input[i] as u32) << 16;
        out.push(T[(n >> 18) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push('='); out.push('=');
    } else if rem == 2 {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8);
        out.push(T[(n >> 18) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(T[((n >> 6) & 63) as usize] as char);
        out.push('=');
    }
    out
}

fn update_cache_dir() -> std::path::PathBuf {
    std::env::temp_dir().join("mssqlha-console-update-cache")
}

fn update_http_client(proxy: Option<&str>, proxy_type: Option<&str>, timeout_secs: u64) -> Result<reqwest::Client, String> {
    let p = proxy.unwrap_or("").trim();
    let is_http = proxy_type.unwrap_or("prefix").eq_ignore_ascii_case("http");
    let mut b = reqwest::Client::builder().timeout(std::time::Duration::from_secs(timeout_secs));
    if is_http && !p.is_empty() {
        if p.len() > 512 || p.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err("HTTP 代理地址非法：不能包含空白或控制字符".into());
        }
        let addr = if p.contains("://") { p.to_string() } else { format!("http://{}", p) };
        let lower = addr.to_ascii_lowercase();
        if !(lower.starts_with("http://") || lower.starts_with("https://")) {
            return Err("HTTP 代理仅支持 http:// 或 https:// 地址".into());
        }
        b = b.proxy(reqwest::Proxy::all(&addr).map_err(|e| format!("HTTP 代理地址非法：{e}"))?);
    }
    b.build().map_err(|e| e.to_string())
}

const UPDATE_LATEST_URL: &str = "https://github.com/ifeng369/mssql-ha/releases/latest/download/latest.json";

fn compare_versions(a: &str, b: &str) -> std::cmp::Ordering {
    let norm = |s: &str| {
        s.trim()
            .trim_start_matches(['v', 'V'])
            .split('.')
            .map(|p| p.chars().take_while(|c| c.is_ascii_digit()).collect::<String>())
            .map(|p| p.parse::<u64>().unwrap_or(0))
            .collect::<Vec<_>>()
    };
    let (mut x, mut y) = (norm(a), norm(b));
    let n = x.len().max(y.len()).max(1);
    x.resize(n, 0);
    y.resize(n, 0);
    x.cmp(&y)
}

fn latest_version_of(v: &Value) -> String {
    v.get("version")
        .or_else(|| v.get("tag_name"))
        .or_else(|| v.get("tag"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .trim_start_matches(['v', 'V'])
        .to_string()
}

fn proxied_url(url: &str, proxy: &str) -> Result<String, String> {
    if proxy.is_empty() { return Ok(url.to_string()); }
    if proxy.len() > 512 || proxy.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("代理加速地址非法：不能包含空白或控制字符".into());
    }
    if !url.starts_with("https://") {
        return Err("代理加速仅支持 https 目标地址".into());
    }
    let p = proxy.trim();
    if !p.to_ascii_lowercase().starts_with("https://") {
        return Err("代理加速地址仅支持 https://".into());
    }
    if p.contains("{url}") {
        return Ok(p.replace("{url}", url));
    }
    let base = p.trim_end_matches('/');
    if base == "https:" || base.ends_with("://") {
        return Err("代理加速地址缺少主机".into());
    }
    Ok(format!("{}/{}", base, url))
}

fn normalize_asset(v: Option<&Value>) -> Value {
    let Some(asset) = v else { return Value::Null; };
    let mut a = asset.clone();
    if let Some(obj) = a.as_object_mut() {
        let has_name = obj.get("name").and_then(|x| x.as_str()).map(|s| !s.trim().is_empty()).unwrap_or(false);
        if !has_name {
            if let Some(file) = obj.get("file").and_then(|x| x.as_str()).map(|s| s.trim()).filter(|s| !s.is_empty()) {
                obj.insert("name".into(), Value::String(file.to_string()));
            }
        }
        if !obj.get("size").map(|x| x.is_number()).unwrap_or(false) {
            obj.insert("size".into(), serde_json::json!(0));
        }
    }
    a
}

fn proxy_asset(v: Option<&Value>, proxy: &str) -> Result<Value, String> {
    let mut a = normalize_asset(v);
    if proxy.trim().is_empty() || a.is_null() { return Ok(a); }
    if let Some(url) = a.get("url").and_then(|x| x.as_str()) {
        let rewritten = proxied_url(url, proxy)?;
        if let Some(obj) = a.as_object_mut() {
            obj.insert("url".into(), Value::String(rewritten));
        }
    }
    Ok(a)
}

fn build_check_manifest(v: &Value, current: &str, proxy: &str, proxy_type: &str) -> Result<Value, String> {
    let url_proxy = if proxy_type.eq_ignore_ascii_case("http") { "" } else { proxy };
    let latest = latest_version_of(v);
    if latest.is_empty() {
        return Err("更新清单缺少版本号".into());
    }
    let notes = v
        .get("notes")
        .or_else(|| v.get("body"))
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .chars()
        .take(2000)
        .collect::<String>();
    let mut agent = proxy_asset(v.get("agent"), url_proxy)?;
    let mut updater = proxy_asset(v.get("updater"), url_proxy)?;
    let console = proxy_asset(v.get("console"), url_proxy)?;
    let mut agents = serde_json::Map::new();
    if let Some(map) = v.get("agents").and_then(|x| x.as_object()) {
        for platform in ["windows", "linux"] {
            let Some(entry) = map.get(platform) else { continue; };
            let pa = proxy_asset(entry.get("agent"), url_proxy)?;
            let pu = proxy_asset(entry.get("updater"), url_proxy)?;
            agents.insert(platform.into(), serde_json::json!({ "agent": pa, "updater": pu }));
        }
    }
    if agents.is_empty() && !agent.is_null() {
        agents.insert("windows".into(), serde_json::json!({ "agent": agent, "updater": updater }));
    }
    if agent.is_null() {
        if let Some(win) = agents.get("windows") {
            agent = win.get("agent").cloned().unwrap_or(Value::Null);
            updater = win.get("updater").cloned().unwrap_or(Value::Null);
        }
    }
    Ok(serde_json::json!({
        "current": current,
        "latest": latest,
        "hasUpdate": compare_versions(&latest, current) == std::cmp::Ordering::Greater,
        "notes": notes,
        "agent": agent,
        "updater": updater,
        "console": console,
        "agents": Value::Object(agents),
    }))
}

/// 检查更新在网络上是控制端本机行为：HTTP 代理地址（如 127.0.0.1:7897）相对控制端本机生效，不依赖远端 agent。
async fn check_update_impl(proxy: &str, proxy_type: &str) -> Result<Value, String> {
    let is_http = proxy_type.eq_ignore_ascii_case("http");
    let url = if is_http { UPDATE_LATEST_URL.to_string() } else { proxied_url(UPDATE_LATEST_URL, proxy)? };
    let client = update_http_client(Some(proxy), Some(proxy_type), 20)?;
    let resp = client
        .get(&url)
        .header("User-Agent", "MssqlHA-console")
        .header("Cache-Control", "no-cache")
        .send()
        .await
        .map_err(|e| format!("获取更新清单失败：{e}"))?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Err("远端仓库还没有发布版本".into());
    }
    let resp = resp.error_for_status().map_err(|e| format!("更新清单请求失败：{e}"))?;
    let body = resp.text().await.map_err(|e| format!("读取更新清单失败：{e}"))?;
    let v: Value = serde_json::from_str(&body).map_err(|e| format!("更新清单格式错误：{e}"))?;
    build_check_manifest(&v, env!("CARGO_PKG_VERSION"), proxy, proxy_type)
}

#[tauri::command]
async fn update_check(proxy: Option<String>, proxy_type: Option<String>) -> Result<Value, String> {
    let p = proxy.unwrap_or_default();
    let t = proxy_type.unwrap_or_else(|| "prefix".to_string());
    check_update_impl(p.trim(), t.trim()).await
}

/// 控制端联网下载更新包（Agent 不主动访问更新源），校验 SHA256 后缓存到控制端临时目录
fn require_sha256(s: &str) -> Result<String, String> {
    let t = s.trim();
    if t.len() != 64 || !t.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("缺少有效的 SHA256，拒绝更新".into());
    }
    Ok(t.to_ascii_lowercase())
}

fn hash_file_streaming(path: &std::path::Path) -> Result<(String, u64), String> {
    use std::io::Read;
    use sha2::{Digest, Sha256};
    let mut f = std::fs::File::open(path).map_err(|e| format!("打开更新包失败：{e}"))?;
    let size = f.metadata().map(|m| m.len()).unwrap_or(0);
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = f.read(&mut buf).map_err(|e| format!("读取更新包失败：{e}"))?;
        if n == 0 { break; }
        h.update(&buf[..n]);
    }
    Ok((format!("{:x}", h.finalize()), size))
}

#[tauri::command]
async fn update_fetch(url: String, name: String, sha256: String, proxy: Option<String>, proxy_type: Option<String>, signature: String) -> Result<Value, String> {
    let expect_sha = require_sha256(&sha256)?;
    if !url.starts_with("https://") { return Err("更新地址仅支持 https://".into()); }
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") || name.len() > 128 {
        return Err("更新包文件名非法".into());
    }
    let dir = update_cache_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建更新缓存目录失败：{e}"))?;
    let target = dir.join(&name);
    let client = update_http_client(proxy.as_deref(), proxy_type.as_deref(), 300)?;
    let resp = client.get(&url).header("User-Agent", "MssqlHA-console").send().await
        .map_err(|e| format!("下载更新包失败：{e}"))?;
    let mut resp = resp.error_for_status().map_err(|e| format!("下载更新包失败：{e}"))?;
    let mut file = tokio::fs::File::create(&target).await.map_err(|e| format!("创建更新包文件失败：{e}"))?;
    use tokio::io::AsyncWriteExt;
    loop {
        match resp.chunk().await.map_err(|e| format!("下载中断：{e}"))? {
            Some(c) => file.write_all(&c).await.map_err(|e| format!("写入更新包失败：{e}"))?,
            None => break,
        }
    }
    file.flush().await.ok();
    drop(file);
    let (digest, size) = hash_file_streaming(&target)?;
    if !digest.eq_ignore_ascii_case(&expect_sha) {
        let _ = std::fs::remove_file(&target);
        return Err("更新包 SHA256 校验失败".into());
    }
    match security::verify_signature(&target, &signature) {
        Ok(true) => {}
        _ => {
            let _ = std::fs::remove_file(&target);
            return Err("更新包 Ed25519 签名校验失败".into());
        }
    }
    Ok(serde_json::json!({ "file": target.to_string_lossy(), "name": name, "size": size, "sha256": digest }))
}

/// 读取控制端缓存更新包分片，供控制端向所有 Agent 被动分发
#[tauri::command]
fn update_read_local(file: String, offset: u64, len: u64) -> Result<Value, String> {
    use std::io::{Read, Seek, SeekFrom};
    let root = update_cache_dir().canonicalize().map_err(|e| format!("更新缓存目录不可用：{e}"))?;
    let path = std::path::PathBuf::from(&file).canonicalize().map_err(|e| format!("更新包不存在：{e}"))?;
    if !path.starts_with(&root) { return Err("非法更新包路径".into()); }
    let mut f = std::fs::File::open(&path).map_err(|e| e.to_string())?;
    let total = f.metadata().map(|m| m.len()).unwrap_or(0);
    f.seek(SeekFrom::Start(offset)).map_err(|e| e.to_string())?;
    if len == 0 || len > 2 * 1024 * 1024 { return Err("分片长度非法".into()); }
    let mut buf = vec![0u8; len as usize];
    let n = f.read(&mut buf).map_err(|e| e.to_string())?;
    buf.truncate(n);
    Ok(serde_json::json!({ "base64": b64_encode_bytes(&buf), "eof": offset + n as u64 >= total, "size": total }))
}

/// 管理端自更新：下载更新包 → 验 SHA → 脱离本进程拉起安装器 → 直接退出。
/// 控制端自更新 helper：旧进程退出后静默卸载旧版、静默安装新版并启动。
pub fn run_console_update_helper(args: &[String]) -> i32 {
    let get = |key: &str| -> String {
        args.iter().position(|a| a == key).and_then(|i| args.get(i + 1)).cloned().unwrap_or_default()
    };
    let log_path = std::path::PathBuf::from(get("--log"));
    let log = |msg: &str| {
        if let Some(p) = log_path.parent() { let _ = std::fs::create_dir_all(p); }
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&log_path) {
            let _ = writeln!(f, "{} {}", chrono_now(), msg);
        }
    };
    let wait_exit = |pid: u32, secs: u64| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
        while sys::pid_alive(pid) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    };
    let run_wait = |exe: &std::path::Path, a: &[&str], secs: u64| -> Result<i32, String> {
        let mut child = std::process::Command::new(exe)
            .args(a)
            .spawn()
            .map_err(|e| format!("启动 {} 失败：{e}", exe.display()))?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
        loop {
            match child.try_wait() {
                Ok(Some(st)) => return Ok(st.code().unwrap_or(-1)),
                Ok(None) if std::time::Instant::now() >= deadline => {
                    let _ = child.kill();
                    return Err(format!("{} 执行超时", exe.display()));
                }
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(200)),
                Err(e) => return Err(format!("等待 {} 失败：{e}", exe.display())),
            }
        }
    };

    let old_pid: u32 = get("--pid").parse().unwrap_or(0);
    let installer = std::path::PathBuf::from(get("--installer"));
    let mut launch = std::path::PathBuf::from(get("--launch"));
    log(&format!("helper 启动：等待旧进程 {old_pid} 退出，安装包 {}", installer.display()));
    if old_pid != 0 {
        wait_exit(old_pid, 30);
        if sys::pid_alive(old_pid) {
            log("旧进程未能在 30 秒内退出，中止更新");
            return 1;
        }
    }
    let install_dir = launch.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    let uninstaller = install_dir.join("uninstall.exe");
    if uninstaller.is_file() {
        log("静默卸载旧控制端");
        match run_wait(&uninstaller, &["/S"], 60) {
            Ok(code) => log(&format!("卸载程序退出码 {code}")),
            Err(e) => log(&format!("卸载警告：{e}")),
        }
        // NSIS 卸载器可能自复制到临时目录后父进程先退出，等待旧程序与卸载器文件被移除
        let wait_until = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while std::time::Instant::now() < wait_until && (launch.exists() || uninstaller.exists()) {
            std::thread::sleep(std::time::Duration::from_millis(300));
        }
    } else {
        log("未找到旧卸载程序，跳过卸载");
    }
    let installer_for_log = installer.display().to_string();
    log(&format!("静默安装新控制端：{installer_for_log}"));
    match run_wait(&installer, &["/S"], 180) {
        Ok(code) => log(&format!("安装程序退出码 {code}")),
        Err(e) => {
            log(&format!("安装失败：{e}"));
            return 1;
        }
    }
    if !launch.is_file() {
        if let Some(local) = dirs_local_appdata() {
            let canonical = local.join("MssqlHA_Console").join("mssqlha-console.exe");
            if canonical.is_file() { launch = canonical; }
        }
    }
    if !launch.is_file() {
        log(&format!("安装后未找到控制端程序：{}", launch.display()));
        return 1;
    }
    log(&format!("启动新控制端：{}", launch.display()));
    match sys::spawn_detached(&launch, &[]) {
        Ok(()) => { log("更新完成"); 0 }
        Err(e) => { log(&format!("启动失败：{e}")); 1 }
    }
}

fn chrono_now() -> String {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    format!("{}.{:03}", d.as_secs(), d.subsec_millis())
}

fn dirs_local_appdata() -> Option<std::path::PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from)
}

/// 不用 PS 等待脚本：安装器是独立进程，本进程退出后它才接管，不存在“自己替换自己”的竞态，也不怕 AV/执行策略拦截。
/// 发布资产建议用安装器（.exe）；若资产本身就是绿色版主程序，拉起后即以新版本运行。
#[tauri::command]
async fn update_console(url: String, sha256: String, name: String, proxy: Option<String>, proxy_type: Option<String>, signature: String) -> Result<String, String> {
    let expect_sha = require_sha256(&sha256)?;
    if !url.starts_with("https://") {
        return Err("更新地址仅支持 https://".into());
    }
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") || name.len() > 128 {
        return Err("文件名非法".into());
    }
    let dir = std::env::temp_dir().join("mssqlha-console-update");
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建更新目录失败：{e}"))?;
    let target = dir.join(&name);
    let client = update_http_client(proxy.as_deref(), proxy_type.as_deref(), 60)?;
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
    let (digest, _) = hash_file_streaming(&target)?;
    if !digest.eq_ignore_ascii_case(&expect_sha) {
        let _ = std::fs::remove_file(&target);
        return Err("控制端更新包 SHA256 校验失败".into());
    }
    match security::verify_signature(&target, &signature) {
        Ok(true) => {}
        _ => {
            let _ = std::fs::remove_file(&target);
            return Err("控制端更新包 Ed25519 签名校验失败".into());
        }
    }
    #[cfg(windows)]
    {
        let current = std::env::current_exe().map_err(|e| format!("定位当前控制端失败：{e}"))?;
        let helper = dir.join("mssqlha-console-update-helper.exe");
        let _ = std::fs::remove_file(&helper);
        std::fs::copy(&current, &helper).map_err(|e| format!("创建更新 helper 失败：{e}"))?;
        let args: Vec<String> = vec![
            "--console-update-helper".into(),
            "--pid".into(), std::process::id().to_string(),
            "--installer".into(), target.to_string_lossy().to_string(),
            "--launch".into(), current.to_string_lossy().to_string(),
            "--log".into(), dir.join("helper.log").to_string_lossy().to_string(),
        ];
        sys::spawn_detached(&helper, &args)?;
    }
    #[cfg(not(windows))]
    sys::spawn_detached(&target, &[])?;
    std::process::exit(0);
}

/// 本机各网卡 IPv4（回环/链路本地除外）；Win32 GetAdaptersAddresses / Linux getifaddrs
fn local_ipv4s() -> Vec<String> {
    let mut ips: Vec<String> = sys::local_ipv4s_with_prefix().into_iter().map(|(ip, _)| ip.to_string()).collect();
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

/// 本机各子网（IP + 前缀长），供 UDP 定向广播用
fn local_subnets(known_ips: &[String]) -> Vec<(std::net::Ipv4Addr, u8)> {
    use std::net::Ipv4Addr;
    let mut out: Vec<(Ipv4Addr, u8)> = sys::local_ipv4s_with_prefix();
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
    magic: &[u8],
) -> Vec<Value> {
    use std::net::Ipv4Addr;
    let mut out: Vec<Value> = Vec::new();
    let Ok(sock) = tokio::net::UdpSocket::bind("0.0.0.0:0").await else { return out };
    if sock.set_broadcast(true).is_err() {
        return out;
    }
    for (ip, plen) in subnets {
        let bcast = directed_broadcast(*ip, *plen);
        let _ = sock.send_to(magic, (bcast, 18631u16)).await;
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
                // 发现载荷为 AES-GCM 加密（明文 JSON 只在 agent 内存里构造）
                let d = match v.get("enc").and_then(|x| x.as_str()).and_then(security::discover_decrypt) {
                    Some(d) => d,
                    None => continue,
                };
                let rip = d.get("ip").and_then(|x| x.as_str()).unwrap_or("").to_string();
                let rport = d.get("port").and_then(|x| x.as_u64()).unwrap_or(18630) as u16;
                let rfp = d.get("fp").and_then(|x| x.as_str()).unwrap_or("").to_string();
                // 同一 agent 经多网卡/多子网广播会回多包：按 (fp,port) 去重，无 fp 才回落 (ip,port)
                let dkey = if rfp.is_empty() { format!("ip:{}", rip) } else { format!("fp:{}", rfp) };
                if rip.is_empty() || rip.parse::<Ipv4Addr>().is_err() || !seen.insert((dkey, rport)) {
                    continue;
                }
                let ip = if rport == 18630 { rip.clone() } else { format!("{}:{}", rip, rport) };
                out.push(serde_json::json!({
                    "ip": ip,
                    "fp": rfp,
                    "clusterId": d.get("clusterId").and_then(|x| x.as_str()).unwrap_or(""),
                    "clusterName": d.get("clusterName").and_then(|x| x.as_str()).unwrap_or(""),
                    "vip": d.get("vip").and_then(|x| x.as_str()).unwrap_or(""),
                    "vipRo": d.get("vipRo").and_then(|x| x.as_str()).unwrap_or(""),
                    "identity": d.get("identity").and_then(|x| x.as_str()).unwrap_or("node"),
                    "agentPort": d.get("agentPort").and_then(|x| x.as_u64()).unwrap_or(rport as u64),
                    "instances": d.get("instances").cloned().unwrap_or(serde_json::json!([])),
                    "hasPassword": d.get("hasPassword").and_then(|x| x.as_bool()).unwrap_or(false),
                    "phase": d.get("phase").and_then(|x| x.as_str()).unwrap_or(""),
                    "nodeCount": d.get("nodeCount").and_then(|x| x.as_u64()).unwrap_or(0),
                    "factory": d.get("factory").and_then(|x| x.as_bool()).unwrap_or(false),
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
                let d = security::discover_decrypt(g("e")).unwrap_or(serde_json::json!({}));
                v.push(serde_json::json!({
                    "rip": rip,
                    "rport": info.get_port(),
                    "fp": d.get("fp").and_then(|x| x.as_str()).unwrap_or(""),
                    "clusterName": d.get("cn").and_then(|x| x.as_str()).unwrap_or(""),
                    "hasPassword": d.get("pw") == Some(&serde_json::json!("1")),
                    "phase": d.get("ph").and_then(|x| x.as_str()).unwrap_or(""),
                    "nodeCount": d.get("nn").and_then(|x| x.as_u64()).unwrap_or(0),
                    "factory": d.get("fac") == Some(&serde_json::json!("1")),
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
fn brief_from_summary(d: &Value, rport: u16, self_ips: &[String], self_hint: bool) -> Option<Value> {
    let rip = d.get("ip").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
    if rip.is_empty() || rip.parse::<std::net::Ipv4Addr>().is_err() { return None; }
    let ip = if rport == 18630 { rip.clone() } else { format!("{}:{}", rip, rport) };
    Some(serde_json::json!({
        "ip": ip,
        "fp": d.get("fp").and_then(|x| x.as_str()).unwrap_or(""),
        "clusterId": d.get("clusterId").and_then(|x| x.as_str()).unwrap_or(""),
        "clusterName": d.get("clusterName").and_then(|x| x.as_str()).unwrap_or(""),
        "vip": d.get("vip").and_then(|x| x.as_str()).unwrap_or(""),
        "vipRo": d.get("vipRo").and_then(|x| x.as_str()).unwrap_or(""),
        "identity": d.get("identity").and_then(|x| x.as_str()).unwrap_or("node"),
        "agentPort": d.get("agentPort").and_then(|x| x.as_u64()).unwrap_or(rport as u64),
        "instances": d.get("instances").cloned().unwrap_or_else(|| serde_json::json!([])),
        "hasPassword": d.get("hasPassword").and_then(|x| x.as_bool()).unwrap_or(false),
        "phase": d.get("phase").and_then(|x| x.as_str()).unwrap_or(""),
        "nodeCount": d.get("nodeCount").and_then(|x| x.as_u64()).unwrap_or(0),
        "factory": d.get("factory").and_then(|x| x.as_bool()).unwrap_or(false),
        "isSelf": self_hint || self_ips.iter().any(|s| s == &rip),
    }))
}

async fn tcp_discovery_collect(self_ips: &[String], kind: &str, cluster_id: &str) -> Vec<Value> {
    let Ok(client) = security::https_client(std::time::Duration::from_millis(1200)) else { return Vec::new(); };
    let mut hosts: Vec<String> = vec!["127.0.0.1".into()];
    for ip in self_ips {
        if !hosts.iter().any(|h| h == ip) { hosts.push(ip.clone()); }
    }
    let mut set = tokio::task::JoinSet::new();
    for host in hosts {
        for port in [18630u16, 18632, 18634, 18640, 18642] {
            let (client_c, kind_c, cid_c, host_c, self_c) = (
                client.clone(), kind.to_string(), cluster_id.trim().to_string(),
                host.clone(), self_ips.to_vec(),
            );
            let hint = host == "127.0.0.1";
            set.spawn(async move {
                let resp = client_c
                    .post(format!("https://{}:{}/rpc", host_c, port))
                    .json(&serde_json::json!({
                        "method": "cluster.discovery",
                        "params": { "kind": kind_c, "clusterId": cid_c }
                    }))
                    .send().await.ok()?;
                let v: Value = resp.json().await.ok()?;
                if v.get("error").is_some() { return None; }
                let rport = v.get("agentPort").and_then(|x| x.as_u64()).unwrap_or(port as u64) as u16;
                brief_from_summary(&v, rport, &self_c, hint)
            });
        }
    }
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    while let Some(r) = set.join_next().await {
        if let Ok(Some(b)) = r {
            let rip = b.get("ip").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let rport = b.get("agentPort").and_then(|x| x.as_u64()).unwrap_or(18630) as u16;
            let fp = b.get("fp").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let key = if fp.is_empty() { format!("ip:{}", rip) } else { format!("fp:{}", fp) };
            if seen.insert((key, rport)) { out.push(b); }
        }
    }
    out
}

#[tauri::command]
async fn scan_online() -> Result<Value, String> {
    let t0 = std::time::Instant::now();
    let (self_ips, subnets) = cached_self_net().await;
    eprintln!("[scan_online] self_net ready: {}ms", t0.elapsed().as_millis());
    if subnets.is_empty() && self_ips.is_empty() {
        return Err("未找到本机局域网地址，无法扫描".into());
    }
    // 广播收包 + mDNS 浏览并发跑，总耗时取两者最大（约 2s）
    let (mut out, mdns_found): (Vec<Value>, Vec<Value>) = tokio::join!(
        broadcast_collect(&subnets, &self_ips, b"MSSQLHA_DISCOVER/1 scan"),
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
    // 本机 agent（含容器化/loopback）：HTTPS 发现回退，UDP 广播被 NAT 阻断时仍可发现。
    {
        let found = tcp_discovery_collect(&self_ips, "join", "").await;
        for b in found {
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

/// 控制端独立扫描局域网内已有集群（不依赖本机 agent）：发 CLUSTER 广播，已入集群节点应答
#[tauri::command]
async fn scan_clusters() -> Result<Value, String> {
    let (self_ips, subnets) = cached_self_net().await;
    if subnets.is_empty() && self_ips.is_empty() {
        return Err("未找到本机局域网地址，无法扫描".into());
    }
    let mut out = if subnets.is_empty() { Vec::new() } else {
        broadcast_collect(&subnets, &self_ips, b"MSSQLHA_CLUSTER/1 scan").await
    };
    for b in tcp_discovery_collect(&self_ips, "cluster", "").await {
        let dup = out.iter().any(|x| {
            x.get("ip") == b.get("ip") && x.get("agentPort") == b.get("agentPort")
        });
        if !dup { out.push(b); }
    }
    // 发现包只带节点真实 IP，VIP 不在其中：按节点上报的 vip 合成「集群 VIP」条目，便于登录页直连 VIP
    let mut vip_briefs: Vec<Value> = Vec::new();
    for b in out.iter() {
        let vip = b.get("vip").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        if vip.is_empty() { continue; }
        if vip_briefs.iter().any(|x| x.get("ip").and_then(|v| v.as_str()) == Some(vip.as_str())) { continue; }
        let mut nb = b.clone();
        nb["identity"] = Value::String("cluster_vip".into());
        nb["ip"] = Value::String(vip.clone());
        nb["vip"] = Value::String(vip.clone());
        nb["vipRw"] = Value::String(vip);
        nb["agentPort"] = serde_json::json!(18630);
        // VIP 是集群入口，不是某台节点，不能继承源节点的“本机”标记
        nb["isSelf"] = Value::Bool(false);
        vip_briefs.push(nb);
    }
    let mut all = out;
    all.extend(vip_briefs);
    Ok(Value::Array(all))
}

/// 当前集群发现未加入实例：带集群 ID 查询，仅同集群设备应答（其他集群不暴露）
#[tauri::command]
async fn scan_joinable(cluster_id: String) -> Result<Value, String> {
    let cid = cluster_id.trim().to_string();
    if cid.is_empty() { return Ok(Value::Array(vec![])); }
    let (self_ips, subnets) = cached_self_net().await;
    let mut out = if subnets.is_empty() { Vec::new() } else {
        let magic = format!("MSSQLHA_JOINABLE/1 {}", cid);
        broadcast_collect(&subnets, &self_ips, magic.as_bytes()).await
    };
    for b in tcp_discovery_collect(&self_ips, "joinable", &cid).await {
        let dup = out.iter().any(|x| {
            x.get("ip") == b.get("ip") && x.get("agentPort") == b.get("agentPort")
        });
        if !dup { out.push(b); }
    }
    Ok(Value::Array(out))
}

struct BackupDownload {
    file: std::fs::File,
    path: std::path::PathBuf,
    created: std::time::Instant,
}
struct BackupDownloads(Mutex<std::collections::HashMap<u64, BackupDownload>>);
static NEXT_DOWNLOAD_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn sanitize_download_name(name: &str) -> String {
    let base = std::path::Path::new(name).file_name().and_then(|s| s.to_str()).unwrap_or("");
    let cleaned: String = base.chars()
        .map(|c| if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') { '_' } else { c })
        .collect();
    let cleaned = cleaned.trim().trim_matches('.').to_string();
    if cleaned.is_empty() { "backup.bin".into() } else { cleaned.chars().take(160).collect() }
}

fn unique_download_path(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    let first = dir.join(name);
    if !first.exists() { return first; }
    let p = std::path::Path::new(name);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("backup");
    let ext = p.extension().and_then(|s| s.to_str());
    for i in 1..10_000u32 {
        let candidate = match ext {
            Some(e) => dir.join(format!("{}({}).{}", stem, i, e)),
            None => dir.join(format!("{}({})", stem, i)),
        };
        if !candidate.exists() { return candidate; }
    }
    dir.join(format!("{}_{}", stem, chrono_now().replace([':', ' ', '-'], "")))
}

#[tauri::command]
fn backup_save_start(app: tauri::AppHandle, state: tauri::State<BackupDownloads>, name: String) -> Result<Value, String> {
    let dir = app.path().download_dir().unwrap_or_else(|_| {
        std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))
            .map(|h| std::path::PathBuf::from(h).join("Downloads"))
            .unwrap_or_else(|| std::env::temp_dir())
    });
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建下载目录失败：{e}"))?;
    let path = unique_download_path(&dir, &sanitize_download_name(&name));
    let file = std::fs::File::create(&path).map_err(|e| format!("创建下载文件失败：{e}"))?;
    let id = NEXT_DOWNLOAD_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    state.0.lock().map_err(|_| "state locked".to_string())?.insert(id, BackupDownload { file, path: path.clone(), created: std::time::Instant::now() });
    Ok(serde_json::json!({ "id": id, "path": path.to_string_lossy() }))
}

#[tauri::command]
fn backup_save_chunk(state: tauri::State<BackupDownloads>, id: u64, base64: String) -> Result<(), String> {
    use base64::Engine as _;
    use std::io::Write;
    let bytes = base64::engine::general_purpose::STANDARD.decode(&base64).map_err(|e| format!("分片解码失败：{e}"))?;
    let mut map = state.0.lock().map_err(|_| "state locked".to_string())?;
    let entry = map.get_mut(&id).ok_or_else(|| "下载任务不存在".to_string())?;
    if entry.created.elapsed() > std::time::Duration::from_secs(3600) {
        let path = entry.path.clone();
        map.remove(&id);
        let _ = std::fs::remove_file(&path);
        return Err("下载任务已超时".into());
    }
    entry.file.write_all(&bytes).map_err(|e| format!("写入下载文件失败：{e}"))
}

#[tauri::command]
fn backup_save_finish(state: tauri::State<BackupDownloads>, id: u64, ok: bool) -> Result<String, String> {
    let Some(entry) = state.0.lock().map_err(|_| "state locked".to_string())?.remove(&id) else {
        return Err("下载任务不存在".into());
    };
    drop(entry.file);
    if !ok {
        let _ = std::fs::remove_file(&entry.path);
        return Err("下载已取消".into());
    }
    Ok(entry.path.to_string_lossy().to_string())
}

/// 页面异常/卸载时兜底清理所有未结束的下载任务，避免文件句柄与临时文件泄漏。
#[tauri::command]
fn backup_save_cancel_all(state: tauri::State<BackupDownloads>) -> Result<(), String> {
    let entries: Vec<_> = state.0.lock().map_err(|_| "state locked".to_string())?.drain().map(|(_, e)| e).collect();
    for e in entries {
        drop(e.file);
        let _ = std::fs::remove_file(&e.path);
    }
    Ok(())
}

pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.unminimize();
                let _ = w.show();
                let _ = w.set_focus();
            }
        }))
        .manage(AgentTarget(Mutex::new(String::new())))
        .manage(AgentToken(Mutex::new(String::new())))
        .manage(ConsolePins(std::sync::Arc::new(Mutex::new(security::ConsolePinState::load()))))
        .manage(BackupDownloads(Mutex::new(std::collections::HashMap::new())))
        .invoke_handler(tauri::generate_handler![rpc, set_agent_target, clear_agent_token, quick_connect, scan_online, scan_clusters, scan_joinable, update_check, update_console, update_fetch, update_read_local, backup_save_start, backup_save_chunk, backup_save_finish, backup_save_cancel_all, window_minimize, window_close])
        .run(tauri::generate_context!())
        .expect("tauri run failed");
}
