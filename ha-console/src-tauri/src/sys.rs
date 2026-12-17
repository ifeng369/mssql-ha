//! 宿主机网卡枚举与进程拉起：接口优先，失败回落 PowerShell/sh 或 cmd start。

#[cfg(windows)]
mod imp {
    use std::net::Ipv4Addr;
    use std::os::windows::process::CommandExt;
    use windows::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, GAA_FLAG_INCLUDE_PREFIX, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_MULTICAST,
        GET_ADAPTERS_ADDRESSES_FLAGS,
    };
    use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};

    fn api_ipv4s() -> Vec<(Ipv4Addr, u8)> {
        let mut size = 0u32;
        let flags = GET_ADAPTERS_ADDRESSES_FLAGS(GAA_FLAG_SKIP_ANYCAST.0 | GAA_FLAG_SKIP_MULTICAST.0 | GAA_FLAG_INCLUDE_PREFIX.0);
        unsafe { let _ = GetAdaptersAddresses(AF_INET.0 as u32, flags, None, None, &mut size); }
        if size == 0 { return Vec::new(); }
        let mut buf = vec![0u8; size as usize];
        let ret = unsafe { GetAdaptersAddresses(AF_INET.0 as u32, flags, None, Some(buf.as_mut_ptr() as *mut _), &mut size) };
        if ret != 0 { return Vec::new(); }
        let mut out = Vec::new();
        unsafe {
            let mut p = buf.as_ptr() as *const windows::Win32::NetworkManagement::IpHelper::IP_ADAPTER_ADDRESSES_LH;
            while !p.is_null() {
                let a = &*p;
                let mut u = a.FirstUnicastAddress;
                while !u.is_null() {
                    let ua = &*u;
                    if !ua.Address.lpSockaddr.is_null() {
                        let s = &*(ua.Address.lpSockaddr as *const SOCKADDR_IN);
                        if s.sin_family == AF_INET {
                            let ip = Ipv4Addr::from(s.sin_addr.S_un.S_addr.to_ne_bytes());
                            if !ip.is_loopback() && !(ip.octets()[0] == 169 && ip.octets()[1] == 254)
                                && !out.iter().any(|(x, _): &(Ipv4Addr, u8)| *x == ip) {
                                out.push((ip, ua.OnLinkPrefixLength));
                            }
                        }
                    }
                    u = ua.Next;
                }
                p = a.Next;
            }
        }
        out.sort();
        out
    }

    fn legacy_ipv4s() -> Vec<(Ipv4Addr, u8)> {
        let mut c = std::process::Command::new("powershell");
        c.args(["-NoProfile", "-Command", "Get-NetIPAddress -AddressFamily IPv4 | Select-Object IPAddress,PrefixLength | ForEach-Object { '{0} {1}' -f $_.IPAddress,$_.PrefixLength }"]);
        c.creation_flags(0x08000000);
        let Ok(out) = c.output() else { return Vec::new(); };
        let mut res = Vec::new();
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let mut it = line.split_whitespace();
            let (ip, plen) = (it.next().unwrap_or(""), it.next().unwrap_or(""));
            if let (Ok(a), Ok(p)) = (ip.parse::<Ipv4Addr>(), plen.parse::<u8>()) {
                if !a.is_loopback() && !(a.octets()[0] == 169 && a.octets()[1] == 254) && (1..=32).contains(&p) && !res.iter().any(|(x, _)| *x == a) {
                    res.push((a, p));
                }
            }
        }
        res
    }

    pub fn local_ipv4s_with_prefix() -> Vec<(Ipv4Addr, u8)> {
        let v = api_ipv4s();
        if !v.is_empty() { v } else { legacy_ipv4s() }
    }

    pub fn pid_alive(pid: u32) -> bool {
        if pid == 0 { return false; }
        use windows::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
        use windows::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE};
        unsafe {
            if let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, false, pid) {
                let alive = WaitForSingleObject(h, 0) == WAIT_TIMEOUT;
                let _ = CloseHandle(h);
                alive
            } else { false }
        }
    }

    pub fn spawn_detached(exe: &std::path::Path, args: &[String]) -> Result<(), String> {
        let mut c = std::process::Command::new(exe);
        c.args(args);
        c.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        c.creation_flags(0x00000008 | 0x00000200 | 0x08000000);
        match c.spawn() {
            Ok(_) => Ok(()),
            Err(api_err) => {
                let mut cmd = std::process::Command::new("cmd.exe");
                cmd.args(["/c", "start", ""]).arg(exe).args(args);
                cmd.spawn().map(|_| ()).map_err(|e| format!("拉起失败（接口：{}；cmd 兜底：{}）", api_err, e))
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::net::Ipv4Addr;

    fn api_ipv4s() -> Vec<(Ipv4Addr, u8)> {
        unsafe {
            let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
            if libc::getifaddrs(&mut ifap) != 0 { return Vec::new(); }
            let mut out = Vec::new();
            let mut cur = ifap;
            while !cur.is_null() {
                let ifa = &*cur;
                if !ifa.ifa_addr.is_null() && (*ifa.ifa_addr).sa_family == libc::AF_INET as u16 {
                    let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                    let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                    let plen = if !ifa.ifa_netmask.is_null() {
                        let m = &*(ifa.ifa_netmask as *const libc::sockaddr_in);
                        u32::from_be(m.sin_addr.s_addr).count_ones() as u8
                    } else { 24 };
                    if !ip.is_loopback() && !(ip.octets()[0] == 169 && ip.octets()[1] == 254)
                        && !out.iter().any(|(x, _): &(Ipv4Addr, u8)| *x == ip) {
                        out.push((ip, plen));
                    }
                }
                cur = ifa.ifa_next;
            }
            libc::freeifaddrs(ifap);
            out.sort();
            out
        }
    }

    fn legacy_ipv4s() -> Vec<(Ipv4Addr, u8)> {
        let Ok(out) = std::process::Command::new("sh")
            .args(["-c", "hostname -I 2>/dev/null; ip -4 -o addr show 2>/dev/null | awk '{print $4}' | cut -d/ -f1"])
            .output() else { return Vec::new(); };
        let mut res = Vec::new();
        for tok in String::from_utf8_lossy(&out.stdout).split_whitespace() {
            let t = tok.trim().split('/').next().unwrap_or("");
            if let Ok(ip) = t.parse::<Ipv4Addr>() {
                if !ip.is_loopback() && !(ip.octets()[0] == 169 && ip.octets()[1] == 254) && !res.iter().any(|(x, _)| *x == ip) {
                    res.push((ip, 24));
                }
            }
        }
        res
    }

    pub fn local_ipv4s_with_prefix() -> Vec<(Ipv4Addr, u8)> {
        let v = api_ipv4s();
        if !v.is_empty() { v } else { legacy_ipv4s() }
    }

    pub fn pid_alive(pid: u32) -> bool {
        if pid == 0 { return false; }
        unsafe {
            if libc::kill(pid as i32, 0) == 0 { return true; }
            std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
        }
    }

    pub fn spawn_detached(exe: &std::path::Path, args: &[String]) -> Result<(), String> {
        std::process::Command::new(exe).args(args).spawn().map(|_| ()).map_err(|e| format!("拉起失败：{}", e))
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod imp {
    use std::net::Ipv4Addr;
    pub fn local_ipv4s_with_prefix() -> Vec<(Ipv4Addr, u8)> { Vec::new() }
    pub fn pid_alive(_pid: u32) -> bool { false }
    pub fn spawn_detached(exe: &std::path::Path, args: &[String]) -> Result<(), String> {
        std::process::Command::new(exe).args(args).spawn().map(|_| ()).map_err(|e| e.to_string())
    }
}

pub use imp::*;
