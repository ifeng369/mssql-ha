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

fn load_pins() -> HashMap<String, String> {
    std::fs::read_to_string(pins_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_pins(pins: &HashMap<String, String>) {
    if let Ok(s) = serde_json::to_string(pins) {
        let _ = std::fs::write(pins_path(), s);
    }
}

#[derive(Debug)]
struct PinVerifier {
    pins: std::sync::Arc<Mutex<HashMap<String, String>>>,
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
        let fp = hex(Sha256::digest(end_entity.as_ref()).as_slice());
        let key = format!("{:?}", server_name);
        let mut pins = self.pins.lock().unwrap();
        match pins.get(&key) {
            Some(p) if p == &fp => Ok(rustls::client::danger::ServerCertVerified::assertion()),
            Some(_) => Err(rustls::Error::InvalidCertificate(rustls::CertificateError::BadEncoding)),
            None => {
                pins.insert(key, fp);
                save_pins(&pins);
                Ok(rustls::client::danger::ServerCertVerified::assertion())
            }
        }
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

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

/// HTTPS 客户端（TOFU pin；首次连接记住指纹，后续不一致则拒绝）。
pub fn https_client(timeout: std::time::Duration) -> Result<reqwest::Client, String> {
    let pins = std::sync::Arc::new(Mutex::new(load_pins()));
    let provider = std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("HTTPS 客户端 TLS 配置失败：{e}"))?
        .dangerous()
        .with_custom_certificate_verifier(std::sync::Arc::new(PinVerifier { pins }))
        .with_no_client_auth();
    reqwest::Client::builder()
        .use_preconfigured_tls(cfg)
        .timeout(timeout)
        .build()
        .map_err(|e| format!("HTTPS 客户端构造失败：{}", e))
}
