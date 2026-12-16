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
            // mDNS TXT 摘要同样加密，避免集群名/指纹/节点数明文泄露（见 security.rs shortcut）
            let summary = json!({
                "cn": c.cluster_name, "cid": c.cluster_id,
                "pw": if meta.password_hash.is_empty() { 0 } else { 1 },
                "ph": phase, "nn": c.nodes.len(),
                "fac": if is_factory(&meta) { 1 } else { 0 },
                "ver": env!("CARGO_PKG_VERSION"),
                "fp": st.pairing.lock().await.node_fp().to_string(),
            });
            let props = vec![("e".to_string(), crate::security::discover_encrypt(&summary.to_string()).unwrap_or_default())];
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
        let req_str = String::from_utf8_lossy(&buf[..n]).trim().to_string();
        let is_join_scan = req_str.starts_with(MAGIC);
        let is_cluster_scan = req_str.starts_with("MSSQLHA_CLUSTER/1");
        let is_joinable = req_str.starts_with("MSSQLHA_JOINABLE/1");
        if !is_join_scan && !is_cluster_scan && !is_joinable {
            continue;
        }
        let meta = load_meta(&st);
        if is_joinable {
            // 仅当前集群成员设备应答（携带 requesterClusterId），其他集群无法发现
            let requester = req_str.trim_start_matches("MSSQLHA_JOINABLE/1").trim();
            if requester.is_empty() || meta.cluster_id.is_empty() || meta.cluster_id != requester || is_factory(&meta) {
                continue;
            }
        } else if is_join_scan && !is_factory(&meta) {
            continue;
        } else if is_cluster_scan && is_factory(&meta) {
            continue;
        }
        let c = st.cluster.read().await.clone();
        let cid_now = load_meta(&st).cluster_id;
        let fp = st.pairing.lock().await.node_fp().to_string();
        let mut local_instances: Vec<serde_json::Value> = c.nodes.iter()
            .filter(|n| n.ip == local_ip() && (n.agent_port == 0 || n.agent_port == st.port))
            .map(|n| {
                let port = n.mssql.iter().find(|m| m.ok).or_else(|| n.mssql.first()).map(|m| m.port).unwrap_or(0);
                json!({
                    "id": n.id,
                    "instanceKey": n.instance_key,
                    "dbPort": port,
                    "role": n.role,
                    "isLeader": n.is_leader,
                    "joined": true,
                    "kind": "",
                    "name": n.hostname,
                })
            }).collect();
        if is_joinable {
            // 当前集群设备上尚未加入的实例：其他集群占用的实例不暴露；factory 设备未入集群不上报
            let joined_ports: std::collections::HashSet<u16> = c.nodes.iter()
                .filter(|n| n.ip == local_ip() && (n.agent_port == 0 || n.agent_port == st.port))
                .flat_map(|n| n.mssql.iter().map(|m| m.port))
                .collect();
            let joined_keys: std::collections::HashSet<String> = c.nodes.iter()
                .filter(|n| n.ip == local_ip() && (n.agent_port == 0 || n.agent_port == st.port))
                .map(|n| n.instance_key.clone()).filter(|k| !k.is_empty()).collect();
            for inst in crate::mssql::list_db_instances().await {
                if !inst.running || inst.host_port == 0 || joined_ports.contains(&inst.host_port) { continue; }
                let ikey = crate::registry::instance_key(&inst.kind, &inst.name, inst.host_port);
                if joined_keys.contains(&ikey) { continue; }
                let mut owner_cid = String::new();
                let mut owner_name = String::new();
                if let Some(own) = crate::registry::get(&ikey) {
                    if !own.cluster_id.is_empty() && own.cluster_id != cid_now { continue; }
                    owner_cid = own.cluster_id;
                    owner_name = own.cluster_name;
                }
                local_instances.push(json!({
                    "id": inst.id,
                    "kind": inst.kind,
                    "name": inst.name,
                    "runtime": inst.runtime,
                    "instanceKey": ikey,
                    "dbPort": inst.host_port,
                    "containerPort": inst.container_port,
                    "version": inst.version,
                    "joined": false,
                    "role": "secondary",
                    "isLeader": false,
                    "ownerClusterId": owner_cid,
                    "ownerClusterName": owner_name,
                }));
            }
        }
        // 发现协议加密：摘要字段不再明文出现在 UDP 包里（密钥为产品级，见 security.rs shortcut 说明）。
        let summary = json!({
            "ip": local_ip(),
            "port": st.port,
            "agentPort": st.port,
            "deviceId": st.device_id,
            "identity": "node",
            "fp": fp,
            "clusterId": c.cluster_id,
            "clusterName": c.cluster_name,
            "vip": c.vip_rw,
            "vipRo": c.vip_ro,
            "hasPassword": !meta.password_hash.is_empty(),
            "phase": c.phase,
            "nodeCount": c.nodes.len(),
            "instances": local_instances,
            "factory": is_factory(&meta),
            "agentVersion": env!("CARGO_PKG_VERSION"),
        });
        let reply = json!({
            "proto": "mssqlha-discover/1",
            "enc": crate::security::discover_encrypt(&summary.to_string()).unwrap_or_default(),
        });
        if sock.send_to(reply.to_string().as_bytes(), peer).await.is_ok() {
            st.push_log("debug", "discover", format!("发现请求应答 -> {}", peer.ip())).await;
        }
    }
}
