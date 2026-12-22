//! 系统原生能力封装：Windows 走 Win32/COM API，Linux 走 netlink/DBus，不调用 PowerShell/cmd/reg/netsh/sc/ip/systemctl。
//! 容器运行时仍使用 podman/docker CLI（由 mssql.rs 直接调用）。

#[cfg(windows)]
mod imp {
    use std::net::Ipv4Addr;
    use std::path::Path;
    use windows::core::{PCWSTR, PWSTR, BSTR};
    use windows::Win32::Foundation::{
        VARIANT_BOOL, ERROR_OBJECT_ALREADY_EXISTS,
    };
    use windows::Win32::NetworkManagement::IpHelper::{
        CreateUnicastIpAddressEntry, DeleteUnicastIpAddressEntry, FreeMibTable, GetAdaptersAddresses,
        GetUnicastIpAddressTable, InitializeUnicastIpAddressEntry, GAA_FLAG_SKIP_ANYCAST,
        GAA_FLAG_SKIP_MULTICAST, MIB_UNICASTIPADDRESS_ROW, MIB_UNICASTIPADDRESS_TABLE,
    };
    use windows::Win32::NetworkManagement::Ndis::NET_LUID_LH;
    use windows::Win32::NetworkManagement::WindowsFirewall::{
        INetFwPolicy2, INetFwRule, INetFwRules, NetFwPolicy2, NetFwRule, NET_FW_ACTION_ALLOW,
        NET_FW_IP_PROTOCOL_TCP, NET_FW_IP_PROTOCOL_UDP, NET_FW_PROFILE2_ALL, NET_FW_RULE_DIR_IN,
    };
    use windows::Win32::Networking::WinSock::{
        IpDadStatePreferred, IpPrefixOriginManual, IpSuffixOriginManual, AF_INET, IN_ADDR, IN_ADDR_0,
        SOCKADDR_IN, SOCKADDR_INET,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::System::Services::{
        ChangeServiceConfig2W, CloseServiceHandle, ControlService, CreateServiceW, DeleteService,
        EnumServicesStatusExW, OpenSCManagerW, OpenServiceW, QueryServiceStatusEx, StartServiceW,
        ENUM_SERVICE_STATUS_PROCESSW, SC_ACTION, SC_ACTION_RESTART, SC_ENUM_PROCESS_INFO,
        SC_HANDLE, SC_MANAGER_CONNECT, SC_MANAGER_ENUMERATE_SERVICE, SC_STATUS_PROCESS_INFO,
        SERVICE_ALL_ACCESS, SERVICE_AUTO_START, SERVICE_CONFIG_FAILURE_ACTIONS,
        SERVICE_CONFIG_FAILURE_ACTIONS_FLAG, SERVICE_CONTROL_STOP, SERVICE_ERROR_NORMAL,
        SERVICE_FAILURE_ACTIONSW, SERVICE_FAILURE_ACTIONS_FLAG, SERVICE_QUERY_STATUS,
        SERVICE_RUNNING, SERVICE_START, SERVICE_STATE_ALL, SERVICE_STATUS,
        SERVICE_STATUS_PROCESS, SERVICE_STOP, SERVICE_STOPPED, SERVICE_WIN32,
        SERVICE_WIN32_OWN_PROCESS,
    };
    use winreg::enums::{HKEY_LOCAL_MACHINE, KEY_READ};
    use winreg::RegKey;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn pcwstr(s: &[u16]) -> PCWSTR {
        PCWSTR(s.as_ptr())
    }

    unsafe fn pwstr_string(p: PWSTR) -> String {
        if p.0.is_null() { return String::new(); }
        p.to_string().unwrap_or_default()
    }

    fn ipv4_from_sockaddr(sa: &windows::Win32::Networking::WinSock::SOCKET_ADDRESS) -> Option<Ipv4Addr> {
        if sa.lpSockaddr.is_null() { return None; }
        unsafe {
            let s = &*(sa.lpSockaddr as *const SOCKADDR_IN);
            if s.sin_family != AF_INET { return None; }
            Some(Ipv4Addr::from(s.sin_addr.S_un.S_addr.to_ne_bytes()))
        }
    }

    #[derive(Clone, Copy)]
    struct Adapter {
        if_index: u32,
        luid: NET_LUID_LH,
        ips: [Option<(Ipv4Addr, u8)>; 16],
        ip_count: usize,
    }

    fn adapters() -> Vec<Adapter> {
        let mut size = 0u32;
        let flags = windows::Win32::NetworkManagement::IpHelper::GET_ADAPTERS_ADDRESSES_FLAGS(
            GAA_FLAG_SKIP_ANYCAST.0 | GAA_FLAG_SKIP_MULTICAST.0,
        );
        let flags = windows::Win32::NetworkManagement::IpHelper::GET_ADAPTERS_ADDRESSES_FLAGS(
            flags.0 | windows::Win32::NetworkManagement::IpHelper::GAA_FLAG_INCLUDE_PREFIX.0,
        );
        unsafe {
            let _ = GetAdaptersAddresses(AF_INET.0 as u32, flags, None, None, &mut size);
        }
        if size == 0 { return Vec::new(); }
        let mut buf = vec![0u8; size as usize];
        let ret = unsafe {
            GetAdaptersAddresses(
                AF_INET.0 as u32,
                flags,
                None,
                Some(buf.as_mut_ptr() as *mut _),
                &mut size,
            )
        };
        if ret != 0 { return Vec::new(); }
        let mut out = Vec::new();
        unsafe {
            let mut p = buf.as_ptr() as *const windows::Win32::NetworkManagement::IpHelper::IP_ADAPTER_ADDRESSES_LH;
            while !p.is_null() {
                let a = &*p;
                let if_index = a.Anonymous1.Anonymous.IfIndex;
                let mut ips = [None; 16];
                let mut n = 0usize;
                let mut u = a.FirstUnicastAddress;
                while !u.is_null() && n < ips.len() {
                    let ua = &*u;
                    if let Some(ip) = ipv4_from_sockaddr(&ua.Address) {
                        ips[n] = Some((ip, ua.OnLinkPrefixLength));
                        n += 1;
                    }
                    u = ua.Next;
                }
                out.push(Adapter { if_index, luid: a.Luid, ips, ip_count: n });
                p = a.Next;
            }
        }
        out
    }

    #[cfg(test)]
    pub fn local_ipv4s_with_prefix() -> Vec<(Ipv4Addr, u8)> {
        adapters().into_iter().flat_map(|a| a.ips.into_iter().take(a.ip_count).flatten())
            .filter(|(ip, _)| !ip.is_loopback()).collect()
    }

    fn mask_to_prefix(mask: &str) -> u8 {
        let Ok(ip) = mask.trim().parse::<Ipv4Addr>() else { return 24; };
        let bits = u32::from(ip);
        bits.leading_ones() as u8
    }

    fn adapter_for_primary() -> Option<Adapter> {
        let primary = crate::rpc::local_ip();
        if let Ok(ip) = primary.parse::<Ipv4Addr>() {
            if let Some(a) = adapters().into_iter().find(|a| a.ips.iter().take(a.ip_count).flatten().any(|(x, _)| *x == ip)) {
                return Some(a);
            }
        }
        adapters().into_iter().find(|a| a.ip_count > 0)
    }

    fn vip_exists_preferred(vip: Ipv4Addr, if_index: u32) -> bool {
        unsafe {
            let mut table: *mut MIB_UNICASTIPADDRESS_TABLE = std::ptr::null_mut();
            let ret = GetUnicastIpAddressTable(AF_INET, &mut table);
            if ret.0 != 0 || table.is_null() { return false; }
            let n = (*table).NumEntries as usize;
            let rows = std::slice::from_raw_parts(
                std::ptr::addr_of!((*table).Table) as *const MIB_UNICASTIPADDRESS_ROW, n);
            let found = rows.iter().any(|r| {
                r.InterfaceIndex == if_index
                    && Ipv4Addr::from(r.Address.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes()) == vip
                    && r.DadState == IpDadStatePreferred
            });
            FreeMibTable(table as *const core::ffi::c_void);
            found
        }
    }

    fn api_bind_vip(vip: &str, mask: &str) -> Result<String, String> {
        let vip_ip: Ipv4Addr = vip.trim().parse().map_err(|_| "VIP 不是合法 IPv4".to_string())?;
        if vip_ip.is_loopback() || vip_ip.is_broadcast() { return Err("VIP 不能是回环或广播地址".into()); }
        let Some(ad) = adapter_for_primary() else { return Err("无法找到本机主 IP 所在接口".into()); };
        if vip_exists_preferred(vip_ip, ad.if_index) {
            return Ok(format!("VIP {} 已绑定在接口 {}", vip_ip, ad.if_index));
        }
        // 清理残留的非 Preferred/其它接口同地址项，避免误判“已存在”却不生效
        let _ = api_unbind_vip(vip);
        let prefix = mask_to_prefix(mask);
        let mut row = MIB_UNICASTIPADDRESS_ROW::default();
        unsafe { InitializeUnicastIpAddressEntry(&mut row); }
        row.InterfaceLuid = ad.luid;
        row.InterfaceIndex = ad.if_index;
        let mut sin = SOCKADDR_IN::default();
        sin.sin_family = AF_INET;
        sin.sin_addr = IN_ADDR { S_un: IN_ADDR_0 { S_addr: u32::from_ne_bytes(vip_ip.octets()) } };
        row.Address = SOCKADDR_INET { Ipv4: sin };
        row.PrefixOrigin = IpPrefixOriginManual;
        row.SuffixOrigin = IpSuffixOriginManual;
        row.OnLinkPrefixLength = prefix;
        row.ValidLifetime = u32::MAX;
        row.PreferredLifetime = u32::MAX;
        row.SkipAsSource = true;
        row.DadState = IpDadStatePreferred;
        let mut ret = unsafe { CreateUnicastIpAddressEntry(&row) };
        if ret == ERROR_OBJECT_ALREADY_EXISTS {
            let _ = api_unbind_vip(vip);
            ret = unsafe { CreateUnicastIpAddressEntry(&row) };
        }
        if ret.0 != 0 {
            return Err(format!("CreateUnicastIpAddressEntry 失败：Win32 错误 {}", ret.0));
        }
        for _ in 0..30 {
            if vip_exists_preferred(vip_ip, ad.if_index) {
                return Ok(format!("已绑定 VIP {} 到接口 {}", vip_ip, ad.if_index));
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        Err(format!("VIP {} 未绑定到接口或未进入 Preferred 状态", vip_ip))
    }

    fn api_unbind_vip(vip: &str) -> Result<String, String> {
        let vip_ip: Ipv4Addr = vip.trim().parse().map_err(|_| "VIP 不是合法 IPv4".to_string())?;
        let mut removed = 0usize;
        unsafe {
            let mut table: *mut MIB_UNICASTIPADDRESS_TABLE = std::ptr::null_mut();
            let ret = GetUnicastIpAddressTable(AF_INET, &mut table);
            if ret.0 != 0 || table.is_null() { return Err(format!("GetUnicastIpAddressTable 失败：{}", ret.0)); }
            let n = (*table).NumEntries as usize;
            let rows = std::slice::from_raw_parts(
                std::ptr::addr_of!((*table).Table) as *const MIB_UNICASTIPADDRESS_ROW, n);
            let targets: Vec<MIB_UNICASTIPADDRESS_ROW> = rows.iter()
                .filter(|r| r.Address.Ipv4.sin_family == AF_INET
                    && Ipv4Addr::from(r.Address.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes()) == vip_ip)
                .copied().collect();
            FreeMibTable(table as *const core::ffi::c_void);
            for r in targets {
                let err = DeleteUnicastIpAddressEntry(&r);
                if err.0 == 0 { removed += 1; }
                else if removed == 0 { return Err(format!("DeleteUnicastIpAddressEntry 失败：Win32 错误 {}", err.0)); }
            }
        }
        if removed == 0 { Ok(format!("VIP {} 不存在（无需解绑）", vip_ip)) }
        else { Ok(format!("已解绑 VIP {}（{} 个地址项）", vip_ip, removed)) }
    }

    fn api_list_sql_services() -> Result<Vec<String>, String> {
        unsafe {
            let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT | SC_MANAGER_ENUMERATE_SERVICE)
                .map_err(|e| format!("打开 SCM 失败：{}", e))?;
            let mut buf = vec![0u8; 256 * 1024];
            let mut needed = 0u32;
            let mut returned = 0u32;
            let res = EnumServicesStatusExW(
                scm, SC_ENUM_PROCESS_INFO, SERVICE_WIN32, SERVICE_STATE_ALL,
                Some(&mut buf), &mut needed, &mut returned, None, PCWSTR::null());
            let _ = CloseServiceHandle(scm);
            if let Err(e) = res {
                if e.code().0 as u32 != 234 { return Err(format!("枚举服务失败：{}", e)); }
            }
            let ptr = buf.as_ptr() as *const ENUM_SERVICE_STATUS_PROCESSW;
            let mut out = Vec::new();
            for i in 0..(returned as usize) {
                let s = pwstr_string((*ptr.add(i)).lpServiceName);
                let up = s.to_ascii_uppercase();
                if up == "MSSQLSERVER" || up.starts_with("MSSQL$") { out.push(s); }
            }
            out.sort();
            Ok(out)
        }
    }

    fn service_state(svc: SC_HANDLE) -> Result<SERVICE_STATUS_PROCESS, String> {
        unsafe {
            let mut buf = [0u8; std::mem::size_of::<SERVICE_STATUS_PROCESS>() + 16];
            let mut needed = 0u32;
            QueryServiceStatusEx(svc, SC_STATUS_PROCESS_INFO, Some(&mut buf), &mut needed)
                .map_err(|e| format!("查询服务状态失败：{}", e))?;
            Ok(*(buf.as_ptr() as *const SERVICE_STATUS_PROCESS))
        }
    }

    fn api_restart_service(name: &str) -> Result<(), String> {
        let wname = wide(name);
        unsafe {
            let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT)
                .map_err(|e| format!("打开 SCM 失败：{}", e))?;
            let svc = OpenServiceW(scm, pcwstr(&wname), SERVICE_STOP | SERVICE_START | SERVICE_QUERY_STATUS)
                .map_err(|e| { let _ = CloseServiceHandle(scm); format!("打开服务 {} 失败：{}", name, e) })?;
            let mut status = SERVICE_STATUS::default();
            let _ = ControlService(svc, SERVICE_CONTROL_STOP, &mut status);
            let mut stopped = false;
            for _ in 0..120 {
                match service_state(svc) {
                    Ok(p) if p.dwCurrentState == SERVICE_STOPPED => { stopped = true; break; }
                    Ok(_) => std::thread::sleep(std::time::Duration::from_millis(500)),
                    Err(_) => break,
                }
            }
            if !stopped {
                let _ = CloseServiceHandle(svc);
                let _ = CloseServiceHandle(scm);
                return Err(format!("服务 {} 停止超时", name));
            }
            if let Err(e) = StartServiceW(svc, None) {
                if e.code().0 as u32 != 1056 {
                    let _ = CloseServiceHandle(svc);
                    let _ = CloseServiceHandle(scm);
                    return Err(format!("启动服务 {} 失败：{}", name, e));
                }
            }
            let mut running = false;
            for _ in 0..120 {
                match service_state(svc) {
                    Ok(p) if p.dwCurrentState == SERVICE_RUNNING => { running = true; break; }
                    Ok(_) => std::thread::sleep(std::time::Duration::from_millis(500)),
                    Err(_) => break,
                }
            }
            let _ = CloseServiceHandle(svc);
            let _ = CloseServiceHandle(scm);
            if running { Ok(()) } else { Err(format!("服务 {} 启动超时", name)) }
        }
    }

    /// 进程崩溃或被终止后由 SCM 自动拉起，首次 5s、随后 10s / 30s。
    fn apply_service_recovery(svc: SC_HANDLE) -> Result<(), String> {
        let actions = [
            SC_ACTION { Type: SC_ACTION_RESTART, Delay: 5000 },
            SC_ACTION { Type: SC_ACTION_RESTART, Delay: 10000 },
            SC_ACTION { Type: SC_ACTION_RESTART, Delay: 30000 },
        ];
        let fa = SERVICE_FAILURE_ACTIONSW {
            dwResetPeriod: 86400,
            cActions: actions.len() as u32,
            lpsaActions: actions.as_ptr() as *mut SC_ACTION,
            ..Default::default()
        };
        let flag = SERVICE_FAILURE_ACTIONS_FLAG { fFailureActionsOnNonCrashFailures: windows::core::BOOL(1) };
        unsafe {
            ChangeServiceConfig2W(svc, SERVICE_CONFIG_FAILURE_ACTIONS, Some(&fa as *const _ as *const _))
                .map_err(|e| format!("{}", e))?;
            ChangeServiceConfig2W(svc, SERVICE_CONFIG_FAILURE_ACTIONS_FLAG, Some(&flag as *const _ as *const _))
                .map_err(|e| format!("{}", e))?;
        }
        Ok(())
    }

    fn api_service_install(name: &str, display: &str, exe: &str, port: u16, data_dir: &str) -> Result<(), String> {
        let wname = wide(name);
        let wdisplay = wide(display);
        let bin = format!("\"{}\" serve --port {} --data-dir \"{}\"", exe, port, data_dir);
        let wbin = wide(&bin);
        unsafe {
            let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), windows::Win32::System::Services::SC_MANAGER_ALL_ACCESS)
                .map_err(|e| format!("打开 SCM 失败（需管理员权限）：{}", e))?;
            if let Ok(old) = OpenServiceW(scm, pcwstr(&wname), SERVICE_STOP | SERVICE_QUERY_STATUS | 0x00010000) {
                let mut ss = SERVICE_STATUS::default();
                let _ = ControlService(old, SERVICE_CONTROL_STOP, &mut ss);
                std::thread::sleep(std::time::Duration::from_millis(500));
                let _ = DeleteService(old);
                let _ = CloseServiceHandle(old);
            }
            let svc = CreateServiceW(
                scm, pcwstr(&wname), pcwstr(&wdisplay), SERVICE_ALL_ACCESS,
                SERVICE_WIN32_OWN_PROCESS, SERVICE_AUTO_START, SERVICE_ERROR_NORMAL,
                pcwstr(&wbin), PCWSTR::null(), None, PCWSTR::null(), PCWSTR::null(), PCWSTR::null())
                .map_err(|e| { let _ = CloseServiceHandle(scm); format!("创建 Windows 服务失败：{}", e) })?;
            if let Err(e) = apply_service_recovery(svc) {
                eprintln!("配置服务自动重启失败：{}", e);
            }
            let start = StartServiceW(svc, None);
            let _ = CloseServiceHandle(svc);
            let _ = CloseServiceHandle(scm);
            if let Err(e) = start {
                if e.code().0 as u32 != 1056 { return Err(format!("启动 Windows 服务失败：{}", e)); }
            }
            Ok(())
        }
    }

    fn api_service_uninstall(name: &str) -> Result<(), String> {
        let wname = wide(name);
        unsafe {
            let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT)
                .map_err(|e| format!("打开 SCM 失败（需管理员权限）：{}", e))?;
            let svc = OpenServiceW(scm, pcwstr(&wname), SERVICE_STOP | SERVICE_QUERY_STATUS | 0x00010000)
                .map_err(|e| { let _ = CloseServiceHandle(scm); format!("打开服务 {} 失败：{}", name, e) })?;
            let mut ss = SERVICE_STATUS::default();
            let _ = ControlService(svc, SERVICE_CONTROL_STOP, &mut ss);
            let _ = DeleteService(svc).map_err(|e| format!("删除 Windows 服务失败：{}", e));
            let _ = CloseServiceHandle(svc);
            let _ = CloseServiceHandle(scm);
            Ok(())
        }
    }

    fn api_firewall_ensure_proto(name: &str, port: u16, udp: bool) -> Result<(), String> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let policy: INetFwPolicy2 = CoCreateInstance(&NetFwPolicy2, None, CLSCTX_ALL)
                .map_err(|e| format!("创建防火墙策略对象失败：{}", e))?;
            let rules: INetFwRules = policy.Rules().map_err(|e| format!("读取防火墙规则失败：{}", e))?;
            let _ = rules.Remove(&BSTR::from(name));
            let rule: INetFwRule = CoCreateInstance(&NetFwRule, None, CLSCTX_ALL)
                .map_err(|e| format!("创建防火墙规则对象失败：{}", e))?;
            rule.SetName(&BSTR::from(name)).map_err(|e| e.to_string())?;
            rule.SetDescription(&BSTR::from(if udp { "MssqlHA allow UDP" } else { "MssqlHA allow TCP" })).map_err(|e| e.to_string())?;
            rule.SetProtocol(if udp { NET_FW_IP_PROTOCOL_UDP.0 } else { NET_FW_IP_PROTOCOL_TCP.0 }).map_err(|e| e.to_string())?;
            rule.SetLocalPorts(&BSTR::from(port.to_string())).map_err(|e| e.to_string())?;
            rule.SetDirection(NET_FW_RULE_DIR_IN).map_err(|e| e.to_string())?;
            rule.SetProfiles(NET_FW_PROFILE2_ALL.0).map_err(|e| e.to_string())?;
            rule.SetAction(NET_FW_ACTION_ALLOW).map_err(|e| e.to_string())?;
            rule.SetEnabled(VARIANT_BOOL(-1)).map_err(|e| e.to_string())?;
            rules.Add(&rule).map_err(|e| format!("添加防火墙规则失败：{}", e))?;
            Ok(())
        }
    }

    fn api_firewall_delete(name: &str) -> Result<(), String> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let policy: INetFwPolicy2 = CoCreateInstance(&NetFwPolicy2, None, CLSCTX_ALL)
                .map_err(|e| format!("创建防火墙策略对象失败：{}", e))?;
            let rules = policy.Rules().map_err(|e| e.to_string())?;
            let _ = rules.Remove(&BSTR::from(name));
            Ok(())
        }
    }

    fn reg_path(path: &str) -> &str {
        path.trim_start_matches("HKLM\\").trim_start_matches("HKEY_LOCAL_MACHINE\\").trim_start_matches("HKLM\\")
    }

    fn api_reg_get_sz(path: &str, value: &str) -> Option<String> {
        let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
        let key = hklm.open_subkey_with_flags(reg_path(path), KEY_READ).ok()?;
        key.get_value::<String, _>(value).ok()
    }

    fn api_reg_get_dword(path: &str, value: &str) -> Option<u32> {
        let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
        let key = hklm.open_subkey_with_flags(reg_path(path), KEY_READ).ok()?;
        key.get_value::<u32, _>(value).ok()
    }

    fn api_reg_set_sz(path: &str, value: &str, data: &str) -> Result<(), String> {
        let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
        let (key, _) = hklm.create_subkey(reg_path(path)).map_err(|e| format!("打开/创建注册表项 {} 失败：{}", path, e))?;
        key.set_value(value, &data.to_string()).map_err(|e| format!("写注册表 {}\\{} 失败：{}", path, value, e))
    }

    fn api_reg_set_dword(path: &str, value: &str, data: u32) -> Result<(), String> {
        let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
        let (key, _) = hklm.create_subkey(reg_path(path)).map_err(|e| format!("打开/创建注册表项 {} 失败：{}", path, e))?;
        key.set_value(value, &data).map_err(|e| format!("写注册表 {}\\{} 失败：{}", path, value, e))
    }

    fn api_detached_command(exe: &Path, args: &[String]) -> std::process::Command {
        use std::os::windows::process::CommandExt;
        let mut c = std::process::Command::new(exe);
        c.args(args);
        c.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        const DETACHED_PROCESS: u32 = 0x00000008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x00000200;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        c.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
        c
    }

    fn run_ps(script: &str) -> Result<String, String> {
        use std::os::windows::process::CommandExt;
        let mut c = std::process::Command::new("powershell");
        c.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", script]);
        c.creation_flags(0x08000000);
        let out = c.output().map_err(|e| format!("PowerShell 启动失败：{}", e))?;
        let so = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let se = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if out.status.success() { Ok(so) } else if !se.is_empty() { Err(se) } else { Err(so) }
    }

    fn run_cli(prog: &str, args: &[&str]) -> Result<String, String> {
        use std::os::windows::process::CommandExt;
        let mut c = std::process::Command::new(prog);
        c.args(args);
        c.creation_flags(0x08000000);
        let out = c.output().map_err(|e| format!("{} 启动失败：{}", prog, e))?;
        let so = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let se = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if out.status.success() { Ok(so) } else if !se.is_empty() { Err(se) } else { Err(so) }
    }

    pub fn bind_vip(vip: &str, mask: &str) -> Result<String, String> {
        match api_bind_vip(vip, mask) {
            Ok(v) => Ok(v),
            Err(api_err) => crate::net::legacy_bind_vip(vip, mask)
                .map_err(|cli_err| format!("接口失败：{}；CLI 兜底失败：{}", api_err, cli_err)),
        }
    }
    pub fn unbind_vip(vip: &str) -> Result<String, String> {
        match api_unbind_vip(vip) {
            Ok(v) => Ok(v),
            Err(api_err) => crate::net::legacy_unbind_vip(vip)
                .map_err(|cli_err| format!("接口失败：{}；CLI 兜底失败：{}", api_err, cli_err)),
        }
    }

    fn legacy_list_sql_services() -> Result<Vec<String>, String> {
        if let Ok(out) = run_ps("(Get-Service 'MSSQL*').Name") {
            let mut v: Vec<String> = out.lines().map(|l| l.trim().to_string()).filter(|s| {
                let u = s.to_ascii_uppercase(); u == "MSSQLSERVER" || u.starts_with("MSSQL$")
            }).collect();
            v.sort(); v.dedup();
            return Ok(v);
        }
        let out = run_cli("sc.exe", &["query", "type=", "service", "state=", "all"])?;
        let mut v: Vec<String> = out.lines().filter_map(|l| l.trim().strip_prefix("SERVICE_NAME:").map(|s| s.trim().to_string())).filter(|s| {
            let u = s.to_ascii_uppercase(); u == "MSSQLSERVER" || u.starts_with("MSSQL$")
        }).collect();
        v.sort(); v.dedup(); Ok(v)
    }
    pub fn list_sql_services() -> Result<Vec<String>, String> {
        match api_list_sql_services() {
            Ok(v) if !v.is_empty() => Ok(v),
            Ok(_) => legacy_list_sql_services(),
            Err(e) => legacy_list_sql_services().map_err(|c| format!("接口失败：{}；CLI 兜底失败：{}", e, c)),
        }
    }

    fn legacy_restart_service(name: &str) -> Result<(), String> {
        let script = format!("Restart-Service '{}' -Force", name.replace('\'', "''"));
        if run_ps(&script).is_ok() { return Ok(()); }
        let _ = run_cli("sc.exe", &["stop", name]);
        std::thread::sleep(std::time::Duration::from_millis(800));
        run_cli("sc.exe", &["start", name]).map(|_| ())
    }
    pub fn restart_service(name: &str) -> Result<(), String> {
        match api_restart_service(name) {
            Ok(()) => Ok(()),
            Err(e) => legacy_restart_service(name).map_err(|c| format!("接口失败：{}；CLI 兜底失败：{}", e, c)),
        }
    }

    fn legacy_service_install(name: &str, display: &str, exe: &str, port: u16, data_dir: &str) -> Result<(), String> {
        let bin = format!("\"{}\" serve --port {} --data-dir \"{}\"", exe, port, data_dir);
        let _ = run_cli("sc.exe", &["stop", name]);
        let _ = run_cli("sc.exe", &["delete", name]);
        run_cli("sc.exe", &["create", name, "binPath=", &bin, "start=", "auto", "DisplayName=", display])?;
        let _ = run_cli("sc.exe", &["failure", name, "reset=", "86400", "actions=", "restart/5000/restart/10000/restart/30000"]);
        let _ = run_cli("sc.exe", &["failureflag", name, "1"]);
        run_cli("sc.exe", &["start", name]).map(|_| ())
    }
    pub fn service_install(name: &str, display: &str, exe: &str, port: u16, data_dir: &str) -> Result<(), String> {
        match api_service_install(name, display, exe, port, data_dir) {
            Ok(()) => Ok(()),
            Err(e) => legacy_service_install(name, display, exe, port, data_dir)
                .map_err(|c| format!("接口失败：{}；CLI 兜底失败：{}", e, c)),
        }
    }
    fn legacy_service_uninstall(name: &str) -> Result<(), String> {
        let _ = run_cli("sc.exe", &["stop", name]);
        run_cli("sc.exe", &["delete", name]).map(|_| ())
    }
    pub fn service_uninstall(name: &str) -> Result<(), String> {
        match api_service_uninstall(name) {
            Ok(()) => Ok(()),
            Err(e) => legacy_service_uninstall(name).map_err(|c| format!("接口失败：{}；CLI 兜底失败：{}", e, c)),
        }
    }

    fn legacy_firewall_ensure_proto(name: &str, port: u16, udp: bool) -> Result<(), String> {
        let _ = run_cli("netsh", &["advfirewall", "firewall", "delete", "rule", &format!("name={}", name)]);
        run_cli("netsh", &["advfirewall", "firewall", "add", "rule", &format!("name={}", name), "dir=in", "action=allow", if udp { "protocol=UDP" } else { "protocol=TCP" }, &format!("localport={}", port)])
            .map(|_| ())
    }
    pub fn firewall_ensure(name: &str, port: u16) -> Result<(), String> {
        match api_firewall_ensure_proto(name, port, false) {
            Ok(()) => Ok(()),
            Err(e) => legacy_firewall_ensure_proto(name, port, false).map_err(|c| format!("接口失败：{}；CLI 兜底失败：{}", e, c)),
        }
    }
    pub fn firewall_ensure_udp(name: &str, port: u16) -> Result<(), String> {
        match api_firewall_ensure_proto(name, port, true) {
            Ok(()) => Ok(()),
            Err(e) => legacy_firewall_ensure_proto(name, port, true).map_err(|c| format!("接口失败：{}；CLI 兜底失败：{}", e, c)),
        }
    }
    pub fn firewall_delete(name: &str) -> Result<(), String> {
        match api_firewall_delete(name) {
            Ok(()) => Ok(()),
            Err(e) => run_cli("netsh", &["advfirewall", "firewall", "delete", "rule", &format!("name={}", name)])
                .map(|_| ()).map_err(|c| format!("接口失败：{}；CLI 兜底失败：{}", e, c)),
        }
    }

    fn legacy_reg_query(path: &str, value: &str) -> Option<String> {
        let out = run_cli("reg", &["query", path, "/v", value]).ok()?;
        for line in out.lines() {
            if line.trim().starts_with(value) {
                let rest = line.split("REG_").nth(1)?;
                if let Some(pos) = rest.find(char::is_whitespace) {
                    return Some(rest[pos..].trim().to_string());
                }
            }
        }
        None
    }
    pub fn reg_get_sz(path: &str, value: &str) -> Option<String> {
        api_reg_get_sz(path, value).or_else(|| legacy_reg_query(path, value))
    }
    pub fn reg_get_dword(path: &str, value: &str) -> Option<u32> {
        if let Some(v) = api_reg_get_dword(path, value) { return Some(v); }
        let s = legacy_reg_query(path, value)?;
        let s = s.trim();
        if let Some(h) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
            u32::from_str_radix(h, 16).ok()
        } else { s.parse().ok() }
    }
    fn legacy_reg_set(path: &str, value: &str, ty: &str, data: &str) -> Result<(), String> {
        run_cli("reg", &["add", path, "/v", value, "/t", ty, "/d", data, "/f"]).map(|_| ())
    }
    pub fn reg_set_sz(path: &str, value: &str, data: &str) -> Result<(), String> {
        match api_reg_set_sz(path, value, data) {
            Ok(()) => Ok(()),
            Err(e) => legacy_reg_set(path, value, "REG_SZ", data).map_err(|c| format!("接口失败：{}；CLI 兜底失败：{}", e, c)),
        }
    }
    pub fn reg_set_dword(path: &str, value: &str, data: u32) -> Result<(), String> {
        match api_reg_set_dword(path, value, data) {
            Ok(()) => Ok(()),
            Err(e) => legacy_reg_set(path, value, "REG_DWORD", &data.to_string()).map_err(|c| format!("接口失败：{}；CLI 兜底失败：{}", e, c)),
        }
    }

    pub fn spawn_detached(exe: &Path, args: &[String]) -> Result<(), String> {
        match api_detached_command(exe, args).spawn() {
            Ok(_) => Ok(()),
            Err(api_err) => {
                let mut c = std::process::Command::new("cmd.exe");
                c.args(["/c", "start", ""]).arg(exe).args(args);
                c.spawn().map(|_| ()).map_err(|cli_err| format!("拉起失败（接口：{}；cmd 兜底：{}）", api_err, cli_err))
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::net::Ipv4Addr;
    use std::process::Command;

    #[allow(dead_code)]
    fn legacy_local_ipv4s() -> Vec<(Ipv4Addr, u8)> {
        let out = Command::new("sh")
            .args(["-c", "ip -4 -o addr show 2>/dev/null; hostname -I 2>/dev/null"])
            .output().ok();
        let Some(out) = out else { return Vec::new(); };
        let mut res: Vec<(Ipv4Addr, u8)> = Vec::new();
        let text = String::from_utf8_lossy(&out.stdout);
        for tok in text.split_whitespace() {
            let t = tok.trim().trim_end_matches('/');
            let (ip_s, plen_s) = t.split_once('/').map(|(a, b)| (a, Some(b))).unwrap_or((t, None));
            if let Ok(ip) = ip_s.parse::<Ipv4Addr>() {
                let plen = plen_s.and_then(|x| x.parse::<u8>().ok()).unwrap_or(24);
                if !ip.is_loopback() && !(ip.octets()[0] == 169 && ip.octets()[1] == 254) && !res.iter().any(|(x, _)| *x == ip) {
                    res.push((ip, plen));
                }
            }
        }
        res.sort();
        res
    }

    #[allow(dead_code)]
    pub fn local_ipv4s_with_prefix() -> Vec<(Ipv4Addr, u8)> {
        let v = linux_net::local_ipv4s_with_prefix();
        if !v.is_empty() { v } else { legacy_local_ipv4s() }
    }
    #[allow(dead_code)]
    pub fn local_ipv4s() -> Vec<String> { local_ipv4s_with_prefix().into_iter().map(|(ip, _)| ip.to_string()).collect() }
    pub fn primary_ipv4() -> Option<String> { linux_net::primary_ipv4() }
    pub fn bind_vip(vip: &str, mask: &str) -> Result<String, String> {
        match linux_net::bind_vip(vip, mask) {
            Ok(v) => Ok(v),
            Err(api_err) => crate::net::legacy_bind_vip(vip, mask)
                .map_err(|cli_err| format!("接口失败：{}；CLI 兜底失败：{}", api_err, cli_err)),
        }
    }
    pub fn unbind_vip(vip: &str) -> Result<String, String> {
        match linux_net::unbind_vip(vip) {
            Ok(v) => Ok(v),
            Err(api_err) => crate::net::legacy_unbind_vip(vip)
                .map_err(|cli_err| format!("接口失败：{}；CLI 兜底失败：{}", api_err, cli_err)),
        }
    }
    pub fn list_sql_services() -> Result<Vec<String>, String> { Ok(vec!["mssql-server".into()]) }
    pub fn restart_service(name: &str) -> Result<(), String> {
        match dbus_systemd::call_unit("RestartUnit", name) {
            Ok(()) => Ok(()),
            Err(api_err) => Command::new("systemctl").args(["restart", name]).status()
                .map_err(|e| format!("接口失败：{}；systemctl 兜底失败：{}", api_err, e))
                .and_then(|s| if s.success() { Ok(()) } else { Err(format!("接口失败：{}；systemctl restart 失败", api_err)) }),
        }
    }
    #[allow(dead_code)]
    pub fn stop_service(name: &str) -> Result<(), String> {
        match dbus_systemd::call_unit("StopUnit", name) {
            Ok(()) => Ok(()),
            Err(api_err) => Command::new("systemctl").args(["stop", name]).status()
                .map_err(|e| format!("接口失败：{}；systemctl 兜底失败：{}", api_err, e))
                .and_then(|s| if s.success() { Ok(()) } else { Err(format!("接口失败：{}；systemctl stop 失败", api_err)) }),
        }
    }
    pub fn service_install(name: &str, display: &str, exe: &str, port: u16, data_dir: &str) -> Result<(), String> {
        let unit_path = format!("/etc/systemd/system/{}.service", name);
        let unit = format!(
            "[Unit]\nDescription={}\nAfter=network.target\n\n[Service]\nType=simple\nExecStart=\"{}\" serve --port {} --data-dir \"{}\"\nRestart=on-failure\nRestartSec=3\n\n[Install]\nWantedBy=multi-user.target\n",
            display, exe, port, data_dir);
        std::fs::write(&unit_path, unit).map_err(|e| format!("写 systemd 单元失败（需 root 权限）：{}", e))?;
        let api_res = (|| -> Result<(), String> {
            dbus_systemd::reload()?;
            dbus_systemd::enable_unit(name)?;
            let _ = dbus_systemd::call_unit("StartUnit", name);
            Ok(())
        })();
        if let Err(api_err) = api_res {
            let unit_name = format!("{}.service", name);
            let st1 = Command::new("systemctl").args(["daemon-reload"]).status();
            let st2 = Command::new("systemctl").args(["enable", "--now", &unit_name]).status();
            if !matches!((st1, st2), (Ok(a), Ok(b)) if a.success() && b.success()) {
                return Err(format!("接口失败：{}；systemctl 兜底失败", api_err));
            }
        }
        Ok(())
    }
    pub fn service_uninstall(name: &str) -> Result<(), String> {
        let unit_name = format!("{}.service", name);
        let _ = Command::new("systemctl").args(["disable", "--now", &unit_name]).status();
        let unit_path = format!("/etc/systemd/system/{}.service", name);
        match std::fs::remove_file(&unit_path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("删除 systemd 单元失败（需 root 权限）：{}", e)),
        }
        let _ = Command::new("systemctl").args(["daemon-reload"]).status();
        Ok(())
    }
    pub fn firewall_ensure(_name: &str, _port: u16) -> Result<(), String> { Ok(()) }
    pub fn firewall_ensure_udp(_name: &str, _port: u16) -> Result<(), String> { Ok(()) }
    pub fn firewall_delete(_name: &str) -> Result<(), String> { Ok(()) }
    pub fn reg_get_sz(_path: &str, _value: &str) -> Option<String> { None }
    pub fn reg_get_dword(_path: &str, _value: &str) -> Option<u32> { None }
    pub fn reg_set_sz(_path: &str, _value: &str, _data: &str) -> Result<(), String> { Err("Linux 不支持注册表".into()) }
    pub fn reg_set_dword(_path: &str, _value: &str, _data: u32) -> Result<(), String> { Err("Linux 不支持注册表".into()) }
    #[allow(dead_code)]
    pub fn pid_alive(pid: u32) -> bool {
        if pid == 0 { return false; }
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }
    pub fn spawn_detached(exe: &std::path::Path, args: &[String]) -> Result<(), String> {
        Command::new(exe).args(args).spawn().map(|_| ()).map_err(|e| format!("拉起失败：{}", e))
    }

    mod linux_net {
        use std::net::Ipv4Addr;

        fn is_usable_ipv4(ip: Ipv4Addr) -> bool {
            !ip.is_loopback() && !(ip.octets()[0] == 169 && ip.octets()[1] == 254)
        }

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
                        let mask = if !ifa.ifa_netmask.is_null() {
                            let m = &*(ifa.ifa_netmask as *const libc::sockaddr_in);
                            u32::from_be(m.sin_addr.s_addr).count_ones() as u8
                        } else { 24 };
                        if is_usable_ipv4(ip) {
                            out.push((ip, mask));
                        }
                    }
                    cur = ifa.ifa_next;
                }
                libc::freeifaddrs(ifap);
                out.sort();
                out.dedup();
                out
            }
        }

        fn default_route_iface() -> Option<String> {
            let text = std::fs::read_to_string("/proc/net/route").ok()?;
            let mut best: Option<(u32, String)> = None;
            for line in text.lines().skip(1) {
                let cols: Vec<&str> = line.split_whitespace().collect();
                if cols.len() < 8 { continue; }
                if cols[1] != "00000000" || cols[7] != "00000000" { continue; }
                let up = u32::from_str_radix(cols[3], 16).map(|f| f & 1 != 0).unwrap_or(false);
                if !up { continue; }
                let metric = cols[6].parse::<u32>().unwrap_or(u32::MAX);
                if best.as_ref().map(|(m, _)| metric < *m).unwrap_or(true) {
                    best = Some((metric, cols[0].to_string()));
                }
            }
            best.map(|(_, name)| name)
        }

        fn ipv4_on_iface(name: &str) -> Option<Ipv4Addr> {
            unsafe {
                let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
                if libc::getifaddrs(&mut ifap) != 0 { return None; }
                let mut cur = ifap;
                let mut found = None;
                while !cur.is_null() {
                    let ifa = &*cur;
                    if found.is_none() && !ifa.ifa_addr.is_null() && !ifa.ifa_name.is_null()
                        && (*ifa.ifa_addr).sa_family == libc::AF_INET as u16
                        && std::ffi::CStr::from_ptr(ifa.ifa_name).to_string_lossy() == name
                    {
                        let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                        let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                        if is_usable_ipv4(ip) { found = Some(ip); }
                    }
                    cur = ifa.ifa_next;
                }
                libc::freeifaddrs(ifap);
                found
            }
        }

        pub fn primary_ipv4() -> Option<String> {
            if let Some(iface) = default_route_iface() {
                if let Some(ip) = ipv4_on_iface(&iface) { return Some(ip.to_string()); }
            }
            local_ipv4s_with_prefix().into_iter().next().map(|(ip, _)| ip.to_string())
        }

        fn iface_index_by_name(name: &str) -> Option<u32> {
            unsafe {
                let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
                if libc::getifaddrs(&mut ifap) != 0 { return None; }
                let mut cur = ifap;
                let mut found = None;
                while !cur.is_null() {
                    let ifa = &*cur;
                    if found.is_none() && !ifa.ifa_addr.is_null() && !ifa.ifa_name.is_null()
                        && (*ifa.ifa_addr).sa_family == libc::AF_INET as u16
                        && std::ffi::CStr::from_ptr(ifa.ifa_name).to_string_lossy() == name
                    {
                        let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                        let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                        if is_usable_ipv4(ip) {
                            let idx = libc::if_nametoindex(ifa.ifa_name);
                            if idx != 0 { found = Some(idx); }
                        }
                    }
                    cur = ifa.ifa_next;
                }
                libc::freeifaddrs(ifap);
                found
            }
        }

        fn fallback_iface_index() -> Option<u32> {
            unsafe {
                let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
                if libc::getifaddrs(&mut ifap) != 0 { return None; }
                let mut cur = ifap;
                let mut found = None;
                while !cur.is_null() {
                    let ifa = &*cur;
                    if found.is_none() && !ifa.ifa_addr.is_null() && !ifa.ifa_name.is_null()
                        && (*ifa.ifa_addr).sa_family == libc::AF_INET as u16
                    {
                        let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                        let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                        if is_usable_ipv4(ip) {
                            let idx = libc::if_nametoindex(ifa.ifa_name);
                            if idx != 0 { found = Some(idx); }
                        }
                    }
                    cur = ifa.ifa_next;
                }
                libc::freeifaddrs(ifap);
                found
            }
        }

        fn find_ifaddr(target: Ipv4Addr) -> Option<(u32, u8)> {
            unsafe {
                let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
                if libc::getifaddrs(&mut ifap) != 0 { return None; }
                let mut cur = ifap;
                let mut found = None;
                while !cur.is_null() {
                    let ifa = &*cur;
                    if found.is_none() && !ifa.ifa_addr.is_null() && !ifa.ifa_name.is_null()
                        && (*ifa.ifa_addr).sa_family == libc::AF_INET as u16
                    {
                        let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                        let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                        if ip == target {
                            let idx = libc::if_nametoindex(ifa.ifa_name);
                            let prefix = if !ifa.ifa_netmask.is_null() {
                                let m = &*(ifa.ifa_netmask as *const libc::sockaddr_in);
                                u32::from_be(m.sin_addr.s_addr).count_ones() as u8
                            } else { 24 };
                            if idx != 0 { found = Some((idx, prefix)); }
                        }
                    }
                    cur = ifa.ifa_next;
                }
                libc::freeifaddrs(ifap);
                found
            }
        }

        fn netlink_addr(vip: Ipv4Addr, prefix: u8, if_index: u32, add: bool) -> Result<(), String> {
            unsafe {
                let fd = libc::socket(libc::AF_NETLINK, libc::SOCK_RAW | libc::SOCK_CLOEXEC, libc::NETLINK_ROUTE);
                if fd < 0 { return Err(format!("netlink socket 失败：{}", std::io::Error::last_os_error())); }
                #[repr(C)]
                #[derive(Clone, Copy)]
                struct nlmsghdr { len: u32, ty: u16, flags: u16, seq: u32, pid: u32 }
                #[repr(C)]
                #[derive(Clone, Copy)]
                struct ifaddrmsg { family: u8, prefixlen: u8, flags: u8, scope: u8, index: u32 }
                #[repr(C)]
                #[derive(Clone, Copy)]
                struct rtattr { len: u16, ty: u16 }
                const NLM_F_REQUEST: u16 = 1;
                const NLM_F_ACK: u16 = 4;
                const NLM_F_CREATE: u16 = 0x400;
                const NLM_F_REPLACE: u16 = 0x100;
                const NLMSG_ERROR: u16 = 2;
                const IFA_LOCAL: u16 = 2;
                const IFA_ADDRESS: u16 = 1;
                const RTM_NEWADDR: u16 = 20;
                const RTM_DELADDR: u16 = 21;
                let mut buf = [0u8; 128];
                let hdr = buf.as_mut_ptr() as *mut nlmsghdr;
                ptr_set(&mut buf, 0, nlmsghdr { len: 0, ty: if add { RTM_NEWADDR } else { RTM_DELADDR },
                    flags: NLM_F_REQUEST | NLM_F_ACK | if add { NLM_F_CREATE | NLM_F_REPLACE } else { 0 }, seq: 1, pid: 0 });
                let off_ifa = 16usize;
                ptr_set(&mut buf, off_ifa, ifaddrmsg { family: libc::AF_INET as u8, prefixlen: prefix, flags: 0, scope: 0, index: if_index });
                let mut off = off_ifa + 8;
                let addr_be = u32::from_ne_bytes(vip.octets());
                let attr_len = 4 + 4;
                // IFA_LOCAL
                ptr_write(&mut buf, off, rtattr { len: attr_len as u16, ty: IFA_LOCAL });
                off += 4;
                ptr_write(&mut buf, off, addr_be);
                off += 4;
                // IFA_ADDRESS
                ptr_write(&mut buf, off, rtattr { len: attr_len as u16, ty: IFA_ADDRESS });
                off += 4;
                ptr_write(&mut buf, off, addr_be);
                off += 4;
                (*hdr).len = off as u32;
                let mut sa: libc::sockaddr_nl = std::mem::zeroed();
                sa.nl_family = libc::AF_NETLINK as u16;
                let sent = libc::sendto(fd, buf.as_ptr() as *const _, off, 0, &sa as *const _ as *const libc::sockaddr, std::mem::size_of::<libc::sockaddr_nl>() as u32);
                let mut result = Err("发送 netlink 消息失败".to_string());
                if sent >= 0 {
                    let mut rbuf = [0u8; 512];
                    let n = libc::recv(fd, rbuf.as_mut_ptr() as *mut _, rbuf.len(), 0);
                    if n >= 20 {
                        let rh = &*(rbuf.as_ptr() as *const nlmsghdr);
                        if rh.ty == NLMSG_ERROR {
                            let code = *((rbuf.as_ptr().add(16)) as *const i32);
                            result = if code == 0 { Ok(()) } else if !add && (code == -libc::EEXIST || code == -libc::EADDRNOTAVAIL) { Ok(()) } else { Err(format!("netlink 错误码 {}", code)) };
                        } else { result = Ok(()); }
                    }
                }
                libc::close(fd);
                result
            }
        }
        unsafe fn ptr_set<T>(buf: &mut [u8], off: usize, val: T) { std::ptr::write_unaligned(buf.as_mut_ptr().add(off) as *mut T, val); }
        unsafe fn ptr_write<T: Copy>(buf: &mut [u8], off: usize, val: T) { std::ptr::write_unaligned(buf.as_mut_ptr().add(off) as *mut T, val); }

        pub fn bind_vip(vip: &str, mask: &str) -> Result<String, String> {
            let ip: Ipv4Addr = vip.trim().parse().map_err(|_| "VIP 不是合法 IPv4".to_string())?;
            if ip.is_loopback() || ip.is_broadcast() { return Err("VIP 不能是回环或广播地址".into()); }
            let prefix = mask.parse::<Ipv4Addr>().map(|m| u32::from(m).leading_ones() as u8).unwrap_or(24);
            if let Some((idx, _)) = find_ifaddr(ip) {
                return Ok(format!("VIP {} already exists on iface {}", ip, idx));
            }
            let primary = crate::rpc::local_ip().parse::<Ipv4Addr>().ok()
                .and_then(find_ifaddr)
                .map(|(idx, _)| idx)
                .or_else(|| default_route_iface().and_then(|n| iface_index_by_name(&n)))
                .or_else(fallback_iface_index);
            let Some(idx) = primary else { return Err("no non-loopback interface found".into()); };
            if let Err(e) = netlink_addr(ip, prefix, idx, true) {
                if find_ifaddr(ip).is_some() {
                    return Ok(format!("VIP {} already exists", ip));
                }
                return Err(e);
            }
            Ok(format!("已绑定 VIP {} 到接口 {}", ip, idx))
        }
        pub fn unbind_vip(vip: &str) -> Result<String, String> {
            let ip: Ipv4Addr = vip.trim().parse().map_err(|_| "VIP 不是合法 IPv4".to_string())?;
            let Some((idx, prefix)) = find_ifaddr(ip) else { return Ok(format!("VIP {} 不存在（无需解绑）", ip)); };
            netlink_addr(ip, prefix, idx, false)?;
            Ok(format!("已解绑 VIP {}", ip))
        }
    }

    mod dbus_systemd {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixStream;

        fn write_str(body: &mut Vec<u8>, s: &str) {
            let b = s.as_bytes();
            body.extend_from_slice(&(b.len() as u32).to_le_bytes());
            body.extend_from_slice(b);
            body.push(0);
        }
        fn align(v: &mut Vec<u8>, n: usize) { while v.len() % n != 0 { v.push(0); } }
        fn field(out: &mut Vec<u8>, code: u8, sig: &str, value: &[u8]) {
            align(out, 8);
            out.push(code);
            out.push(sig.len() as u8);
            out.extend_from_slice(sig.as_bytes());
            out.push(0);
            if sig == "s" || sig == "o" {
                let s = String::from_utf8_lossy(value);
                align(out, 4);
                write_str(out, &s);
            } else if sig == "g" {
                out.push(value.len() as u8);
                out.extend_from_slice(value);
                out.push(0);
            } else { out.extend_from_slice(value); }
        }
        fn call(dest: &str, path: &str, iface: &str, member: &str, body: &[u8], sig: &str) -> Result<(), String> {
            let mut s = UnixStream::connect("/run/dbus/system_bus_socket").map_err(|e| format!("连接 D-Bus 失败：{}", e))?;
            let uid = unsafe { libc::geteuid() };
            let hex: String = uid.to_string().as_bytes().iter().map(|b| format!("{:02x}", b)).collect();
            s.write_all(format!("\0AUTH EXTERNAL {}\r\n", hex).as_bytes()).map_err(|e| e.to_string())?;
            let mut r = [0u8; 128];
            let n = s.read(&mut r).map_err(|e| e.to_string())?;
            if !String::from_utf8_lossy(&r[..n]).starts_with("OK") { return Err("D-Bus 认证失败".into()); }
            s.write_all(b"BEGIN\r\n").map_err(|e| e.to_string())?;
            let mut fields = Vec::new();
            field(&mut fields, 1, "o", path.as_bytes());
            field(&mut fields, 2, "s", iface.as_bytes());
            field(&mut fields, 3, "s", member.as_bytes());
            field(&mut fields, 6, "s", dest.as_bytes());
            if !sig.is_empty() && !sig.starts_with("(") { field(&mut fields, 8, "g", sig.as_bytes()); }
            let mut msg = Vec::new();
            msg.push(b'l'); msg.push(1); msg.push(0); msg.push(1);
            msg.extend_from_slice(&(body.len() as u32).to_le_bytes());
            msg.extend_from_slice(&1u32.to_le_bytes());
            msg.extend_from_slice(&(fields.len() as u32).to_le_bytes());
            msg.extend_from_slice(&fields);
            align(&mut msg, 8);
            msg.extend_from_slice(body);
            s.write_all(&msg).map_err(|e| e.to_string())?;
            let mut hdr = [0u8; 16];
            s.read_exact(&mut hdr).map_err(|_| "D-Bus 无响应".to_string())?;
            let mtype = hdr[1];
            if mtype == 3 { return Err("systemd 拒绝请求".into()); }
            Ok(())
        }
        pub fn reload() -> Result<(), String> {
            call("org.freedesktop.systemd1", "/org/freedesktop/systemd1", "org.freedesktop.systemd1.Manager", "Reload", &[], "")
        }
        fn unit_call(member: &str, unit: &str) -> Result<(), String> {
            let mut body = Vec::new();
            align(&mut body, 4); write_str(&mut body, unit);
            align(&mut body, 4); write_str(&mut body, "replace");
            call("org.freedesktop.systemd1", "/org/freedesktop/systemd1", "org.freedesktop.systemd1.Manager", member, &body, "ss")
        }
        pub fn call_unit(member: &str, unit: &str) -> Result<(), String> {
            let full = if unit.ends_with(".service") { unit.to_string() } else { format!("{}.service", unit) };
            unit_call(member, &full)
        }
        pub fn enable_unit(unit: &str) -> Result<(), String> {
            let full = if unit.ends_with(".service") { unit.to_string() } else { format!("{}.service", unit) };
            let mut body = Vec::new();
            let arr_start = body.len();
            body.extend_from_slice(&0u32.to_le_bytes());
            let mut arr = Vec::new();
            align(&mut arr, 4); write_str(&mut arr, &full);
            let len = arr.len() as u32;
            body[arr_start..arr_start + 4].copy_from_slice(&len.to_le_bytes());
            body.extend_from_slice(&arr);
            body.extend_from_slice(&[0u8, 0u8]);
            call("org.freedesktop.systemd1", "/org/freedesktop/systemd1", "org.freedesktop.systemd1.Manager", "EnableUnitFiles", &body, "asbb")
        }
        #[allow(dead_code)]
        pub fn disable_unit(unit: &str) -> Result<(), String> {
            let full = if unit.ends_with(".service") { unit.to_string() } else { format!("{}.service", unit) };
            let mut body = Vec::new();
            let arr_start = body.len();
            body.extend_from_slice(&0u32.to_le_bytes());
            let mut arr = Vec::new();
            align(&mut arr, 4); write_str(&mut arr, &full);
            let len = arr.len() as u32;
            body[arr_start..arr_start + 4].copy_from_slice(&len.to_le_bytes());
            body.extend_from_slice(&arr);
            body.push(0u8);
            call("org.freedesktop.systemd1", "/org/freedesktop/systemd1", "org.freedesktop.systemd1.Manager", "DisableUnitFiles", &body, "asb")
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod imp {
    use std::net::Ipv4Addr;
    pub fn local_ipv4s_with_prefix() -> Vec<(Ipv4Addr, u8)> { Vec::new() }
    pub fn local_ipv4s() -> Vec<String> { Vec::new() }
    pub fn bind_vip(_vip: &str, _mask: &str) -> Result<String, String> { Err("当前平台不支持 VIP 绑定".into()) }
    pub fn unbind_vip(_vip: &str) -> Result<String, String> { Err("当前平台不支持 VIP 解绑".into()) }
    pub fn list_sql_services() -> Result<Vec<String>, String> { Err("当前平台不支持服务枚举".into()) }
    pub fn restart_service(_name: &str) -> Result<(), String> { Err("当前平台不支持服务重启".into()) }
    pub fn stop_service(_name: &str) -> Result<(), String> { Err("当前平台不支持服务停止".into()) }
    pub fn service_install(_name: &str, _display: &str, _exe: &str, _port: u16, _data_dir: &str) -> Result<(), String> { Err("当前平台不支持服务安装".into()) }
    pub fn service_uninstall(_name: &str) -> Result<(), String> { Err("当前平台不支持服务卸载".into()) }
    pub fn firewall_ensure(_name: &str, _port: u16) -> Result<(), String> { Ok(()) }
    pub fn firewall_ensure_udp(_name: &str, _port: u16) -> Result<(), String> { Ok(()) }
    pub fn firewall_delete(_name: &str) -> Result<(), String> { Ok(()) }
    pub fn reg_get_sz(_path: &str, _value: &str) -> Option<String> { None }
    pub fn reg_get_dword(_path: &str, _value: &str) -> Option<u32> { None }
    pub fn reg_set_sz(_path: &str, _value: &str, _data: &str) -> Result<(), String> { Err("当前平台不支持注册表".into()) }
    pub fn reg_set_dword(_path: &str, _value: &str, _data: u32) -> Result<(), String> { Err("当前平台不支持注册表".into()) }
    pub fn pid_alive(_pid: u32) -> bool { false }
    pub fn detached_command(exe: &std::path::Path) -> std::process::Command { std::process::Command::new(exe) }
}

pub use imp::*;

#[cfg(all(test, windows))]
mod win_tests {
    use super::*;

    #[test]
    fn enumerate_ipv4_works() {
        let ips = local_ipv4s_with_prefix();
        assert!(!ips.is_empty(), "应能枚举本机 IPv4");
        assert!(ips.iter().all(|(ip, p)| !ip.is_loopback() && *p >= 1 && *p <= 32));
    }

    #[test]
    #[ignore]
    fn firewall_roundtrip() {
        firewall_ensure("MSSQLHA-CODEX-TEST", 59999).expect("add firewall rule");
        firewall_ensure_udp("MSSQLHA-CODEX-TEST-UDP", 59999).expect("add UDP firewall rule");
        firewall_delete("MSSQLHA-CODEX-TEST").expect("delete firewall rule");
        firewall_delete("MSSQLHA-CODEX-TEST-UDP").expect("delete UDP firewall rule");
    }
}
