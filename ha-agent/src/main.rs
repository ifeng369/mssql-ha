mod discover;
mod model;
mod net;
mod mssql;
mod pairing;
mod rpc;
mod setup;
mod update;
mod util;

use clap::{Parser, Subcommand};
use std::net::SocketAddr;

#[derive(Parser)]
#[command(name = "ha-agent", version)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// 启动 :18630 联合服务（前台；注册为 Service/systemd 后由系统拉起）
    Serve {
        #[arg(long, default_value_t = 18630)]
        port: u16,
    },
    /// 本机状态速查
    Status,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt().with_env_filter("info").try_init().ok();
    let cli = Cli::parse();
    let data_dir = data_dir();
    std::fs::create_dir_all(&data_dir).ok();

    match cli.cmd {
        Cmd::Status => {
            let st = rpc::AppState::new(data_dir, 18630);
            let c = st.cluster.read().await;
            println!("{}", serde_json::to_string_pretty(&*c).unwrap());
        }
        Cmd::Serve { port } => {
            let st = rpc::AppState::new(data_dir, port);
            // UDP :18631 广播发现应答 + mDNS 发布：只对“未入集群”的节点生效，
            // 加入集群后自动闭嘴（集群通过 VIP 访问，不再暴露节点）。
            tokio::spawn(discover::spawn_responder(st.clone()));
            tokio::spawn(discover::spawn_mdns(st.clone()));
            // 节点健康巡检：10 秒一轮刷新各节点在线/数据库运行状态（重装库 → 未就绪）
            tokio::spawn(rpc::spawn_peer_watch(st.clone()));
            let app = rpc::router(st);
            let addr = SocketAddr::from(([0, 0, 0, 0], port));
            tracing::info!("ha-agent listening on {}", addr);
            let listener = tokio::net::TcpListener::bind(addr).await?;
            axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await?;
        }
    }
    Ok(())
}

fn data_dir() -> std::path::PathBuf {
    if let Ok(v) = std::env::var("MSSQLHA_DATA_DIR") {
        let v = v.trim().to_string();
        if !v.is_empty() {
            return std::path::PathBuf::from(v);
        }
    }
    if let Some(base) = dirs::data_local_dir() {
        return base.join("MssqlHA");
    }
    std::path::PathBuf::from("./data")
}

