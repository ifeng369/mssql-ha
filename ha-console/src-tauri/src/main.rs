#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    // rustls 同时启用 aws-lc-rs 与 ring，显式安装进程级默认 provider，避免 builder()/握手 panic
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    mssqlha_console_lib::run();
}
