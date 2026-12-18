//! 机器指纹（node_fp.txt）：仅用于控制端按 (fp, port) 去重发现结果。
//!
//! 配对码已弃用：节点未入集群时即可被局域网发现并直接建集群/加入；
//! 一旦加入集群，该节点停止应答广播与 mDNS（见 discover.rs）。

use std::path::PathBuf;

use rand::Rng;

pub struct PairingManager {
    node_fp: String,
}

impl PairingManager {
    pub fn new(data_dir: &PathBuf) -> Self {
        Self { node_fp: load_or_create_fp(data_dir) }
    }

    pub fn node_fp(&self) -> &str {
        &self.node_fp
    }
}

fn load_or_create_fp(data_dir: &PathBuf) -> String {
    let p = data_dir.join("node_fp.txt");
    if let Ok(s) = std::fs::read_to_string(&p) {
        let s = s.trim().to_string();
        if !s.is_empty() {
            return s;
        }
    }
    let fp = format!("{:x}", rand::thread_rng().gen::<u128>());
    let _ = std::fs::create_dir_all(data_dir);
    if let Err(e) = crate::util::write_atomic(&p, fp.as_bytes()) { tracing::error!("write node_fp failed: {}", e); }
    fp
}
