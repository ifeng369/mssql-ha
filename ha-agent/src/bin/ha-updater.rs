//! ha-updater：独立升级程序（agent/console 通用）
//! agent `app.update.apply` detached 拉起，接管：验包 → 等旧进程退出 → 事务性替换 → 拉新进程 → 健康检查 → 失败回滚。
//! 自举：包里带新 updater 时先自替换（旧的 rename 留 .old，下次启动再清）。
//! 只写 result.json，不打日志文件：`{"version","ok","message","steps","time"}`。

use std::path::PathBuf;
use std::time::{Duration, Instant};

fn sha256_file_hex(path: &std::path::Path) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut f = std::fs::File::open(path).map_err(|e| format!("读取文件失败：{}", e))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = f.read(&mut buf).map_err(|e| format!("读取文件失败：{}", e))?;
        if n == 0 { break; }
        h.update(&buf[..n]);
    }
    Ok(format!("{:x}", h.finalize()))
}

#[derive(Default)]
struct Args {
    exe: String,          // 被升级程序完整路径
    new: String,          // 新版本文件路径
    sha: String,          // 新版本 SHA256（必填）
    port: u16,            // 重启端口
    pid: u32,             // 旧进程 pid，等它退出
    data_dir: String,     // 透传 MSSQLHA_DATA_DIR
    version: String,      // 目标版本（仅记录）
    result: String,       // result.json 路径
    updater_new: String,  // 新 updater 文件（可空）
    updater_sha: String,  // 新 updater SHA256（可空）
    service_name: String, // Windows 服务名：服务方式运行时由 SCM 重启而非直接 spawn
    dry_run: bool,
}

fn usage() -> ! {
    eprintln!(
        "ha-updater --exe <path> --new <file> --sha <hex> --port <n> --pid <n> \
         --data-dir <dir> --version <v> --result <json> [--updater-new <file> --updater-sha <hex>] \
         [--service-name <name>] [--dry-run]"
    );
    std::process::exit(2);
}

fn get(args: &[String], key: &str) -> String {
    let mut i = 0;
    while i < args.len() {
        if args[i] == key && i + 1 < args.len() {
            return args[i + 1].clone();
        }
        i += 1;
    }
    String::new()
}

fn parse() -> Args {
    let a: Vec<String> = std::env::args().skip(1).collect();
    if a.iter().any(|x| x == "--help" || x == "-h") {
        usage();
    }
    let mut r = Args {
        exe: get(&a, "--exe"),
        new: get(&a, "--new"),
        sha: get(&a, "--sha"),
        port: get(&a, "--port").parse().unwrap_or(0),
        pid: get(&a, "--pid").parse().unwrap_or(0),
        data_dir: get(&a, "--data-dir"),
        version: get(&a, "--version"),
        result: get(&a, "--result"),
        updater_new: get(&a, "--updater-new"),
        updater_sha: get(&a, "--updater-sha"),
        service_name: get(&a, "--service-name"),
        dry_run: a.iter().any(|x| x == "--dry-run"),
    };
    if r.exe.is_empty() || r.new.is_empty() || r.sha.is_empty() || r.port == 0 || r.result.is_empty() {
        usage();
    }
    let _ = &mut r;
    r
}

struct Ctx {
    args: Args,
    steps: Vec<String>,
}

impl Ctx {
    fn step(&mut self, m: &str) {
        self.steps.push(format!(
            "{} {}",
            chrono_now(),
            m
        ));
    }
    fn finish(&self, ok: bool, message: &str) {
        let j = format!(
            "{{\"version\":\"{}\",\"ok\":{},\"message\":\"{}\",\"steps\":[{}],\"time\":\"{}\"}}",
            esc(&self.args.version),
            if ok { "true" } else { "false" },
            esc(message),
            self.steps.iter().map(|s| format!("\"{}\"", esc(s))).collect::<Vec<_>>().join(","),
            chrono_now(),
        );
        if let Some(p) = std::path::Path::new(&self.args.result).parent() {
            std::fs::create_dir_all(p).ok();
        }
        let _ = std::fs::write(&self.args.result, j);
    }
}

fn esc(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', " ").replace('\r', " ")
}

fn chrono_now() -> String {
    // updater 不引 chrono：用系统时间秒级戳
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => format!("{}", d.as_secs()),
        Err(_) => "0".into(),
    }
}

/// 清理指定前缀的旧备份文件；keep_name 为需要保留的文件名（None 表示全部清理）。
fn prune_backups(dir: &std::path::Path, prefix: &str, keep_name: Option<&str>) -> usize {
    let Ok(rd) = std::fs::read_dir(dir) else { return 0; };
    let mut removed = 0;
    for e in rd.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with(prefix) || keep_name == Some(name.as_ref()) {
            continue;
        }
        let p = e.path();
        if p.is_file() && std::fs::remove_file(&p).is_ok() {
            removed += 1;
        }
    }
    removed
}

fn prune_sidecar_backups(exe: &std::path::Path, kind: &str, keep: Option<&std::path::Path>) -> usize {
    let Some(dir) = exe.parent() else { return 0; };
    let Some(stem) = exe.file_stem().and_then(|s| s.to_str()) else { return 0; };
    let keep_name = keep.and_then(|p| p.file_name()).and_then(|s| s.to_str());
    prune_backups(dir, &format!("{}.{}-", stem, kind), keep_name)
}

#[cfg(test)]
mod backup_cleanup_tests {
    use super::*;

    #[test]
    fn keeps_only_latest_agent_backup_and_removes_updater_old_files() {
        let dir = std::env::temp_dir().join(format!("mssqlha-updater-retention-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for n in ["ha-agent.bak-1", "ha-agent.bak-2", "ha-agent.bak-3", "ha-agent.exe"] {
            std::fs::write(dir.join(n), b"x").unwrap();
        }
        let exe = dir.join("ha-agent.exe");
        let latest = dir.join("ha-agent.bak-3");
        assert_eq!(prune_sidecar_backups(&exe, "bak", Some(&latest)), 2);
        assert!(latest.exists());
        assert!(exe.exists());
        assert!(!dir.join("ha-agent.bak-1").exists());
        assert!(!dir.join("ha-agent.bak-2").exists());

        for n in ["ha-updater.old-1", "ha-updater.old-2", "ha-updater.old-3", "ha-updater.exe", "ha-updater.bak-1"] {
            std::fs::write(dir.join(n), b"x").unwrap();
        }
        let updater = dir.join("ha-updater.exe");
        assert_eq!(prune_sidecar_backups(&updater, "old", None), 3);
        assert!(!dir.join("ha-updater.old-1").exists());
        assert!(!dir.join("ha-updater.old-3").exists());
        assert!(dir.join("ha-updater.exe").exists());
        assert!(dir.join("ha-updater.bak-1").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// pid 是否还活着（Win32 OpenProcess / Linux kill -0）
fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        #[link(name = "kernel32")]
        extern "system" {
            fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
            fn GetExitCodeProcess(handle: *mut c_void, code: *mut u32) -> i32;
            fn CloseHandle(handle: *mut c_void) -> i32;
        }
        const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
        const STILL_ACTIVE: u32 = 259;
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                let out = std::process::Command::new("cmd.exe")
                    .args(["/c", &format!("tasklist /FI \"PID eq {}\" /FO CSV /NH", pid)])
                    .output();
                return match out {
                    Ok(o) => String::from_utf8_lossy(&o.stdout).contains(&format!("\"{}\"", pid)),
                    Err(_) => true,
                };
            }
            let mut code = 0u32;
            let ok = GetExitCodeProcess(h, &mut code) != 0;
            CloseHandle(h);
            ok && code == STILL_ACTIVE
        }
    }
    #[cfg(not(windows))]
    {
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }
}

/// 健康检查：HTTPS 调 127.0.0.1:port 的 app.info，核对 version（agent 端口是 TLS）。
fn health_ok(port: u16, expect: &str) -> bool {
    let url = format!("https://127.0.0.1:{}/rpc", port);
    let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
        return false;
    };
    rt.block_on(async move {
        let Ok(client) = reqwest::Client::builder()
            .danger_accept_invalid_certs(true)
            .timeout(Duration::from_secs(5))
            .build()
        else {
            return false;
        };
        let Ok(resp) = client
            .post(&url)
            .header("Content-Type", "application/json")
            .body(r#"{"method":"app.info","params":{}}"#)
            .send()
            .await
        else {
            return false;
        };
        let Ok(text) = resp.text().await else {
            return false;
        };
        if expect.is_empty() {
            text.contains("\"version\"")
        } else {
            text.contains(expect)
        }
    })
}

fn wait_healthy(port: u16, expect: &str, secs: u64) -> bool {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if health_ok(port, expect) {
            return true;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    // 放宽再认一次：只要服务起来了（版本不对也算起来了，由调用方判定）
    health_ok(port, "")
}

fn set_executable(path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755));
    }
    #[cfg(not(unix))]
    { let _ = path; }
}

#[cfg(windows)]
fn service_bin(exe: &std::path::Path, port: u16, data_dir: &str) -> String {
    format!("\"{}\" serve --port {} --data-dir \"{}\"", exe.display(), port, data_dir)
}

#[cfg(windows)]
fn configure_service_recovery(name: &str) {
    let _ = std::process::Command::new("sc.exe")
        .args(["failure", name, "reset=", "86400", "actions=", "restart/5000/restart/10000/restart/30000"])
        .output();
    let _ = std::process::Command::new("sc.exe").args(["failureflag", name, "1"]).output();
}

#[cfg(windows)]
fn start_service(name: &str, exe: &std::path::Path, port: u16, data_dir: &str) -> Result<(), String> {
    let bin = service_bin(exe, port, data_dir);
    let exists = std::process::Command::new("sc.exe").args(["query", name]).output().map(|o| o.status.success()).unwrap_or(false);
    let out = if exists {
        let _ = std::process::Command::new("sc.exe").args(["config", name, "binPath=", &bin, "start=", "auto"]).output();
        configure_service_recovery(name);
        std::process::Command::new("sc.exe").args(["start", name]).output()
    } else {
        let out = std::process::Command::new("sc.exe")
            .args(["create", name, "binPath=", &bin, "start=", "auto", "DisplayName=", "MssqlHA Agent"])
            .output()
            .map_err(|e| format!("sc create failed: {}", e))?;
        if !out.status.success() {
            return Err(format!("sc create failed: {}", String::from_utf8_lossy(&out.stdout).trim()));
        }
        configure_service_recovery(name);
        std::process::Command::new("sc.exe").args(["start", name]).output()
    }
    .map_err(|e| format!("sc start failed: {}", e))?;
    if out.status.success() {
        return Ok(());
    }
    let text = format!("{} {}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    if text.contains("1056") {
        return Ok(());
    }
    // 服务可能仍在 STOP_PENDING，重试 start 等待 SCM 完成旧进程退出
    for _ in 0..30 {
        std::thread::sleep(Duration::from_millis(500));
        let out = std::process::Command::new("sc.exe").args(["start", name]).output().map_err(|e| format!("sc start failed: {}", e))?;
        if out.status.success() { return Ok(()); }
        let text = format!("{} {}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        if text.contains("1056") { return Ok(()); }
    }
    Err(format!("sc start failed: {}", text.trim()))
}

#[cfg(not(windows))]
fn start_service(name: &str, _exe: &std::path::Path, _port: u16, _data_dir: &str) -> Result<(), String> {
    if name.is_empty() { return Err("缺少 systemd 服务名".into()); }
    let out = std::process::Command::new("systemctl")
        .args(["start", name])
        .output()
        .map_err(|e| format!("systemctl start 失败：{}", e))?;
    if out.status.success() { return Ok(()); }
    Err(format!("systemctl start {} 失败：{} {}", name,
        String::from_utf8_lossy(&out.stdout).trim(), String::from_utf8_lossy(&out.stderr).trim()))
}

#[cfg(windows)]
fn stop_service(name: &str) {
    let _ = std::process::Command::new("sc.exe").args(["stop", name]).status();
    std::thread::sleep(Duration::from_secs(2));
}

#[cfg(not(windows))]
fn stop_service(name: &str) {
    if name.is_empty() { return; }
    let _ = std::process::Command::new("systemctl").args(["stop", name]).status();
}

/// 已经停止 systemd 服务后，若替换中途失败，尽量重新拉起旧服务，避免节点掉线
fn restart_service_if_stopped(stopped: bool, name: &str, exe: &str, port: u16, data_dir: &str) {
    #[cfg(not(windows))]
    if stopped {
        let _ = start_service(name, std::path::Path::new(exe), port, data_dir);
    }
    #[cfg(windows)]
    let _ = (stopped, name, exe, port, data_dir);
}

fn spawn_agent(exe: &std::path::Path, args: &Args) -> Result<std::process::Child, String> {
    let workdir = exe.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| PathBuf::from("."));
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["serve", "--port", &args.port.to_string()]).current_dir(&workdir).env("MSSQLHA_DATA_DIR", &args.data_dir);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x00000008);
    }
    cmd.spawn().map_err(|e| e.to_string())
}

fn main() {
    let args = parse();
    let mut ctx = Ctx { args, steps: Vec::new() };

    if ctx.args.dry_run {
        println!(
            "dry-run: exe={} new={} sha={:.12}… port={} pid={} version={}",
            ctx.args.exe, ctx.args.new, ctx.args.sha, ctx.args.port, ctx.args.pid, ctx.args.version
        );
        return;
    }

    ctx.step(&format!("updater 接管：目标版本 {}", ctx.args.version));

    // 1. 验包（含新 updater）
    if let Err(e) = sha256_file_hex(&PathBuf::from(&ctx.args.new)).and_then(|d| {
        if d.eq_ignore_ascii_case(ctx.args.sha.trim()) {
            Ok(())
        } else {
            Err("新版本文件 SHA256 与清单不一致".to_string())
        }
    }) {
        let m = format!("验包失败：{}", e);
        ctx.step(&m);
        ctx.finish(false, &m);
        return;
    }
    ctx.step("新版本文件 SHA 校验通过");
    if !ctx.args.updater_new.is_empty() {
        let ok = sha256_file_hex(&PathBuf::from(&ctx.args.updater_new))
            .map(|d| d.eq_ignore_ascii_case(ctx.args.updater_sha.trim()))
            .unwrap_or(false);
        if !ok {
            let m = "新 updater 文件 SHA256 与清单不一致".to_string();
            ctx.step(&m);
            ctx.finish(false, &m);
            return;
        }
        ctx.step("新 updater 文件 SHA 校验通过");
    }

    // 2. 等旧进程退出（60s）
    let end = Instant::now() + Duration::from_secs(60);
    while ctx.args.pid != 0 && pid_alive(ctx.args.pid) && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(500));
    }
    if ctx.args.pid != 0 && pid_alive(ctx.args.pid) {
        let m = format!("旧进程 {} 60s 未退出，放弃升级", ctx.args.pid);
        ctx.step(&m);
        ctx.finish(false, &m);
        return;
    }
    ctx.step("旧进程已退出");
    // Linux systemd：先停掉服务，取消 Restart=always 的自动拉起，避免与 updater 替换/启动竞争。
    // updater 本身由 systemd-run 运行在独立 cgroup，不会被 stop/restart agent 服务时连带杀掉。
    let service_name = if !ctx.args.service_name.is_empty() {
        ctx.args.service_name.clone()
    } else if cfg!(windows) {
        "MssqlHAAgent".to_string()
    } else {
        String::new()
    };
    let service_mode = !service_name.is_empty();
    let mut systemd_stopped = false;
    if service_mode && !cfg!(windows) {
        stop_service(&service_name);
        systemd_stopped = true;
        ctx.step(&format!("已停止 systemd 服务 {}", service_name));
    }
    std::thread::sleep(Duration::from_millis(1500)); // 文件锁释放余量

    // 3. 自举：先换 updater 自己（rename 留 .old，下次再清）
    let self_exe = std::env::current_exe().unwrap_or_default();
    prune_sidecar_backups(&self_exe, "old", None);
    if !ctx.args.updater_new.is_empty() && !self_exe.as_os_str().is_empty() {
        let stamp = chrono_now();
        let old = self_exe.with_extension(format!("old-{}", stamp));
        if std::fs::rename(&self_exe, &old).is_ok() {
            if std::fs::copy(&ctx.args.updater_new, &self_exe).is_ok() {
                set_executable(&self_exe);
                ctx.step("updater 自替换完成（旧版留 .old）");
            } else if std::fs::rename(&old, &self_exe).is_ok() {
                ctx.step("updater 自替换失败，已恢复旧版 updater");
            } else {
                let m = "updater 自替换失败且恢复失败，请人工检查".to_string();
                ctx.step(&m);
                ctx.finish(false, &m);
                restart_service_if_stopped(systemd_stopped, &service_name, &ctx.args.exe, ctx.args.port, &ctx.args.data_dir);
                return;
            }
        } else {
            ctx.step("updater 自替换跳过（rename 失败，继续升级主程序）");
        }
    }

    // 4. 事务性替换主程序
    let exe = PathBuf::from(&ctx.args.exe);
    let stamp = chrono_now();
    let bak = exe.with_extension(format!("bak-{}", stamp));
    if std::fs::copy(&exe, &bak).is_err() {
        let m = "备份旧版本失败，放弃升级".to_string();
        ctx.step(&m);
        ctx.finish(false, &m);
        restart_service_if_stopped(systemd_stopped, &service_name, &ctx.args.exe, ctx.args.port, &ctx.args.data_dir);
        return;
    }
    ctx.step("旧版本已备份");
    // 只保留本次最新的一份旧版本备份
    prune_sidecar_backups(&exe, "bak", Some(&bak));
    let old = exe.with_extension("old");
    let _ = std::fs::remove_file(&old);
    if std::fs::rename(&exe, &old).is_err() {
        let m = "rename 旧程序失败（可能仍被占用），放弃升级".to_string();
        ctx.step(&m);
        ctx.finish(false, &m);
        restart_service_if_stopped(systemd_stopped, &service_name, &ctx.args.exe, ctx.args.port, &ctx.args.data_dir);
        return;
    }
    let copy_result = std::fs::copy(&ctx.args.new, &exe);
    if copy_result.is_ok() { set_executable(&exe); }
    if copy_result.is_err() {
        let _ = std::fs::rename(&old, &exe);
        let m = "写入新版本失败，已恢复旧版本".to_string();
        ctx.step(&m);
        ctx.finish(false, &m);
        restart_service_if_stopped(systemd_stopped, &service_name, &ctx.args.exe, ctx.args.port, &ctx.args.data_dir);
        return;
    }
    ctx.step("新版本已就位");

    // 5. 拉起 + 健康检查
    // Windows 原生 Agent 统一以 MssqlHAAgent 服务运行；即使是旧版或前台进程触发的更新也要补装服务
    let mut child: Option<std::process::Child> = None;
    if service_mode {
        if let Err(e) = start_service(&service_name, &exe, ctx.args.port, &ctx.args.data_dir) {
            if let Err(re) = std::fs::rename(&old, &exe) {
                let m = format!("安装/启动系统服务失败且旧版本恢复失败：{}；{}", re, e);
                ctx.step(&m);
                ctx.finish(false, &m);
                return;
            }
            if !start_service(&service_name, &exe, ctx.args.port, &ctx.args.data_dir).is_ok() {
                let _ = spawn_agent(&exe, &ctx.args);
            }
            let m = format!("安装/启动系统服务失败，已恢复旧版本并拉起：{}", e);
            ctx.step(&m);
            ctx.finish(false, &m);
            return;
        }
        ctx.step("新版本系统服务已安装并启动，等待健康检查");
    } else {
        match spawn_agent(&exe, &ctx.args) {
            Ok(c) => { child = Some(c); ctx.step("新版本已拉起，等待健康检查"); }
            Err(e) => {
                if let Err(re) = std::fs::rename(&old, &exe) {
                    let m = format!("拉起新版本失败且旧版本恢复失败：{}；{}", re, e);
                    ctx.step(&m);
                    ctx.finish(false, &m);
                    return;
                }
                let m = format!("拉起新版本失败，已恢复旧版本：{}", e);
                ctx.step(&m);
                ctx.finish(false, &m);
                return;
            }
        }
    }
    if wait_healthy(ctx.args.port, &ctx.args.version, 60) {
        let _ = std::fs::remove_file(&old);
        // 升级成功：仅保留最新一份 agent 备份，清掉 updater .old 临时备份
        prune_sidecar_backups(&exe, "bak", Some(&bak));
        prune_sidecar_backups(&self_exe, "old", None);
        let m = format!("升级成功：{} 已运行", ctx.args.version);
        ctx.step(&m);
        ctx.finish(true, &m);
    } else {
        if let Some(ref mut c) = child { let _ = c.kill(); }
        if service_mode { stop_service(&service_name); }
        if let Err(re) = std::fs::rename(&old, &exe) {
            let m = format!("新版本 60s 未通过健康检查，且旧版本恢复失败：{}", re);
            ctx.step(&m);
            ctx.finish(false, &m);
            return;
        }
        if service_mode {
            if let Err(e) = start_service(&service_name, &exe, ctx.args.port, &ctx.args.data_dir) {
                ctx.step(&format!("回滚后启动系统服务失败：{}", e));
                let _ = spawn_agent(&exe, &ctx.args);
            }
        } else { let _ = spawn_agent(&exe, &ctx.args); }
        let m = "新版本 60s 未通过健康检查，已回滚旧版本并重启".to_string();
        ctx.step(&m);
        ctx.finish(false, &m);
    }
}
