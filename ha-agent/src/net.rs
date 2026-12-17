use std::process::Command;
#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x08000000;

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
    if vip.trim().is_empty() || vip.trim() == crate::rpc::local_ip() || vip.trim().starts_with("127.") { return false; }
    vip.trim().parse::<std::net::Ipv4Addr>().is_ok()
}

#[cfg(not(windows))]
pub fn primary_iface() -> Option<String> {
    #[cfg(target_os = "windows")]
    {
        let ip = crate::rpc::local_ip();
        let script = format!("(Get-NetIPAddress -IPAddress '{}' -AddressFamily IPv4 -ErrorAction SilentlyContinue | Select-Object -First 1).InterfaceAlias", ip);
        let out = ps(&script).ok()?;
        let alias = out.trim().to_string();
        if !alias.is_empty() { return Some(alias); }
        let mut c = Command::new("netsh");
        c.args(["interface", "ip", "show", "address"]);
        c.creation_flags(CREATE_NO_WINDOW);
        let out = c.output().ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        let mut current: Option<String> = None;
        for line in text.lines() {
            let t = line.trim();
            if t.contains('"') {
                if let Some(start) = t.find('"') {
                    if let Some(end) = t[start+1..].find('"') {
                        current = Some(t[start+1..start+1+end].to_string());
                    }
                }
            }
            if t.contains(&ip) {
                if let Some(name) = current.clone() { return Some(name); }
            }
        }
        None
    }
    #[cfg(not(target_os = "windows"))]
    {
        let out = Command::new("sh").args(["-c", "ip route get 1.1.1.1 2>/dev/null"]).output().ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        let mut it = text.split_whitespace();
        while let Some(t) = it.next() {
            if t == "dev" { return it.next().map(|s| s.to_string()); }
        }
        None
    }
}

#[cfg(target_os = "windows")]
fn ps(script: &str) -> Result<String, String> {
    let mut c = Command::new("powershell");
    c.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", script]);
    c.creation_flags(CREATE_NO_WINDOW);
    let out = c.output().map_err(|e| format!("PowerShell 启动失败：{}", e))?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if out.status.success() { Ok(stdout) }
    else if !stderr.is_empty() { Err(stderr) }
    else { Err(stdout) }
}

#[cfg(target_os = "windows")]
fn prefix_to_mask(prefix: u32) -> String {
    let p = prefix.min(32);
    let v: u32 = if p == 0 { 0 } else { u32::MAX << (32 - p) };
    std::net::Ipv4Addr::from(v).to_string()
}


/// 接口优先，失败后回落到旧的 PowerShell/netsh（Windows）或 sh/ip（Linux）实现。
pub fn bind_vip(vip: &str, mask: &str) -> Result<String, String> {
    let vip = vip.trim();
    if !valid_vip(vip) {
        let msg = format!("拒绝绑定非法 VIP {}（不能是本机主地址/回环/非 IPv4）", vip);
        vip_log(&msg);
        return Err(msg);
    }
    let m = if mask.is_empty() { "255.255.0.0" } else { mask };
    match crate::sys::bind_vip(vip, m) {
        Ok(msg) => { vip_log(&format!("bind {} mask={} ok(api): {}", vip, m, msg)); Ok(msg) }
        Err(api_err) => {
            vip_log(&format!("bind {} mask={} api failed: {}，尝试 CLI 兜底", vip, m, api_err));
            match legacy_bind_vip(vip, m) {
                Ok(msg) => { vip_log(&format!("bind {} mask={} ok(cli): {}", vip, m, msg)); Ok(msg) }
                Err(cli_err) => { vip_log(&format!("bind {} failed api={} cli={}", vip, api_err, cli_err)); Err(format!("VIP 绑定失败（接口：{}；兜底：{}）", api_err, cli_err)) }
            }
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
        Ok(msg) => { vip_log(&format!("unbind {} ok(api): {}", vip, msg)); Ok(msg) }
        Err(api_err) => {
            vip_log(&format!("unbind {} api failed: {}，尝试 CLI 兜底", vip, api_err));
            match legacy_unbind_vip(vip) {
                Ok(msg) => { vip_log(&format!("unbind {} ok(cli): {}", vip, msg)); Ok(msg) }
                Err(cli_err) => Err(format!("VIP 解绑失败（接口：{}；兜底：{}）", api_err, cli_err)),
            }
        }
    }
}

pub(crate) fn legacy_bind_vip(vip: &str, mask: &str) -> Result<String, String> {
    let vip = vip.trim();
    if !valid_vip(vip) {
        let msg = format!("拒绝绑定非法 VIP {}（不能是本机主地址/回环/非 IPv4）", vip);
        vip_log(&msg);
        return Err(msg);
    }
    let m = if mask.is_empty() { "255.255.0.0" } else { mask };
    #[cfg(target_os = "windows")]
    let primary = crate::rpc::local_ip();
    #[cfg(target_os = "windows")]
    {
        // 1) 读取网卡当前信息（是否 DHCP、主 IP 前缀、网关、DNS、其它地址）
        let inspect = format!(r#"
$ErrorActionPreference='Stop'
$primary='{primary}'
$a=Get-NetIPAddress -IPAddress $primary -AddressFamily IPv4 -ErrorAction SilentlyContinue | Select-Object -First 1
if(-not $a){{ $a=Get-NetIPAddress -AddressFamily IPv4 -ErrorAction SilentlyContinue | Where-Object {{ $_.InterfaceAlias -notmatch 'Loopback' -and $_.IPAddress -notlike '169.254.*' }} | Select-Object -First 1 }}
if(-not $a){{ Write-Output 'NOIF'; exit 2 }}
$idx=$a.InterfaceIndex
$plen=$a.PrefixLength
$if=Get-NetIPInterface -InterfaceIndex $idx -AddressFamily IPv4
$dhcp=($if.Dhcp -eq 'Enabled')
$gw=''
$r=Get-NetRoute -InterfaceIndex $idx -AddressFamily IPv4 -DestinationPrefix '0.0.0.0/0' -ErrorAction SilentlyContinue | Select-Object -First 1
if($r){{ $gw=$r.NextHop }}
$dns=@((Get-DnsClientServerAddress -InterfaceIndex $idx -AddressFamily IPv4 -ErrorAction SilentlyContinue).ServerAddresses | Where-Object {{ $_ -match '^\d+\.\d+\.\d+\.\d+$' }})
$others=@(Get-NetIPAddress -InterfaceIndex $idx -AddressFamily IPv4 -ErrorAction SilentlyContinue | Where-Object {{ $_.IPAddress -ne $primary -and $_.IPAddress -ne '{vip}' -and $_.IPAddress -notlike '169.254.*' }} | ForEach-Object {{ $_.IPAddress }})
$obj=@{{ ifaceIndex=$idx; primary=$primary; prefix=$plen; gateway=$gw; dns=$dns; dhcp=$dhcp; others=$others }}
Write-Output ('VIPSTATE|' + (ConvertTo-Json -Compress -Depth 4 $obj))
"#);
        let out = ps(&inspect)?;
        let line = out.lines().find(|l| l.starts_with("VIPSTATE|")).ok_or_else(|| format!("无法读取网卡信息：{}", out.trim()))?;
        let info: serde_json::Value = serde_json::from_str(&line["VIPSTATE|".len()..]).map_err(|e| e.to_string())?;
        let was_dhcp = info.get("dhcp").and_then(|x| x.as_bool()).unwrap_or(false);
        let prefix = info.get("prefix").and_then(|x| x.as_u64()).unwrap_or(24).clamp(8, 30);
        let primary_ip = info.get("primary").and_then(|x| x.as_str()).unwrap_or(&primary).to_string();
        let gw = info.get("gateway").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let gw_ok = gw.parse::<std::net::Ipv4Addr>().map(|x| x.to_string()).unwrap_or_default();
        let mask = prefix_to_mask(prefix as u32);
        let mut dns: Vec<String> = Vec::new();
        if let Some(v) = info.get("dns") {
            if let Some(arr) = v.as_array() {
                for x in arr { if let Some(s) = x.as_str() { if s.parse::<std::net::Ipv4Addr>().is_ok() { dns.push(s.to_string()); } } }
            } else if let Some(s) = v.as_str() { if s.parse::<std::net::Ipv4Addr>().is_ok() { dns.push(s.to_string()); } }
        }
        let mut others: Vec<String> = Vec::new();
        if let Some(v) = info.get("others") {
            if let Some(arr) = v.as_array() {
                for x in arr { if let Some(s) = x.as_str() { if s.parse::<std::net::Ipv4Addr>().is_ok() { others.push(s.to_string()); } } }
            } else if let Some(s) = v.as_str() { if s.parse::<std::net::Ipv4Addr>().is_ok() { others.push(s.to_string()); } }
        }
        let dns_ps = dns.iter().map(|d| format!("'{}'", d)).collect::<Vec<_>>().join(",");
        let others_ps = others.iter().map(|d| format!("'{}'", d)).collect::<Vec<_>>().join(",");

        // 2) 如果原来是 DHCP：先按原地址信息固化为静态（原 IP/掩码/网关/DNS 全保留），再追加 VIP。
        //    不会再出现“空白静态配置”或丢失原 IP 的情况。
        let apply = format!(r#"
$ErrorActionPreference='Stop'
$primary='{primary_ip}'
$vip='{vip}'
$mask='{mask}'
$vipmask='{m}'
$gw='{gw_ok}'
$a=Get-NetIPAddress -IPAddress $primary -AddressFamily IPv4 -ErrorAction SilentlyContinue | Select-Object -First 1
if(-not $a){{ Write-Output 'NOIF'; exit 2 }}
$idx=$a.InterfaceIndex
$name=$a.InterfaceAlias
$if=Get-NetIPInterface -InterfaceIndex $idx -AddressFamily IPv4
if($if.Dhcp -eq 'Enabled'){{
  if($gw){{ netsh interface ipv4 set address name="$name" source=static addr=$primary mask=$mask gateway=$gw | Out-Null }}
  else{{ netsh interface ipv4 set address name="$name" source=static addr=$primary mask=$mask | Out-Null }}
  foreach($o in @({others_ps})){{ if($o){{ netsh interface ipv4 add address name="$name" addr=$o mask=$mask skipassource=true | Out-Null }} }}
  $dn=@({dns_ps})
  if($dn.Count -gt 0){{
    netsh interface ipv4 set dnsservers name="$name" static $($dn[0]) primary | Out-Null
    $di=2
    foreach($d in ($dn | Select-Object -Skip 1)){{ netsh interface ipv4 add dnsservers name="$name" $d index=$di | Out-Null; $di++ }}
  }}
}}
$exists=Get-NetIPAddress -IPAddress $vip -AddressFamily IPv4 -ErrorAction SilentlyContinue | Where-Object {{ $_.InterfaceIndex -eq $idx }}
if($exists -and $exists.AddressState -ne 'Preferred'){{
  Remove-NetIPAddress -InterfaceIndex $idx -IPAddress $vip -Confirm:$false -ErrorAction SilentlyContinue | Out-Null
  $exists=$null
}}
if(-not $exists){{
  netsh interface ipv4 add address name="$name" addr=$vip mask=$vipmask skipassource=true | Out-Null
  if($LASTEXITCODE -ne 0){{ netsh interface ipv4 add address name="$name" addr=$vip mask=$vipmask | Out-Null }}
}}
$chk=$null
for($i=0;$i -lt 6;$i++){{
  $chk=Get-NetIPAddress -IPAddress $vip -AddressFamily IPv4 -ErrorAction SilentlyContinue | Where-Object {{ $_.InterfaceIndex -eq $idx }}
  if($chk -and $chk.AddressState -eq 'Preferred'){{ break }}
  Start-Sleep -Milliseconds 500
}}
$chkP=Get-NetIPAddress -IPAddress $primary -AddressFamily IPv4 -ErrorAction SilentlyContinue | Where-Object {{ $_.InterfaceIndex -eq $idx }}
if(-not $chk -or $chk.AddressState -ne 'Preferred' -or -not $chkP){{ Write-Output ('FAIL:'+$(if($chk){{$chk.AddressState}}else{{'missing'}})); exit 4 }}
Write-Output ('OK|'+$idx)
"#);
        match ps(&apply) {
            Ok(out) if out.starts_with("OK|") => {
                let idxs = out.trim_start_matches("OK|");
                vip_log(&format!("bind {} mask={} ifaceIndex={} wasDhcp={} primary={} mask={} gw={}", vip, m, idxs, was_dhcp, primary_ip, mask, gw_ok));
                Ok(format!("已绑定 VIP {} 到接口 {}{}", vip, idxs, if was_dhcp { "（已按原信息将 DHCP 转为静态）" } else { "" }))
            }
            Ok(out) => {
                let msg = format!("VIP 绑定失败：{}", out.trim());
                vip_log(&format!("bind {} failed: {}", vip, out.trim()));
                Err(msg)
            }
            Err(e) => {
                vip_log(&format!("bind {} error: {}", vip, e));
                Err(e)
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let iface = primary_iface().ok_or("无法识别主网卡")?;
        let cidr = format!("{}/{}", vip, if m == "255.255.0.0" { "16" } else { "24" });
        let status = Command::new("ip")
            .args(["addr", "add", &cidr, "dev", &iface])
            .status()
            .map_err(|e| e.to_string())?;
        vip_log(&format!("bind {} iface={} ok={}", cidr, iface, status.success()));
        if status.success() { Ok(format!("已绑定 VIP {} 到 {}", vip, iface)) }
        else { Err(format!("ip addr add 失败 (iface={})", iface)) }
    }
}

pub(crate) fn legacy_unbind_vip(vip: &str) -> Result<String, String> {
    let vip = vip.trim();
    if !valid_vip(vip) {
        let msg = format!("拒绝解绑本机主地址或非法 VIP {}", vip);
        vip_log(&msg);
        return Err(msg);
    }
    #[cfg(target_os = "windows")]
    {
        // 只精确删除该 VIP 地址，绝不改网卡的主 IP / DHCP / 网关 / DNS
        let script = format!(r#"
$vip='{vip}'
$ts=@(Get-NetIPAddress -AddressFamily IPv4 -ErrorAction SilentlyContinue | Where-Object {{ $_.IPAddress -eq $vip }})
if($ts.Count -eq 0){{ Write-Output 'ABSENT'; exit 0 }}
foreach($t in $ts){{ Remove-NetIPAddress -InterfaceIndex $t.InterfaceIndex -IPAddress $vip -Confirm:$false -ErrorAction SilentlyContinue | Out-Null }}
Write-Output 'OK'
"#);
        match ps(&script) {
            Ok(_) => {
                vip_log(&format!("unbind {}", vip));
                Ok(format!("已解绑 VIP {}", vip))
            }
            Err(e) => {
                vip_log(&format!("unbind {} error: {}", vip, e));
                Err(e)
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let iface = primary_iface().ok_or("无法识别主网卡")?;
        let status = Command::new("ip")
            .args(["addr", "del", &format!("{}/24", vip), "dev", &iface])
            .status()
            .map_err(|e| e.to_string())?;
        vip_log(&format!("unbind {} iface={} ok={}", vip, iface, status.success()));
        if status.success() { Ok(format!("已解绑 VIP {} ({})", vip, iface)) }
        else { Err(format!("ip addr del 失败 (iface={})", iface)) }
    }
}
