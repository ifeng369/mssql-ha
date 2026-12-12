use std::path::PathBuf;
use std::time::{Duration, Instant};

use rand::Rng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// 6位配对码：一次一废、5分钟过期、错3次锁1分钟、绑定机器指纹。
pub struct PairingManager {
    code_hash: Option<String>,
    expires_at: Option<Instant>,
    fail_count: u32,
    locked_until: Option<Instant>,
    node_fp: String,
}

#[derive(Serialize, Deserialize)]
struct PersistedNode {
    fp: String,
}

impl PairingManager {
    pub fn new(data_dir: &PathBuf) -> Self {
        let fp = load_or_create_fp(data_dir);
        Self { code_hash: None, expires_at: None, fail_count: 0, locked_until: None, node_fp: fp }
    }

    pub fn node_fp(&self) -> &str {
        &self.node_fp
    }

    /// 仅允许本机调用：由 HTTP 层限制对端为 127.0.0.1，CLI 直接调这里。
    pub fn issue_code(&mut self) -> (String, u64) {
        let code: String = {
            let mut rng = rand::thread_rng();
            format!("{:06}", rng.gen_range(0..1_000_000))
        };
        let mut h = Sha256::new();
        h.update(code.as_bytes());
        h.update(self.node_fp.as_bytes());
        self.code_hash = Some(hex::encode(h.finalize()));
        self.expires_at = Some(Instant::now() + Duration::from_secs(300));
        self.fail_count = 0;
        (code, 300)
    }

    pub fn verify(&mut self, code: &str) -> Result<(), String> {
        if let Some(until) = self.locked_until {
            if Instant::now() < until {
                return Err("错误次数过多，已锁定1分钟".into());
            }
            self.locked_until = None;
        }
        let exp = self.expires_at.ok_or("请先在本机生成配对码")?;
        if Instant::now() > exp {
            self.code_hash = None;
            return Err("配对码已过期，请重新生成".into());
        }
        let mut h = Sha256::new();
        h.update(code.as_bytes());
        h.update(self.node_fp.as_bytes());
        let got = hex::encode(h.finalize());
        if Some(got) == self.code_hash {
            self.code_hash = None; // 一次一废
            self.expires_at = None;
            self.fail_count = 0;
            Ok(())
        } else {
            self.fail_count += 1;
            if self.fail_count >= 3 {
                self.locked_until = Some(Instant::now() + Duration::from_secs(60));
                self.fail_count = 0;
                return Err("验证码错误，已锁定1分钟".into());
            }
            Err("验证码错误".into())
        }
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
    let _ = std::fs::write(&p, &fp);
    fp
}

mod hex {
    pub fn encode(bytes: impl AsRef<[u8]>) -> String {
        bytes.as_ref().iter().map(|b| format!("{:02x}", b)).collect()
    }
}
