//! UDP 广播发现（:18631）：控制端选集群页发一个广播包，网内所有 agent 直接回包。
//! 比逐地址 TCP 扫网段快一个数量级（1 包 vs 数百连接），跨网段节点仍走“扫其网段”（agent 中继 scanLan）。
//!
//! 协议（明文 LAN，pairCode 仍走 TCP 验码，本通道只读暴露集群摘要）：
//!   请求：`MSSQLHA_DISCOVER/1` 开头（后可跟 nonce，当前忽略）
//!   应答：JSON `{"proto":"mssqlha-discover/1","ip","port","fp","clusterName","hasPassword","phase","nodeCount","factory","agentVersion"}`
//!   fp = 机器指纹（node_fp.txt），控制端按 (fp,port) 去重：同机多网卡只显示一条，同机多开（同 fp 不同 port）不受影响

use std::sync::Arc;

use serde_json::json;

use crate::rpc::{is_factory, load_meta, local_ip, AppState};

pub const DISCOVER_PORT: u16 = 18631;
pub const MAGIC: &str = "MSSQLHA_DISCOVER/1";

/// mDNS 发布（_mssqlha._tcp.local.）：与 UDP 广播并存的标准零配置发现，TXT 携带集群摘要。
/// 状态变化（create/join 改名改密码）由 30 秒自检循环感知，变化才注销重注册；实例名含 IP+端口，同机多开不撞名。
pub const MDNS_TYPE: &str = "_mssqlha._tcp.local.";

fn mdns_instance(ip: &str, port: u16) -> String {
    format!("mssqlha-{}-{}", ip.replace(['.', ':'], "-"), port)
}

pub async fn spawn_mdns(st: Arc<AppState>) {
    use mdns_sd::{ServiceDaemon, ServiceInfo};
    let daemon = match ServiceDaemon::new() {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!("mdns publisher 未启动: {}", e);
            return;
        }
    };
    let host = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .map(|h| format!("{}.local.", h))
        .unwrap_or("mssqlha-node.local.".into());
    let mut registered: Option<String> = None;
    let mut last_txt = String::new();
    tracing::info!("mdns publisher started ({})", MDNS_TYPE);
    loop {
        let meta = load_meta(&st);
        // 只有“未入集群”的节点对外发布：加入集群后立即注销服务，集群只通过 VIP 暴露
        if !is_factory(&meta) {
            if let Some(full) = registered.take() {
                let _ = daemon.unregister(&full);
            }
            last_txt.clear();
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            continue;
        }
        let c = st.cluster.read().await.clone();
        let ip = local_ip();
        let phase = serde_json::to_value(&c.phase)
            .ok()
            .and_then(|v| v.as_str().map(|s| s.to_string()))
            .unwrap_or_else(|| "paired".into());
        let txt = format!(
            "cn={}\ncid={}\npw={}\nph={}\nnn={}\nfac={}\nver={}\nfp={}",
            c.cluster_name,
            c.cluster_id,
            if meta.password_hash.is_empty() { 0 } else { 1 },
            phase,
            c.nodes.len(),
            if is_factory(&meta) { 1 } else { 0 },
            env!("CARGO_PKG_VERSION"),
            st.pairing.lock().await.node_fp(),
        );
        if txt != last_txt {
            if let Some(full) = registered.take() {
                let _ = daemon.unregister(&full);
            }
            let name = mdns_instance(&ip, st.port);
            let props = vec![
                ("cn".to_string(), c.cluster_name.clone()),
                ("cid".to_string(), c.cluster_id.clone()),
                ("pw".to_string(), if meta.password_hash.is_empty() { "0".into() } else { "1".into() }),
                ("ph".to_string(), phase.clone()),
                ("nn".to_string(), c.nodes.len().to_string()),
                ("fac".to_string(), if is_factory(&meta) { "1".into() } else { "0".into() }),
                ("ver".to_string(), env!("CARGO_PKG_VERSION").to_string()),
                ("fp".to_string(), st.pairing.lock().await.node_fp().to_string()),
            ];
            match ServiceInfo::new(MDNS_TYPE, &name, &host, &ip[..], st.port, &props[..]) {
                Ok(info) => {
                    let full = info.get_fullname().to_string();
                    if let Err(e) = daemon.register(info) {
                        tracing::warn!("mdns register 失败: {}", e);
                    } else {
                        registered = Some(full);
                        last_txt = txt;
                    }
                }
                Err(e) => tracing::warn!("mdns ServiceInfo 构造失败: {}", e),
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
    }
}

/// 起 UDP :18631 常驻应答；同机多开时第二个实例 bind 失败只记日志（广播由首个实例应答即可）。
pub async fn spawn_responder(st: Arc<AppState>) {
    let sock = match tokio::net::UdpSocket::bind(format!("0.0.0.0:{}", DISCOVER_PORT)).await {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("discover responder not started (:{} 被占用，同机多开时属正常): {}", DISCOVER_PORT, e);
            return;
        }
    };
    tracing::info!("discover responder listening on udp :{}", DISCOVER_PORT);
    let mut buf = [0u8; 512];
    loop {
        let (n, peer) = match sock.recv_from(&mut buf).await {
            Ok(x) => x,
            Err(_) => continue,
        };
        if !buf[..n].starts_with(MAGIC.as_bytes()) {
            continue;
        }
        // 已入集群的节点不应答发现（“加入集群的节点不能被发现有”）
        let meta = load_meta(&st);
        if !is_factory(&meta) {
            continue;
        }
        let c = st.cluster.read().await.clone();
        let fp = st.pairing.lock().await.node_fp().to_string();
        let reply = json!({
            "proto": "mssqlha-discover/1",
            "ip": local_ip(),
            "port": st.port,
            "fp": fp,
            "clusterName": c.cluster_name,
            "hasPassword": !meta.password_hash.is_empty(),
            "phase": c.phase,
            "nodeCount": c.nodes.len(),
            "factory": is_factory(&meta),
            "agentVersion": env!("CARGO_PKG_VERSION"),
        });
        if sock.send_to(reply.to_string().as_bytes(), peer).await.is_ok() {
            st.push_log(format!("discover reply -> {}", peer.ip())).await;
        }
    }
}
