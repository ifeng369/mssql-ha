//! 宿主机网卡枚举：Win32 GetAdaptersAddresses / Linux getifaddrs；不调用 PowerShell/sh。

#[cfg(windows)]
mod imp {
    use std::net::Ipv4Addr;
    use windows::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_MULTICAST,
        GET_ADAPTERS_ADDRESSES_FLAGS,
    };
    use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};

    pub fn local_ipv4s_with_prefix() -> Vec<(Ipv4Addr, u8)> {
        let mut size = 0u32;
        let flags = GET_ADAPTERS_ADDRESSES_FLAGS(GAA_FLAG_SKIP_ANYCAST.0 | GAA_FLAG_SKIP_MULTICAST.0);
        let flags = GET_ADAPTERS_ADDRESSES_FLAGS(flags.0 | windows::Win32::NetworkManagement::IpHelper::GAA_FLAG_INCLUDE_PREFIX.0);
        unsafe {
            let _ = GetAdaptersAddresses(AF_INET.0 as u32, flags, None, None, &mut size);
        }
        if size == 0 { return Vec::new(); }
        let mut buf = vec![0u8; size as usize];
        let ret = unsafe {
            GetAdaptersAddresses(AF_INET.0 as u32, flags, None, Some(buf.as_mut_ptr() as *mut _), &mut size)
        };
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

    pub fn detached_command(exe: &std::path::Path) -> std::process::Command {
        use std::os::windows::process::CommandExt;
        let mut c = std::process::Command::new(exe);
        const DETACHED_PROCESS: u32 = 0x00000008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x00000200;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        c.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
        c
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::net::Ipv4Addr;

    pub fn local_ipv4s_with_prefix() -> Vec<(Ipv4Addr, u8)> {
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

    pub fn detached_command(exe: &std::path::Path) -> std::process::Command {
        std::process::Command::new(exe)
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod imp {
    use std::net::Ipv4Addr;
    pub fn local_ipv4s_with_prefix() -> Vec<(Ipv4Addr, u8)> { Vec::new() }
    pub fn detached_command(exe: &std::path::Path) -> std::process::Command { std::process::Command::new(exe) }
}

pub use imp::*;
