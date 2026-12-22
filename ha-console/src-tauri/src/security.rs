//! 控制端安全：发现包解密 + HTTPS TOFU pin 客户端（与 agent 端 security.rs 同口径）。
use base64::Engine;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Mutex;

// shortcut: 产品级固定密钥，仅做发现包混淆（非强保密），与 agent 端 discover_key 一致；升级时更换此串即失效重配。
fn discover_key() -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"mssqlha-discover-v1");
    let r = h.finalize();
    let mut k = [0u8; 32];
    k.copy_from_slice(&r);
    k
}

/// 解密 agent 发现回包：base64(nonce[12] || ciphertext+tag)。
pub fn discover_decrypt(payload: &str) -> Option<serde_json::Value> {
    use aes_gcm::aead::{Aead, KeyInit};
    use aes_gcm::{Aes256Gcm, Nonce};
    let raw = base64::engine::general_purpose::STANDARD.decode(payload.trim()).ok()?;
    if raw.len() < 12 + 16 { return None; }
    let cipher = Aes256Gcm::new_from_slice(&discover_key()).ok()?;
    let plain = cipher.decrypt(Nonce::from_slice(&raw[..12]), &raw[12..]).ok()?;
    serde_json::from_slice(&plain).ok()
}

fn pins_path() -> std::path::PathBuf {
    let base = std::env::var("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir())
        .join("MssqlHA");
    let _ = std::fs::create_dir_all(&base);
    base.join("console-tls-pins.json")
}

#[derive(Debug, Default)]
pub struct ConsolePinState {
    pub pins: HashMap<String, String>,
    pub pending: HashMap<String, String>,
    pub path: std::path::PathBuf,
}

impl ConsolePinState {
    pub fn load() -> Self {
        let path = pins_path();
        let pins = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Self { pins, pending: HashMap::new(), path }
    }

    fn pin_remove_key(host: &str) -> Option<String> {
        let host = host.trim().trim_start_matches('[').trim_end_matches(']');
        if host.is_empty() { return None; }
        let sn = rustls::pki_types::ServerName::try_from(host.to_string()).ok()?;
        Some(format!("{:?}", sn))
    }

    pub fn remove_host(&mut self, host: &str) -> Result<usize, String> {
        let Some(key) = Self::pin_remove_key(host) else { return Ok(0); };
        let before = self.pins.len();
        self.pins.remove(&key);
        self.pending.remove(&key);
        if self.pins.len() != before {
            let json = serde_json::to_string_pretty(&self.pins).map_err(|e| e.to_string())?;
            let tmp = self.path.with_extension(format!("tmp-{}", std::process::id()));
            std::fs::write(&tmp, json).map_err(|e| e.to_string())?;
            std::fs::rename(&tmp, &self.path).map_err(|e| e.to_string())?;
            Ok(before - self.pins.len())
        } else {
            Ok(0)
        }
    }

    pub fn commit(&mut self) -> Result<(), String> {
        if self.pending.is_empty() { return Ok(()); }
        for (k, v) in self.pending.drain() {
            self.pins.insert(k, v);
        }
        let json = serde_json::to_string_pretty(&self.pins).map_err(|e| e.to_string())?;
        let tmp = self.path.with_extension(format!("tmp-{}", std::process::id()));
        std::fs::write(&tmp, json).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &self.path).map_err(|e| e.to_string())
    }

    pub fn discard(&mut self) {
        self.pending.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remove_host_removes_saved_key_and_pending() {
        let key = ConsolePinState::pin_remove_key("192.168.18.213").expect("pin key");
        assert_eq!(key, "IpAddress(V4(Ipv4Addr([192, 168, 18, 213])))");
        let dir = std::env::temp_dir().join(format!("mssqlha-console-pin-remove-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("console-tls-pins.json");
        let mut state = ConsolePinState {
            pins: HashMap::from([(key.clone(), "fp".into())]),
            pending: HashMap::from([(key.clone(), "fp".into())]),
            path: path.clone(),
        };
        assert_eq!(state.remove_host("192.168.18.213").unwrap(), 1);
        assert!(!state.pins.contains_key(&key));
        assert!(!state.pending.contains_key(&key));
        assert!(!std::fs::read_to_string(&path).unwrap().contains("213"));
        assert_eq!(state.remove_host("192.168.18.213").unwrap(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[derive(Debug)]
struct PinVerifier {
    state: std::sync::Arc<Mutex<ConsolePinState>>,
    allow_pending: bool,
}

impl rustls::client::danger::ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        let leaf_fp = hex(Sha256::digest(end_entity.as_ref()).as_slice());
        let fp = spki_fingerprint(end_entity.as_ref())
            .ok_or_else(|| rustls::Error::General("TLS 证书公钥解析失败".into()))?;
        let key = format!("{:?}", server_name);
        let mut state = self.state.lock().unwrap();
        match state.pins.get(&key).cloned() {
            Some(prev) if prev == fp => {}
            Some(prev) if prev == leaf_fp => {
                state.pins.insert(key.clone(), fp);
                let _ = state.commit();
            }
            Some(_) => {
                // VIP 漂移：VIP 地址的证书会变成集群内另一台节点的证书。如果该证书指纹
                // 已经作为某个已知节点被信任（例如节点 IP 的 pin），接受并把当前 VIP key
                // 更新到新指纹，避免每次切换主节点都要求手工清 pin/重启控制台。
                if state.pins.values().any(|p| p == &fp || p == &leaf_fp) {
                    state.pins.insert(key.clone(), fp);
                    let _ = state.commit();
                } else {
                    return Err(rustls::Error::General(format!(
                        "节点公钥指纹变化，拒绝连接 {}（如已移除/重装节点，请更新成员信任后删除 {}）",
                        key,
                        state.path.display()
                    )));
                }
            }
            None if self.allow_pending => {
                // 首次连接只临时记录，认证成功后由 quick_connect 提交
                state.pending.insert(key, fp);
            }
            None => {
                return Err(rustls::Error::General(format!("节点 {} 尚未建立 TLS 信任，拒绝自动连接", key)));
            }
        }
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message, cert, dss,
            &rustls::crypto::aws_lc_rs::default_provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message, cert, dss,
            &rustls::crypto::aws_lc_rs::default_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        rustls::crypto::aws_lc_rs::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn der_tlv(buf: &[u8], pos: &mut usize) -> Option<(u8, usize, usize)> {
    let tag = *buf.get(*pos)?;
    *pos += 1;
    let first = *buf.get(*pos)?;
    *pos += 1;
    let len = if first & 0x80 == 0 {
        first as usize
    } else {
        let n = (first & 0x7f) as usize;
        if n == 0 || n > 4 { return None; }
        let mut v = 0usize;
        for _ in 0..n {
            v = (v << 8) | *buf.get(*pos)? as usize;
            *pos += 1;
        }
        v
    };
    let val_start = *pos;
    let end = val_start.checked_add(len)?;
    if end > buf.len() { return None; }
    *pos = end;
    Some((tag, val_start, end))
}

fn spki_fingerprint(cert_der: &[u8]) -> Option<String> {
    let mut pos = 0;
    let (tag, _, cert_end) = der_tlv(cert_der, &mut pos)?;
    if tag != 0x30 || cert_end != cert_der.len() { return None; }
    let mut p = 0;
    let (_, cert_vstart, _) = der_tlv(cert_der, &mut p)?;
    let mut q = cert_vstart;
    let (tbs_tag, tbs_vstart, _) = der_tlv(cert_der, &mut q)?;
    if tbs_tag != 0x30 { return None; }
    let mut r = tbs_vstart;
    let first_start = r;
    let (first_tag, _, _) = der_tlv(cert_der, &mut r)?;
    if first_tag != 0xa0 { r = first_start; }
    for _ in 0..5 { der_tlv(cert_der, &mut r)?; }
    let spki_start = r;
    let (spki_tag, _, spki_end) = der_tlv(cert_der, &mut r)?;
    if spki_tag != 0x30 { return None; }
    Some(hex(Sha256::digest(&cert_der[spki_start..spki_end]).as_slice()))
}

const PUBLISH_PUBKEY: [u8; 32] = [
    0xef, 0x89, 0x70, 0xcb, 0x12, 0x6a, 0xca, 0x6e, 0x82, 0x7d, 0x4c, 0xc6, 0x39, 0x54, 0x0a, 0x61,
    0x01, 0xf2, 0x55, 0x2e, 0x36, 0x80, 0xcb, 0xea, 0xc0, 0x41, 0xec, 0x31, 0xfa, 0x7c, 0x0a, 0x3e,
];

fn sha256_file_hex(path: &std::path::Path) -> Result<String, String> {
    use std::io::Read;
    let mut f = std::fs::File::open(path).map_err(|e| format!("打开文件失败：{}", e))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = f.read(&mut buf).map_err(|e| format!("读取文件失败：{}", e))?;
        if n == 0 { break; }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{:02x}", b)).collect())
}

fn hex_decode(s: &str) -> Result<Vec<u8>, String> {
    if s.len() % 2 != 0 { return Err("十六进制长度非法".into()); }
    (0..s.len()).step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(|_| "十六进制非法".to_string()))
        .collect()
}

pub fn verify_signature(file: &std::path::Path, sig_hex: &str) -> Result<bool, String> {
    let sig_hex = sig_hex.trim();
    if sig_hex.is_empty() { return Err("更新包缺少 Ed25519 签名，拒绝".into()); }
    if sig_hex.len() != 128 || !sig_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("签名长度或格式非法".into());
    }
    use ed25519_dalek::{Signature, Verifier, VerifyingKey};
    let sig_bytes: Vec<u8> = (0..sig_hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&sig_hex[i..i + 2], 16))
        .collect::<Result<_, _>>()
        .map_err(|_| "签名十六进制非法".to_string())?;
    let sig = Signature::from_slice(&sig_bytes).map_err(|e| format!("签名格式非法：{}", e))?;
    let vk = VerifyingKey::from_bytes(&PUBLISH_PUBKEY).map_err(|e| format!("公钥非法：{}", e))?;
    let hex_digest = sha256_file_hex(file)?;
    let digest: [u8; 32] = hex_decode(&hex_digest)?.try_into().map_err(|_| "摘要长度非法".to_string())?;
    Ok(vk.verify(&digest, &sig).is_ok())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

/// HTTPS 客户端（TOFU pin；未知证书默认拒绝，用户认证流程显式允许 pending）。
pub fn https_client_with_state(
    timeout: std::time::Duration,
    state: std::sync::Arc<Mutex<ConsolePinState>>,
    allow_pending: bool,
) -> Result<reqwest::Client, String> {
    let provider = std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("HTTPS 客户端 TLS 配置失败：{e}"))?
        .dangerous()
        .with_custom_certificate_verifier(std::sync::Arc::new(PinVerifier { state, allow_pending }))
        .with_no_client_auth();
    reqwest::Client::builder()
        .use_preconfigured_tls(cfg)
        .timeout(timeout)
        .build()
        .map_err(|e| format!("HTTPS 客户端构造失败：{}", e))
}

/// 后台扫描/探测：不允许首次建立信任，避免伪造节点抢先污染 pin。
pub fn https_client(timeout: std::time::Duration) -> Result<reqwest::Client, String> {
    https_client_with_state(timeout, std::sync::Arc::new(Mutex::new(ConsolePinState::load())), false)
}