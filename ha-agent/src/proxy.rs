//! VIP 统一入口代理：
//! - SQL：VIP:1433 -> 本机承载实例的实际 SQL 端口（主节点/只读节点各自端口）
//! - Agent：VIP:18630 -> 127.0.0.1:<本机 agent 实际端口>（VIP 对外固定 18630）
//! 仅当 VIP 绑定在本机时监听；VIP 漂走后自动停止监听并释放端口。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;

use crate::model::Phase;
use crate::rpc::{local_ip, AppState};

const SQL_PUBLIC_PORT: u16 = 1433;
const AGENT_PUBLIC_PORT: u16 = 18630;

fn node_port(n: &crate::model::HaNode) -> u16 {
    let ok = n.mssql.iter().find(|c| c.ok);
    (ok.or_else(|| n.mssql.first())).map(|c| c.port).unwrap_or(0)
}

/// 返回本机承载的 (VIP, SQL目标端口) 列表
async fn desired_vips(st: &Arc<AppState>, local_fallback: u16) -> Vec<(String, u16)> {
    let c = st.cluster.read().await;
    if c.phase != Phase::Operational {
        return vec![];
    }
    let self_ip = local_ip();
    let is_local_node = |n: &crate::model::HaNode| {
        n.ip == self_ip && (n.agent_port == 0 || n.agent_port == st.port)
    };
    let leader_id = c.leader_id.clone();
    let leader_node = leader_id.as_ref()
        .and_then(|lid| c.nodes.iter().find(|n| &n.id == lid))
        .or_else(|| c.nodes.iter().find(|n| n.is_leader));
    let leader_ip = leader_node.map(|n| n.ip.clone());
    let ro_node = {
        let lid = leader_id.as_deref();
        c.nodes.iter().find(|n| Some(n.id.as_str()) != lid && n.online)
            .or_else(|| leader_node)
            .or_else(|| c.nodes.iter().find(|n| n.online))
            .or_else(|| c.nodes.first())
    };
    let ro_ip = ro_node.map(|n| n.ip.clone());
    let mut out = Vec::new();
    if leader_ip.as_deref() == Some(self_ip.as_str()) && !c.vip_rw.is_empty() {
        let port = leader_node.filter(|n| is_local_node(n)).map(node_port).filter(|p| *p > 0).unwrap_or(local_fallback);
        out.push((c.vip_rw.clone(), port));
    }
    if ro_ip.as_deref() == Some(self_ip.as_str()) && !c.vip_ro.is_empty() && !out.iter().any(|(v, _)| v == &c.vip_ro) {
        let port = ro_node.filter(|n| is_local_node(n)).map(node_port).filter(|p| *p > 0).unwrap_or(local_fallback);
        out.push((c.vip_ro.clone(), port));
    }
    out
}

const PROXY_CONN_LIMIT: usize = 1024;
const PROXY_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const PROXY_COPY_TIMEOUT: Duration = Duration::from_secs(3600);

async fn handle_conn(mut inbound: TcpStream, target_port: u16) {
    let Ok(Ok(Ok(mut outbound))) = tokio::time::timeout(
        PROXY_CONNECT_TIMEOUT,
        async { Ok::<_, std::io::Error>(TcpStream::connect(("127.0.0.1", target_port)).await) },
    )
    .await else { return; };
    let _ = inbound.set_nodelay(true);
    let _ = outbound.set_nodelay(true);
    let _ = tokio::time::timeout(
        PROXY_COPY_TIMEOUT,
        tokio::io::copy_bidirectional(&mut inbound, &mut outbound),
    )
    .await;
}

async fn accept_loop(listener: TcpListener, target_port: u16) {
    let limiter = Arc::new(Semaphore::new(PROXY_CONN_LIMIT));
    loop {
        match listener.accept().await {
            Ok((stream, _peer)) => {
                let Ok(permit) = Arc::clone(&limiter).try_acquire_owned() else { continue; };
                tokio::spawn(async move {
                    let _permit = permit;
                    handle_conn(stream, target_port).await;
                });
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
        }
    }
}

/// 后台任务：每秒核对一次。VIP 在本机就监听：
/// - VIP:1433 -> 对应实例 SQL 端口
/// - VIP:18630 -> 本机 agent 实际端口（对外固定 18630）
pub async fn spawn_vip_proxy(st: Arc<AppState>) {
    let mut sql_handles: HashMap<String, (u16, JoinHandle<()>)> = HashMap::new();
    let mut agent_handles: HashMap<String, JoinHandle<()>> = HashMap::new();
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let fallback_port = crate::sync::local_port(&st).await;
        let wants = desired_vips(&st, fallback_port).await;
        let want_map: HashMap<String, u16> = wants.into_iter().collect();

        // SQL 代理：VIP 不再承载或目标实例端口变化时重建
        let stale: Vec<String> = sql_handles.iter()
            .filter(|(v, (p, _))| want_map.get(*v).map(|np| np != p).unwrap_or(true))
            .map(|(v, _)| v.clone()).collect();
        for vip in stale {
            if let Some((_, h)) = sql_handles.remove(&vip) { h.abort(); }
        }
        for (vip, target) in want_map.iter() {
            if sql_handles.contains_key(vip) { continue; }
            let Ok(addr) = format!("{}:{}", vip, SQL_PUBLIC_PORT).parse::<SocketAddr>() else { continue; };
            if let Ok(listener) = TcpListener::bind(addr).await {
                let h = tokio::spawn(accept_loop(listener, *target));
                sql_handles.insert(vip.clone(), (*target, h));
            }
        }

        // Agent 代理：VIP:18630 -> 本机 agent 实际端口
        let join_ips: Vec<String> = {
            let c = st.cluster.read().await;
            let self_ip = local_ip();
            let leader_ip = c.leader_id.as_ref()
                .and_then(|lid| c.nodes.iter().find(|n| &n.id == lid))
                .or_else(|| c.nodes.iter().find(|n| n.is_leader))
                .map(|n| n.ip.clone());
            let ro_ip = {
                let lid = c.leader_id.as_deref();
                c.nodes.iter().find(|n| Some(n.id.as_str()) != lid && n.online).map(|n| n.ip.clone())
                    .or_else(|| c.nodes.iter().find(|n| n.is_leader).map(|n| n.ip.clone()))
                    .or_else(|| c.nodes.first().map(|n| n.ip.clone()))
            };
            let mut v = Vec::new();
            if c.phase == Phase::Operational {
                if leader_ip.as_deref() == Some(self_ip.as_str()) && !c.vip_rw.is_empty() { v.push(c.vip_rw.clone()); }
                if ro_ip.as_deref() == Some(self_ip.as_str()) && !c.vip_ro.is_empty() && !v.contains(&c.vip_ro) { v.push(c.vip_ro.clone()); }
            }
            v
        };
        let stale_agent: Vec<String> = agent_handles.keys().filter(|v| !join_ips.contains(v)).cloned().collect();
        for vip in stale_agent {
            if let Some(h) = agent_handles.remove(&vip) { h.abort(); }
        }
        for vip in join_ips {
            if agent_handles.contains_key(&vip) { continue; }
            let Ok(addr) = format!("{}:{}", vip, AGENT_PUBLIC_PORT).parse::<SocketAddr>() else { continue; };
            if let Ok(listener) = TcpListener::bind(addr).await {
                let target = st.port;
                let h = tokio::spawn(accept_loop(listener, target));
                agent_handles.insert(vip, h);
            }
        }
    }
}
