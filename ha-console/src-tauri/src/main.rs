#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

// 普通 cargo release 不会启用 Tauri custom-protocol，产物会加载 http://localhost:5174。
#[cfg(all(not(debug_assertions), dev))]
compile_error!("禁止用普通 cargo build --release 构建控制端：这会生成依赖 localhost:5174 的开发模式程序。请使用 `pwsh -File ha-console/build.ps1` 或 `tauri build` 生成内嵌前端资源的发布版本。");

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--console-update-helper") {
        std::process::exit(mssqlha_console_lib::run_console_update_helper(&args));
    }
    // rustls 同时启用 aws-lc-rs 与 ring，显式安装进程级默认 provider，避免 builder()/握手 panic
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    mssqlha_console_lib::run();
}
