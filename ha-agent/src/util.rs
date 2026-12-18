//! agent 与 updater 共用的小工具（hex/base64/sha256/文件读写/口令哈希/凭据加密），零新依赖。

use sha2::{Digest, Sha256};
use std::io::Read;

// updater 二进制只用到其中一部分，未用到的不告警（主程序侧都在用）
#[allow(dead_code)]
pub(crate) fn sha256_hex(s: &str) -> String {
    let mut h = Sha256::new();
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

/// 恒定时间比较，避免按字节泄露前缀。
pub(crate) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() { return false; }
    let mut d = 0u8;
    for (x, y) in a.iter().zip(b.iter()) { d |= x ^ y; }
    d == 0
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        let d = Sha256::digest(key);
        k[..32].copy_from_slice(&d);
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let mut ih = Sha256::new();
    ih.update(&ipad);
    ih.update(data);
    let inner = ih.finalize();
    let mut oh = Sha256::new();
    oh.update(&opad);
    oh.update(&inner);
    let out = oh.finalize();
    let mut r = [0u8; 32];
    r.copy_from_slice(&out);
    r
}

fn pbkdf2_sha256(password: &[u8], salt: &[u8], iterations: u32, out_len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(out_len);
    let mut block: u32 = 1;
    while out.len() < out_len {
        let mut input = Vec::with_capacity(salt.len() + 4);
        input.extend_from_slice(salt);
        input.extend_from_slice(&block.to_be_bytes());
        let mut u = hmac_sha256(password, &input);
        let mut acc = u;
        for _ in 1..iterations {
            u = hmac_sha256(password, &u);
            for i in 0..32 { acc[i] ^= u[i]; }
        }
        out.extend_from_slice(&acc);
        block += 1;
    }
    out.truncate(out_len);
    out
}

/// 新口令哈希：PBKDF2-HMAC-SHA256 带随机盐。格式 `pbkdf2-sha256$iter$saltHex$hashHex`。
pub(crate) fn hash_password(password: &str) -> String {
    use rand::RngCore;
    const ITERS: u32 = 120_000;
    let mut salt = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut salt);
    let dk = pbkdf2_sha256(password.as_bytes(), &salt, ITERS, 32);
    format!("pbkdf2-sha256${}${}${}", ITERS, hex_encode(salt), hex_encode(dk))
}

/// 校验口令：支持新 PBKDF2 哈希，也兼容旧版无盐 64 位 sha256（升级平滑）。
pub(crate) fn verify_password(password: &str, stored: &str) -> bool {
    let stored = stored.trim();
    if stored.is_empty() { return false; }
    if let Some(rest) = stored.strip_prefix("pbkdf2-sha256$") {
        let mut parts = rest.split('$');
        let (Some(iter_s), Some(salt_hex), Some(hash_hex)) = (parts.next(), parts.next(), parts.next()) else {
            return false;
        };
        let Ok(iters) = iter_s.parse::<u32>() else { return false; };
        if iters == 0 || iters > 2_000_000 || salt_hex.len() % 2 != 0 || hash_hex.len() != 64 { return false; }
        let salt = match decode_hex(salt_hex) { Ok(v) if v.len() >= 8 => v, _ => return false };
        let expected = match decode_hex(hash_hex) { Ok(v) => v, _ => return false };
        let dk = pbkdf2_sha256(password.as_bytes(), &salt, iters, expected.len());
        return ct_eq(&dk, &expected);
    }
    if stored.len() == 64 && stored.bytes().all(|b| b.is_ascii_hexdigit()) {
        let legacy = sha256_hex(password);
        return ct_eq(legacy.as_bytes(), stored.to_ascii_lowercase().as_bytes());
    }
    false
}

pub(crate) fn decode_hex(s: &str) -> Result<Vec<u8>, String> {
    if s.len() % 2 != 0 { return Err("十六进制长度非法".into()); }
    (0..s.len()).step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(|_| "十六进制非法".to_string()))
        .collect()
}

/// 对称加密（AES-256-GCM，密钥由 key_material 派生），用于配置落盘脱敏；新格式前缀 `v2:`。
#[allow(dead_code)]
pub(crate) fn encrypt_secret(plain: &str, key_material: &str) -> String {
    use aes_gcm::aead::Aead;
    use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
    use rand::RngCore;
    if plain.is_empty() { return String::new(); }
    let key = Sha256::digest(format!("mssql-ha-secret-v2|{}", key_material).as_bytes());
    let cipher = Aes256Gcm::new(&key);
    let mut nonce = [0u8; 12];
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    match cipher.encrypt(Nonce::from_slice(&nonce), plain.as_bytes()) {
        Ok(ct) => {
            let mut raw = nonce.to_vec();
            raw.extend_from_slice(&ct);
            format!("v2:{}", b64_encode(&raw))
        }
        Err(_) => String::new(),
    }
}

fn decrypt_secret_v1(enc: &str, key_material: &str) -> String {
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

#[allow(dead_code)]
pub(crate) fn decrypt_secret(enc: &str, key_material: &str) -> String {
    use aes_gcm::aead::{Aead, KeyInit};
    use aes_gcm::{Aes256Gcm, Nonce};
    let enc = enc.trim();
    if enc.is_empty() { return String::new(); }
    if let Some(rest) = enc.strip_prefix("v2:") {
        let Ok(raw) = decode_b64(rest) else { return String::new(); };
        if raw.len() < 12 + 16 { return String::new(); }
        let key = Sha256::digest(format!("mssql-ha-secret-v2|{}", key_material).as_bytes());
        let Ok(cipher) = Aes256Gcm::new_from_slice(&key) else { return String::new(); };
        return match cipher.decrypt(Nonce::from_slice(&raw[..12]), &raw[12..]) {
            Ok(p) => String::from_utf8_lossy(&p).to_string(),
            Err(_) => String::new(),
        };
    }
    decrypt_secret_v1(enc, key_material)
}

/// 新密文用本地 secret.key 解；旧版 XOR 密文回退用旧口令哈希解。
#[allow(dead_code)]
pub(crate) fn decrypt_secret_compat(enc: &str, local_key: &str, legacy_password_hash: &str) -> String {
    let enc = enc.trim();
    if enc.is_empty() { return String::new(); }
    if enc.starts_with("v2:") { decrypt_secret(enc, local_key) } else { decrypt_secret_v1(enc, legacy_password_hash) }
}

/// 本地凭据加密密钥（data_dir/secret.key，随机 32 字节）；首次生成，Unix 设 0600。
#[allow(dead_code)]
pub(crate) fn local_key(dir: &std::path::Path) -> String {
    let path = dir.join("secret.key");
    if let Ok(s) = std::fs::read_to_string(&path) {
        let s = s.trim().to_string();
        if s.len() >= 32 { return s; }
    }
    let _ = std::fs::create_dir_all(dir);
    let mut raw = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut raw);
    let key = hex_encode(raw);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let _ = std::fs::OpenOptions::new().create(true).write(true).truncate(true).mode(0o600).open(&path)
            .and_then(|mut f| std::io::Write::write_all(&mut f, key.as_bytes()));
    }
    #[cfg(not(unix))]
    {
        let _ = std::fs::write(&path, &key);
    }
    if !path.is_file() {
        tracing::error!("无法写入本地密钥文件 {}，使用内存密钥（重启后旧凭据将无法解密）", path.display());
    }
    key
}

/// 单段更新包文件名校验：仅 ASCII 字母数字 . _ -，非空、非 . / ..、长度 <= 128。
pub(crate) fn valid_update_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name != "."
        && name != ".."
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
}

/// 数据库名/目录段校验：非空、<=128、不含路径分隔符/控制字符/Windows 非法字符、非 . / ..
pub(crate) fn valid_db_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name != "."
        && name != ".."
        && !name.starts_with(' ')
        && !name.ends_with(' ')
        && !name.chars().any(|c| c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
}

/// 流式计算文件 SHA256（1MB 缓冲，不整文件读入内存）。
pub(crate) fn sha256_file(p: &std::path::Path) -> Result<String, String> {
    let mut f = std::fs::File::open(p).map_err(|e| format!("读取文件失败：{}", e))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = f.read(&mut buf).map_err(|e| format!("读取文件失败：{}", e))?;
        if n == 0 { break; }
        h.update(&buf[..n]);
    }
    Ok(hex_encode(h.finalize()))
}

/// 原子写文件：同目录临时文件 -> fsync -> rename；中途崩溃不会留下半截文件。
pub(crate) fn write_atomic(path: &std::path::Path, data: &[u8]) -> Result<(), String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let dir = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    std::fs::create_dir_all(dir).map_err(|e| format!("创建目录失败：{}", e))?;
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("state");
    let tmp = dir.join(format!(".{}.tmp-{}-{}", name, std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
    {
        let mut f = std::fs::File::create(&tmp).map_err(|e| format!("创建临时文件失败：{}", e))?;
        use std::io::Write;
        f.write_all(data).map_err(|e| format!("写入临时文件失败：{}", e))?;
        f.sync_all().map_err(|e| format!("同步临时文件失败：{}", e))?;
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("替换目标文件失败：{}", e));
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_hash_roundtrip_and_legacy() {
        let h = hash_password("correct horse battery");
        assert!(h.starts_with("pbkdf2-sha256$"));
        assert!(verify_password("correct horse battery", &h));
        assert!(!verify_password("wrong", &h));
        let legacy = sha256_hex("oldpass");
        assert!(verify_password("oldpass", &legacy));
        assert!(!verify_password("bad", &legacy));
    }

    #[test]
    fn secret_v2_roundtrip_and_legacy_fallback() {
        let enc = encrypt_secret("s3cret", "local-key");
        assert!(enc.starts_with("v2:"));
        assert_eq!(decrypt_secret_compat(&enc, "local-key", "ignored"), "s3cret");
        let old_enc = {
            let key = sha256_hex("mssql-ha-secret-v1|legacy-hash");
            let mut raw = Vec::new();
            let mut counter: u32 = 0;
            for chunk in "legacy".as_bytes().chunks(32) {
                let mut h = Sha256::new();
                h.update(key.as_bytes());
                h.update(counter.to_be_bytes());
                let block = h.finalize();
                for (b, k) in chunk.iter().zip(block.iter()) {
                    raw.push(b ^ k);
                }
                counter += 1;
            }
            b64_encode(&raw)
        };
        assert_eq!(decrypt_secret_compat(&old_enc, "new-key", "legacy-hash").starts_with("legacy"), true);
    }

    #[test]
    fn rejects_unsafe_names() {
        assert!(valid_update_name("ha-agent-windows-x64.exe"));
        assert!(!valid_update_name("../evil"));
        assert!(!valid_update_name("a/b"));
        assert!(valid_db_name("业务库_1"));
        assert!(!valid_db_name("../x"));
        assert!(!valid_db_name("a\\b"));
    }

    #[test]
    fn atomic_write_replaces_content() {
        let dir = std::env::temp_dir().join(format!("mssqlha-atomic-test-{}", std::process::id()));
        let p = dir.join("state.json");
        write_atomic(&p, b"one").unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "one");
        write_atomic(&p, b"two").unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "two");
        let _ = std::fs::remove_dir_all(dir);
    }
}
