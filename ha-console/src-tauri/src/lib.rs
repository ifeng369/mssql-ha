use serde_json::Value;
use std::sync::Mutex;
use tauri::Manager;

// 当前管理的 agent 目标（控制台入口选定集群后切换，默认本机 :18630）
struct AgentTarget(Mutex<String>);

fn target_of(app: &tauri::AppHandle) -> String {
    app.state::<AgentTarget>().0.lock().map(|t| t.clone()).unwrap_or_else(|_| "http://127.0.0.1:18630/rpc".into())
}

#[tauri::command]
async fn set_agent_target(app: tauri::AppHandle, ip: String) -> Result<String, String> {
    // 仅允许 host[:port] 字符，防 SSRF 到 unix socket 之类；端口缺省 18630
    let t = ip.trim().to_string();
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
    let url = format!("http://{}:{}/rpc", host, port);
    *app.state::<AgentTarget>().0.lock().map_err(|_| "state locked".to_string())? = url.clone();
    Ok(url)
}

#[tauri::command]
async fn rpc(app: tauri::AppHandle, method: String, params: Value) -> Result<Value, String> {    // 转发到当前选定的 agent（入口选集群后切换），控制台本身不存业务状态
    let url = target_of(&app);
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

pub fn run() {
    tauri::Builder::default()
        .manage(AgentTarget(Mutex::new("http://127.0.0.1:18630/rpc".into())))
        .invoke_handler(tauri::generate_handler![rpc, set_agent_target, update_console])
        .run(tauri::generate_context!())
        .expect("tauri run failed");
}
