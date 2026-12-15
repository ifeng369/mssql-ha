use std::process::Command;

pub fn primary_iface() -> Option<String> {
    #[cfg(target_os = "windows")]
    {
        let out = Command::new("netsh").args(["interface", "show", "interface"]).output().ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            let cols: Vec<&str> = line.split_whitespace().collect();
            // "Admin State  State  Type  Interface Name"
            if cols.len() >= 4 && cols[1].eq_ignore_ascii_case("connected") {
                // interface name may contain spaces; join remaining
                return Some(cols[3..].join(" "));
            }
        }
        None
    }
    #[cfg(not(target_os = "windows"))]
    {
        let out = Command::new("sh").args(["-c", "ip route get 1.1.1.1 2>/dev/null"]).output().ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        for tok in text.split_whitespace() {
            if tok == "dev" {
                // next token
            }
        }
        // parse "dev eth0"
        let mut it = text.split_whitespace();
        while let Some(t) = it.next() {
            if t == "dev" { return it.next().map(|s| s.to_string()); }
        }
        None
    }
}

pub fn bind_vip(vip: &str) -> Result<String, String> {
    let iface = primary_iface().ok_or("无法识别主网卡")?;
    #[cfg(target_os = "windows")]
    {
        let status = Command::new("netsh")
            .args(["interface", "ip", "add", "address", &iface, vip, "255.255.255.0"])
            .status()
            .map_err(|e| e.to_string())?;
        if status.success() { Ok(format!("已绑定 VIP {} 到 {}", vip, iface)) }
        else { Err(format!("netsh 绑定失败 (iface={})", iface)) }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let cidr = format!("{}/24", vip);
        let status = Command::new("ip")
            .args(["addr", "add", &cidr, "dev", &iface])
            .status()
            .map_err(|e| e.to_string())?;
        if status.success() { Ok(format!("已绑定 VIP {} 到 {}", vip, iface)) }
        else { Err(format!("ip addr add 失败 (iface={})", iface)) }
    }
}

pub fn unbind_vip(vip: &str) -> Result<String, String> {
    let iface = primary_iface().ok_or("无法识别主网卡")?;
    #[cfg(target_os = "windows")]
    {
        let status = Command::new("netsh")
            .args(["interface", "ip", "delete", "address", &iface, vip])
            .status()
            .map_err(|e| e.to_string())?;
        if status.success() { Ok(format!("已解绑 VIP {} ({})", vip, iface)) }
        else { Err(format!("netsh 解绑失败 (iface={})", iface)) }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let cidr = format!("{}/24", vip);
        let status = Command::new("ip")
            .args(["addr", "del", &cidr, "dev", &iface])
            .status()
            .map_err(|e| e.to_string())?;
        if status.success() { Ok(format!("已解绑 VIP {} ({})", vip, iface)) }
        else { Err(format!("ip addr del 失败 (iface={})", iface)) }
    }
}
