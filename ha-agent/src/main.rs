mod model;
mod mssql;
mod pairing;
mod precheck;
mod rpc;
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
    /// 本机生成6位配对码（仅本机，5分钟有效）
    PairCode,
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
        Cmd::PairCode => {
            let mut p = pairing::PairingManager::new(&data_dir);
            let (code, exp) = p.issue_code();
            println!("{}", code);
            eprintln!("本机指纹已绑定，有效期 {}s，错3次锁1分钟", exp);
        }
        Cmd::Status => {
            let st = rpc::AppState::new(data_dir, 18630);
            let c = st.cluster.read().await;
            println!("{}", serde_json::to_string_pretty(&*c).unwrap());
        }
        Cmd::Serve { port } => {
            // UDP 18631 广播发现：下一版在此起 tokio::net::UdpSocket 监听/广播 hello；
            // V0.1 先保证 HTTP /rpc + 手动 IP 可用，同网段即可组网。
            let st = rpc::AppState::new(data_dir, port);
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
