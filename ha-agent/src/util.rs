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

/// 生成强随机密码（字母数字混合，长度 len）
#[allow(dead_code)]
pub(crate) fn random_password(len: usize) -> String {
    use rand::Rng;
    const CH: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789!@#$%";
    let mut rng = rand::thread_rng();
    (0..len).map(|_| CH[rng.gen_range(0..CH.len())] as char).collect()
}

/// 对称加密（SHA256 密钥流异或 + base64），仅用于配置落盘脱敏，明文不落盘
#[allow(dead_code)]
pub(crate) fn encrypt_secret(plain: &str, key_material: &str) -> String {
    if plain.is_empty() { return String::new(); }
    let key = sha256_hex(&format!("mssql-ha-secret-v1|{}", key_material));
    let mut out = Vec::with_capacity(plain.len());
    let mut counter: u32 = 0;
    let mut pos = 0usize;
    let data = plain.as_bytes();
    while pos < data.len() {
        let mut h = Sha256::new();
        h.update(key.as_bytes());
        h.update(counter.to_be_bytes());
        let block = h.finalize();
        for b in block.iter() {
            if pos >= data.len() { break; }
            out.push(data[pos] ^ b);
            pos += 1;
        }
        counter += 1;
    }
    b64_encode(&out)
}

#[allow(dead_code)]
pub(crate) fn decrypt_secret(enc: &str, key_material: &str) -> String {
    if enc.trim().is_empty() { return String::new(); }
    let Ok(data) = decode_b64(enc.trim()) else { return String::new(); };
    let key = sha256_hex(&format!("mssql-ha-secret-v1|{}", key_material));
    let mut out = Vec::with_capacity(data.len());
    let mut counter: u32 = 0;
    let mut pos = 0usize;
    while pos < data.len() {
        let mut h = Sha256::new();
        h.update(key.as_bytes());
        h.update(counter.to_be_bytes());
        let block = h.finalize();
        for b in block.iter() {
            if pos >= data.len() { break; }
            out.push(data[pos] ^ b);
            pos += 1;
        }
        counter += 1;
    }
    String::from_utf8_lossy(&out).to_string()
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
    // 只去掉空白，保留 '=' 填充符，按标准 base64 处理尾部不完整组
    let bytes: Vec<u8> = s.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    if bytes.len() % 4 != 0 {
        return Err("base64 长度非法".into());
    }
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    let mut i = 0;
    while i < bytes.len() {
        // 统计本组末尾的 '=' 数量（0/1/2），并把 '=' 视作 0 参与移位
        let mut pad = 0usize;
        let mut n = 0u32;
        for k in 0..4 {
            let c = bytes[i + k];
            if c == b'=' {
                pad += 1;
                n <<= 6;
            } else {
                let v = T[c as usize];
                if v == 255 {
                    return Err("base64 非法".into());
                }
                n = (n << 6) | v as u32;
            }
        }
        // pad 只允许出现在末组；这里保守地按组输出
        out.push((n >> 16) as u8);
        if pad < 2 {
            out.push((n >> 8) as u8);
        }
        if pad == 0 {
            out.push(n as u8);
        }
        i += 4;
    }
    Ok(out)
}
