//! VIP 绑定/解绑：具体系统调用在 sys.rs（Win32 IP Helper / Linux netlink），不再调用 shell/PowerShell/netsh。

fn vip_log(line: &str) {
    let base = dirs::data_local_dir().map(|d| d.join("MssqlHA")).unwrap_or_else(|| std::path::PathBuf::from("./data"));
    let _ = std::fs::create_dir_all(&base);
    let ts = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(base.join("vip.log")) {
        let _ = writeln!(f, "{} {}", ts, line);
    }
}

fn valid_vip(vip: &str) -> bool {
    let v = vip.trim();
    if v.is_empty() || v == crate::rpc::local_ip() || v.starts_with("127.") { return false; }
    v.parse::<std::net::Ipv4Addr>().is_ok()
}

pub fn bind_vip(vip: &str, mask: &str) -> Result<String, String> {
    let vip = vip.trim();
    if !valid_vip(vip) {
        let msg = format!("拒绝绑定非法 VIP {}（不能是本机主地址/回环/非 IPv4）", vip);
        vip_log(&msg);
        return Err(msg);
    }
    let m = if mask.is_empty() { "255.255.0.0" } else { mask };
    match crate::sys::bind_vip(vip, m) {
        Ok(msg) => {
            vip_log(&format!("bind {} mask={} ok: {}", vip, m, msg));
            Ok(msg)
        }
        Err(e) => {
            let msg = format!("VIP 绑定失败：{}", e);
            vip_log(&format!("bind {} mask={} failed: {}", vip, m, e));
            Err(msg)
        }
    }
}

pub fn unbind_vip(vip: &str) -> Result<String, String> {
    let vip = vip.trim();
    if !valid_vip(vip) {
        let msg = format!("拒绝解绑本机主地址或非法 VIP {}", vip);
        vip_log(&msg);
        return Err(msg);
    }
    match crate::sys::unbind_vip(vip) {
        Ok(msg) => {
            vip_log(&format!("unbind {} ok: {}", vip, msg));
            Ok(msg)
        }
        Err(e) => {
            let msg = format!("VIP 解绑失败：{}", e);
            vip_log(&format!("unbind {} failed: {}", vip, e));
            Err(msg)
        }
    }
}
