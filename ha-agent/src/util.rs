//! agent 与 updater 共用的小工具（hex/base64/sha256/文件读写），零新依赖。

use sha2::{Digest, Sha256};

// updater 二进制只用到其中一部分，未用到的不告警（主程序侧都在用）
#[allow(dead_code)]
pub(crate) fn sha256_hex(s: &str) -> String {    let mut h = Sha256::new();
    h.update(s.as_bytes());
    hex_encode(h.finalize())
}

pub(crate) fn hex_encode(bytes: impl AsRef<[u8]>) -> String {
    bytes.as_ref().iter().map(|b| format!("{:02x}", b)).collect()
}

pub(crate) fn sha256_file(p: &std::path::Path) -> Result<String, String> {
    let bytes = std::fs::read(p).map_err(|e| format!("读取文件失败：{}", e))?;
    let mut h = Sha256::new();
    h.update(&bytes);
    Ok(hex_encode(h.finalize()))
}

/// 最小 base64 编码（备份下载/更新分发读包用）
#[allow(dead_code)]
pub(crate) fn b64_encode(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len() / 3 * 4 + 4);
    for ch in data.chunks(3) {
        let b0 = ch[0] as u32;
        let b1 = if ch.len() > 1 { ch[1] as u32 } else { 0 };
        let b2 = if ch.len() > 2 { ch[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if ch.len() > 1 { T[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if ch.len() > 2 { T[(n & 63) as usize] as char } else { '=' });
    }
    out
}

/// 最小 base64 解码（更新分发收包用）
#[allow(dead_code)]
pub(crate) fn decode_b64(s: &str) -> Result<Vec<u8>, String> {
    const T: &[u8; 256] = &{
        let mut t = [255u8; 256];
        let a = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut i = 0;
        while i < 64 {
            t[a[i] as usize] = i as u8;
            i += 1;
        }
        t
    };
    let bytes: Vec<u8> = s.bytes().filter(|b| *b != b'=' && !b.is_ascii_whitespace()).collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    let mut i = 0;
    while i + 4 <= bytes.len() {
        let mut n = 0u32;
        for k in 0..4 {
            let v = T[bytes[i + k] as usize];
            if v == 255 {
                return Err("base64 非法".into());
            }
            n = (n << 6) | v as u32;
        }
        out.push((n >> 16) as u8);
        out.push((n >> 8) as u8);
        out.push(n as u8);
        i += 4;
    }
    let pad = s.chars().rev().take_while(|c| *c == '=').count().min(2);
    for _ in 0..pad {
        out.pop();
    }
    Ok(out)
}
