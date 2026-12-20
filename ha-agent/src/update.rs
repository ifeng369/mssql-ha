//! 自更新：latest.json 清单 → 比版本 → 下载验 SHA → 本机应用/控制台内网分发
//! 流程参考 frpclient 自更新（check/download/install 三段），裁掉镜像加速，保留 SHA 校验与 PS 替换重启。

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use crate::util::{decode_b64, sha256_file};
use std::cmp::Ordering;
use std::sync::Arc;

use crate::rpc::AppState;

pub const LATEST_URL: &str =
    "https://github.com/ifeng369/mssql-ha/releases/latest/download/latest.json";

/// 更新进度（控制台轮询 app.update.status 看，事件走运行日志）
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct UpdateProgress {
    pub phase: String, // idle/downloading/applying/done/error
    pub received: u64,
    pub total: u64,
    pub file: String,
    pub error: String,
}

/// "v0.2.0"/"0.2.0" → 按点分段数值比较
pub fn compare_versions(a: &str, b: &str) -> Ordering {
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

/// 代理加速：输入前缀（如 `https://ghproxy.net/`）会拼成 `<前缀>/<原URL>`；也支持 `{url}` 模板。
pub fn proxied_url(url: &str, proxy: &str) -> Result<String, String> {
    if proxy.is_empty() { return Ok(url.to_string()); }
    if proxy.len() > 512 || proxy.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("代理加速地址非法：不能包含空白或控制字符".into());
    }
    let p = proxy.trim();
    let p = if p.contains("://") { p.to_string() } else { format!("https://{}", p) };
    let lower = p.to_ascii_lowercase();
    if !lower.starts_with("https://") {
        return Err("代理加速地址仅支持 https://".into());
    }
    if p.contains("{url}") {
        if !url.starts_with("https://") {
            return Err("代理模板仅支持 https 目标地址".into());
        }
        return Ok(p.replace("{url}", url));
    }
    let base = p.trim_end_matches('/');
    if base == "https:" || base.ends_with("://") {
        return Err("代理加速地址缺少主机".into());
    }
    Ok(format!("{}/{}", base, url))
}

fn http_proxy_addr(proxy: &str) -> Result<Option<String>, String> {
    if proxy.is_empty() { return Ok(None); }
    if proxy.len() > 512 || proxy.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("HTTP 代理地址非法：不能包含空白或控制字符".into());
    }
    let p = proxy.trim();
    let p = if p.contains("://") { p.to_string() } else { format!("http://{}", p) };
    let lower = p.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return Err("HTTP 代理仅支持 http:// 或 https:// 地址".into());
    }
    if p.split_once("://").map(|x| x.1).unwrap_or("").is_empty() {
        return Err("HTTP 代理地址缺少主机".into());
    }
    Ok(Some(p))
}

fn latest_client(proxy: &str, proxy_type: &str) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20));
    if proxy_type.eq_ignore_ascii_case("http") {
        if let Some(p) = http_proxy_addr(proxy)? {
            let pxy = reqwest::Proxy::all(&p).map_err(|e| format!("HTTP 代理地址非法：{}", e))?;
            builder = builder.proxy(pxy);
        }
    }
    builder.build().map_err(|e| e.to_string())
}

async fn fetch_latest(proxy: &str, proxy_type: &str) -> Result<Value, String> {
    let use_http_proxy = proxy_type.eq_ignore_ascii_case("http");
    let url = if use_http_proxy { LATEST_URL.to_string() } else { proxied_url(LATEST_URL, proxy)? };
    let client = latest_client(proxy, proxy_type)?;
    let resp = client
        .get(&url)
        .header("User-Agent", "MssqlHA-agent")
        .header("Cache-Control", "no-cache")
        .send()
        .await
        .map_err(|e| format!("获取更新清单失败：{}", e))?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Err("远端仓库还没有发布版本".into());
    }
    let resp = resp.error_for_status().map_err(|e| format!("更新清单请求失败：{}", e))?;
    let body = resp.text().await.map_err(|e| format!("读取更新清单失败：{}", e))?;
    serde_json::from_str(&body).map_err(|e| format!("更新清单格式错误：{}", e))
}

/// 兼容旧版 latest.json 的 `file` 字段：补齐前端/RPC 需要的 `name` 与 `size`。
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
            obj.insert("size".into(), json!(0));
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
            agents.insert(platform.into(), json!({ "agent": pa, "updater": pu }));
        }
    }
    // 兼容仅有顶层 agent/updater 的旧清单（Windows）
    if agents.is_empty() && !agent.is_null() {
        agents.insert("windows".into(), json!({ "agent": agent, "updater": updater }));
    }
    if agent.is_null() {
        if let Some(win) = agents.get("windows") {
            agent = win.get("agent").cloned().unwrap_or(Value::Null);
            updater = win.get("updater").cloned().unwrap_or(Value::Null);
        }
    }
    Ok(json!({
        "current": current,
        "latest": latest,
        "hasUpdate": compare_versions(&latest, current) == Ordering::Greater,
        "notes": notes,
        "agent": agent,
        "updater": updater,
        "console": console,
        "agents": Value::Object(agents),
    }))
}

/// app.update.check：返回 {current, latest, hasUpdate, notes, agent, updater, console, agents}
pub async fn check_update(proxy: &str, proxy_type: &str) -> Result<Value, String> {
    let v = fetch_latest(proxy, proxy_type).await?;
    build_check_manifest(&v, env!("CARGO_PKG_VERSION"), proxy, proxy_type)
}

fn update_dir(st: &Arc<AppState>) -> std::path::PathBuf {
    let d = st.data_dir.join("updates");
    std::fs::create_dir_all(&d).ok();
    d
}

/// app.update.download：按清单 agent 节下载单个文件，验 SHA，进度进 update_prog + 运行日志
pub async fn download_pkg(st: &Arc<AppState>, url: &str, name: &str, sha: &str, size: u64, sig: &str) -> Result<Value, String> {
    {
        let mut p = st.update_prog.lock().await;
        *p = UpdateProgress { phase: "downloading".into(), total: size, ..Default::default() };
    }
    if !crate::util::valid_update_name(name) {
        return Err("更新包文件名非法".into());
    }
    if !url.starts_with("https://") {
        return Err("更新包下载地址仅支持 https://".into());
    }
    let target = update_dir(st).join(name);
    // 已有且 SHA 对得上就复用，不断网重复下
    if target.is_file() && !sha.trim().is_empty() {
        if sha256_file(&target).map(|d| d.eq_ignore_ascii_case(sha.trim())).unwrap_or(false) {
            let mut p = st.update_prog.lock().await;
            *p = UpdateProgress { phase: "done".into(), received: size, total: size, file: target.to_string_lossy().to_string(), ..Default::default() };
            st.push_log("info", "update", format!("更新包已存在且校验通过，直接复用 {}", name)).await;
            return Ok(json!({ "file": target.to_string_lossy(), "reused": true }));
        }
        let _ = std::fs::remove_file(&target);
    }
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(60))
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client
        .get(url)
        .header("User-Agent", "MssqlHA-agent")
        .header("Accept", "application/octet-stream")
        .send()
        .await
        .map_err(|e| format!("下载失败：{}", e))?;
    let resp = resp.error_for_status().map_err(|e| format!("下载失败：{}", e))?;
    let mut resp = resp;
    let total = resp.content_length().unwrap_or(size);
    let mut file = tokio::fs::File::create(&target).await.map_err(|e| format!("创建更新文件失败：{}", e))?;
    let mut hasher = Sha256::new();
    let mut received = 0u64;
    use tokio::io::AsyncWriteExt;
    loop {
        // chunk 按块取，避免 futures 依赖；none 表示流结束
        let chunk = resp.chunk().await.map_err(|e| format!("下载中断：{}", e))?;
        let done = chunk.is_none();
        if let Some(c) = chunk {
            file.write_all(&c).await.map_err(|e| format!("写入更新文件失败：{}", e))?;
            hasher.update(&c);
            received += c.len() as u64;
            let mut p = st.update_prog.lock().await;
            p.received = received;
            p.total = total;
        }
        if done {
            break;
        }
    }
    file.flush().await.ok();
    drop(file);
    let digest = format!("{:x}", hasher.finalize());
    if !sha.trim().is_empty() && !digest.eq_ignore_ascii_case(sha.trim()) {
        let _ = std::fs::remove_file(&target);
        let mut p = st.update_prog.lock().await;
        *p = UpdateProgress { phase: "error".into(), error: "更新包校验失败".into(), ..Default::default() };
        return Err("更新包 SHA256 校验失败，已删除".into());
    }
    // Ed25519 强制验签：空签名或校验失败一律拒绝
    match crate::security::verify_signature(&target, sig) {
        Ok(true) => st.push_log("info", "update", format!("更新包 {} Ed25519 签名校验通过", name)).await,
        Ok(false) | Err(_) => {
            let _ = std::fs::remove_file(&target);
            return Err("更新包签名校验失败：缺少有效 Ed25519 签名".into());
        }
    }
    {
        let mut p = st.update_prog.lock().await;
        *p = UpdateProgress { phase: "done".into(), received, total, file: target.to_string_lossy().to_string(), ..Default::default() };
    }
    st.push_log("info", "update", format!("更新包就绪 {}（{} 字节，SHA 对上）", name, received)).await;
    Ok(json!({ "file": target.to_string_lossy(), "received": received }))
}

/// 分发分片大小：与控制台 `readAll` 每次读取 1 MiB 后 base64 编码保持一致。
/// 按 index 定位写入而不是盲目追加，超时重试同一片不会导致文件重复拼接。
pub const PUSH_CHUNK_SIZE: u64 = 1 << 20;

/// app.update.push：控制台内网分发（无外网节点用），分片 base64 按 index 写入 push-<id>.bin
pub async fn push_chunk(st: &Arc<AppState>, id: &str, index: u64, total: u64, b64: &str) -> Result<Value, String> {
    if id.is_empty() || id.len() > 64 || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err("分发 id 非法".into());
    }
    if total == 0 || index >= total {
        return Err("分片序号非法".into());
    }
    // base64 解码（无新依赖，手写表）
    let raw = decode_b64(b64)?;
    let path = update_dir(st).join(format!("push-{}.bin", id));
    if index == 0 {
        let _ = std::fs::remove_file(&path);
    }
    let offset = index * PUSH_CHUNK_SIZE;
    use std::io::{Seek, SeekFrom, Write};
    let mut f = std::fs::OpenOptions::new().create(true).write(true).open(&path)
        .map_err(|e| format!("写入分发包失败：{}", e))?;
    let file_len = f.metadata().map(|m| m.len()).unwrap_or(0);
    if offset > file_len {
        return Err(format!("分片乱序：第 {} 片之前缺少数据", index + 1));
    }
    f.seek(SeekFrom::Start(offset)).map_err(|e| format!("写入分发包失败：{}", e))?;
    f.write_all(&raw).map_err(|e| format!("写入分发包失败：{}", e))?;
    if index + 1 == total {
        let end = offset + raw.len() as u64;
        f.set_len(end).map_err(|e| format!("写入分发包失败：{}", e))?;
    }
    let file_str = path.to_string_lossy().to_string();
    {
        let mut p = st.update_prog.lock().await;
        let prev = if p.file == file_str { p.received } else { 0 };
        *p = UpdateProgress {
            phase: "downloading".into(),
            received: prev.max(index + 1),
            total,
            file: file_str,
            ..Default::default()
        };
    }
    Ok(json!({ "received": index + 1, "total": total }))
}

/// app.update.apply：验 SHA → 拉起 ha-updater 接管（事务性替换+健康检查+失败回滚），agent 随即退出
/// updater 自替换 V1 一起做：updaterFile/updaterSha 非空时先换 updater 自己。
/// PS 替换路径已删除，不留两套。sha 必填；updater 二进制必须与 agent 同目录。
pub async fn apply_pkg(
    st: &Arc<AppState>,
    file: &str,
    sha: &str,
    version: &str,
    updater_file: &str,
    updater_sha: &str,
    signature: &str,
    updater_signature: &str,
) -> Result<Value, String> {
    let updates_root = std::fs::canonicalize(update_dir(st)).map_err(|e| format!("无法定位更新目录：{}", e))?;
    let path = std::path::PathBuf::from(file);
    let canon = std::fs::canonicalize(&path).map_err(|_| "更新包不存在，请先 download/push".to_string())?;
    if !canon.is_file() || !canon.starts_with(&updates_root) {
        return Err("更新包路径非法，拒绝应用".into());
    }
    let path = canon;
    // updater 接管后负责二次校验，sha 必填
    if sha.trim().is_empty() {
        return Err("缺少更新包 SHA256，拒绝应用".into());
    }
    let d = sha256_file(&path)?;
    if !d.eq_ignore_ascii_case(sha.trim()) {
        return Err("更新包 SHA256 校验失败，拒绝应用".into());
    }
    if !crate::security::verify_signature(&path, signature)? {
        return Err("更新包 Ed25519 签名校验失败，拒绝应用".into());
    }
    if !updater_file.trim().is_empty() {
        if updater_sha.trim().is_empty() || updater_signature.trim().is_empty() {
            return Err("缺少 updater SHA256 或签名，拒绝应用".into());
        }
        let up = std::fs::canonicalize(updater_file.trim()).map_err(|_| "updater 更新包不存在".to_string())?;
        if !up.is_file() || !up.starts_with(&updates_root) {
            return Err("updater 更新包路径非法，拒绝应用".into());
        }
        if !sha256_file(&up)?.eq_ignore_ascii_case(updater_sha.trim()) {
            return Err("updater SHA256 校验失败，拒绝应用".into());
        }
        if !crate::security::verify_signature(&up, updater_signature)? {
            return Err("updater Ed25519 签名校验失败，拒绝应用".into());
        }
    }
    let current_exe = std::env::current_exe().map_err(|e| format!("无法定位当前程序：{}", e))?;
    let updater = current_exe.with_file_name(if cfg!(windows) { "ha-updater.exe" } else { "ha-updater" });
    if !updater.is_file() {
        return Err("缺少 ha-updater（请用含升级程序的版本包），拒绝应用".into());
    }
    let result_path = st.data_dir.join("updates").join("result.json");
    {
        let mut p = st.update_prog.lock().await;
        *p = UpdateProgress { phase: "applying".into(), file: path.to_string_lossy().to_string(), ..Default::default() };
    }
    st.push_log("info", "update", format!("更新已移交 ha-updater（目标版本 {}）：本进程即将退出，稍后以新版本归来", version)).await;
    // detached 拉起 updater，把接力棒交出去；本进程退出后 updater 才动手（接口失败自动回落 cmd start）
    let mut args: Vec<String> = vec![
        "--exe".into(), current_exe.to_string_lossy().to_string(),
        "--new".into(), path.to_string_lossy().to_string(),
        "--sha".into(), sha.trim().to_string(),
        "--port".into(), st.port.to_string(),
        "--pid".into(), std::process::id().to_string(),
        "--data-dir".into(), st.data_dir.to_string_lossy().to_string(),
        "--version".into(), version.to_string(),
        "--result".into(), result_path.to_string_lossy().to_string(),
    ];
    if !updater_file.trim().is_empty() {
        args.push("--updater-new".into());
        args.push(updater_file.trim().to_string());
        args.push("--updater-sha".into());
        args.push(updater_sha.trim().to_string());
    }
    #[cfg(windows)]
    if crate::winservice::running_as_service() {
        args.push("--service-name".into());
        args.push("MssqlHAAgent".into());
    }
    #[cfg(target_os = "linux")]
    let mut launched_in_systemd_unit = false;
    #[cfg(target_os = "linux")]
    if let Some(unit) = systemd_service_of_self() {
        // Linux systemd 默认 KillMode=control-group：agent 退出时 cgroup 内子进程会被一并杀掉，
        // 普通 spawn 的 ha-updater 来不及替换就会被杀。改用 systemd-run 在独立临时 unit 中拉起，
        // 并把服务名交给 updater，由它先停服务、替换、再启动服务。
        args.push("--service-name".into());
        args.push(unit);
        let transient = format!("mssqlha-updater-{}", std::process::id());
        let status = std::process::Command::new("systemd-run")
            .args(["--unit", &transient, "--collect", "--quiet", "--description", "MssqlHA Agent Updater"])
            .arg(&updater)
            .args(&args)
            .status()
            .map_err(|e| format!("systemd-run 拉起更新任务失败：{}", e))?;
        if !status.success() {
            return Err("systemd-run 拉起更新任务失败（systemd 返回非 0）".into());
        }
        launched_in_systemd_unit = true;
    }
    #[cfg(target_os = "linux")]
    if !launched_in_systemd_unit {
        crate::sys::spawn_detached(&updater, &args)?;
    }
    #[cfg(not(target_os = "linux"))]
    crate::sys::spawn_detached(&updater, &args)?;
    // 给 updater 一点时间完成 detached，再退出（避免父子进程树连带）
    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    std::process::exit(0);
}

/// 若当前进程运行在 systemd 服务下，返回服务 unit 名称（去掉 .service 后缀）。
#[cfg(target_os = "linux")]
fn systemd_service_of_self() -> Option<String> {
    // systemd 服务会注入 INVOCATION_ID；普通前台/SSH 启动没有
    if std::env::var_os("INVOCATION_ID").is_none() {
        return None;
    }
    if let Ok(cg) = std::fs::read_to_string("/proc/self/cgroup") {
        for line in cg.lines() {
            let path = line.rsplit_once(':').map(|(_, p)| p).unwrap_or(line);
            for part in path.split('/') {
                if let Some(unit) = part.strip_suffix(".service") {
                    if !unit.is_empty() {
                        return Some(unit.to_string());
                    }
                }
            }
        }
    }
    Some("mssqlha-agent".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_legacy_file_asset_name() {
        let legacy = json!({"file": "MssqlHA_Console_0.1.8_x64-setup.exe", "url": "u", "sha256": "s"});
        let asset = normalize_asset(Some(&legacy));
        assert_eq!(asset["name"], "MssqlHA_Console_0.1.8_x64-setup.exe");
        assert_eq!(asset["size"], 0);
        let modern = json!({"name": "custom.exe", "file": "file.exe", "size": 12, "url": "u", "sha256": "s"});
        let asset = normalize_asset(Some(&modern));
        assert_eq!(asset["name"], "custom.exe");
        assert_eq!(asset["size"], 12);
        assert!(normalize_asset(None).is_null());
    }

    #[test]
    fn builds_multi_platform_proxied_manifest() {
        let raw = json!({
            "version": "0.2.0",
            "agent": {"file": "ha-agent-windows-x64.exe", "url": "https://github.com/x/agent.exe", "sha256": "a"},
            "updater": {"file": "ha-updater.exe", "url": "https://github.com/x/updater.exe", "sha256": "u"},
            "console": {"file": "setup.exe", "url": "https://github.com/x/setup.exe", "sha256": "c"},
            "agents": {
                "windows": {
                    "agent": {"name": "ha-agent-windows-x64.exe", "url": "https://github.com/x/agent.exe", "size": 10, "sha256": "a"},
                    "updater": {"name": "ha-updater.exe", "url": "https://github.com/x/updater.exe", "size": 11, "sha256": "u"}
                },
                "linux": {
                    "agent": {"name": "ha-agent-linux-x64", "url": "https://github.com/x/agent-linux", "size": 12, "sha256": "l"},
                    "updater": {"name": "ha-updater-linux-x64", "url": "https://github.com/x/updater-linux", "size": 13, "sha256": "lu"}
                }
            }
        });
        let m = build_check_manifest(&raw, "0.1.9", "https://ghproxy.net/", "prefix").unwrap();
        assert_eq!(m["hasUpdate"], true);
        assert_eq!(m["agent"]["url"], "https://ghproxy.net/https://github.com/x/agent.exe");
        assert_eq!(m["console"]["url"], "https://ghproxy.net/https://github.com/x/setup.exe");
        assert_eq!(m["agents"]["linux"]["agent"]["name"], "ha-agent-linux-x64");
        assert_eq!(m["agents"]["linux"]["updater"]["url"], "https://ghproxy.net/https://github.com/x/updater-linux");
        let legacy = json!({"version": "0.2.0", "agent": {"url": "https://g/a"}, "updater": {"url": "https://g/u"}});
        let mh = build_check_manifest(&raw, "0.1.9", "https://127.0.0.1:7890", "http").unwrap();
        assert_eq!(mh["agent"]["url"], raw["agent"]["url"]);
        assert_eq!(mh["console"]["url"], raw["console"]["url"]);
        assert_eq!(mh["agents"]["linux"]["agent"]["url"], raw["agents"]["linux"]["agent"]["url"]);
        assert_eq!(http_proxy_addr("127.0.0.1:7890").unwrap().as_deref(), Some("http://127.0.0.1:7890"));
        assert_eq!(http_proxy_addr("http://127.0.0.1:7890").unwrap().as_deref(), Some("http://127.0.0.1:7890"));
        assert_eq!(http_proxy_addr("https://127.0.0.1:7890").unwrap().as_deref(), Some("https://127.0.0.1:7890"));
        assert!(http_proxy_addr("ftp://127.0.0.1").is_err());
    let m2 = build_check_manifest(&legacy, "0.1.9", "", "prefix").unwrap();
        assert!(m2["agents"]["windows"]["agent"]["name"].is_null());
        assert_eq!(m2["agents"]["windows"]["agent"]["url"], "https://g/a");
        assert!(m2["agents"].get("linux").is_none());
        assert_eq!(proxied_url("https://g/x", "https://p/{url}").unwrap(), "https://p/https://g/x");
        assert!(proxied_url("https://g/x", "ftp://bad").is_err());
        assert!(proxied_url("https://g/x", "https://p/ ").is_err());
    }
}
