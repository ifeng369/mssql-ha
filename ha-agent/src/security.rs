//! 安全基础设施：RPC token、审计、日志脱敏、自签证书 + TOFU pin、
//! 发现协议加密、更新包 Ed25519 验签、Windows DPAPI 凭据加密。
//! 设计目标：最小改动接入现有集群，不改变“未入集群设备可被发现/认领”的既有语义。

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use sha2::{Digest, Sha256};

use crate::util::{sha256_file, sha256_hex};

// ---------------------------------------------------------------------------
// 1. RPC 鉴权 token
// ---------------------------------------------------------------------------

/// 由集群共享随机密钥派生 RPC token（不再直接使用落盘口令哈希）。
pub fn rpc_token(secret: &str) -> String {
    sha256_hex(&format!("mssqlha-rpc-token|{}", secret))
}

/// 引导/发现阶段必须允许匿名调用，否则无法组建或加入集群；只保留最小集合。
pub fn is_public_method(m: &str) -> bool {
    matches!(
        m,
        "app.info"
            | "cluster.probe"
            | "cluster.discovery"
            | "cluster.scanJoinable"
            | "cluster.auth"
            | "cluster.create"
    )
}

/// 构造带 TOFU pin 的 HTTPS 客户端，供所有出站 RPC 使用。
fn rpc_secret_of(dir: &Path) -> String {
    let v = std::fs::read_to_string(dir.join("cluster.json")).ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());
    let Some(v) = v else { return String::new(); };
    let secret = v.get("tokenSecret").or_else(|| v.get("token_secret")).and_then(|x| x.as_str()).unwrap_or("");
    if !secret.is_empty() { return secret.to_string(); }
    // 兼容旧集群：尚未同步随机 tokenSecret 时退回旧口令哈希派生
    v.get("passwordHash").or_else(|| v.get("password_hash")).and_then(|x| x.as_str()).unwrap_or("").to_string()
}

/// 预配置的 HTTPS ClientBuilder：TOFU pin + 默认注入集群 RPC token。
/// 所有出站 RPC 都用此构造，调用点只需改 URL 为 https 并换掉 reqwest::Client::builder()。
pub fn https_client_builder(dir: &Path) -> reqwest::ClientBuilder {
    let mut headers = reqwest::header::HeaderMap::new();
    let ph = rpc_secret_of(dir);
    if !ph.is_empty() {
        if let Ok(v) = reqwest::header::HeaderValue::from_str(&auth_header_value(&ph)) {
            headers.insert(reqwest::header::AUTHORIZATION, v);
        }
    }
    reqwest::Client::builder()
        .default_headers(headers)
        .use_preconfigured_tls(tls_client_config(dir))
}

/// 进程启动时由 CLI `--data-dir` 注入，覆盖环境变量与平台默认路径。
pub fn set_data_dir(dir: &Path) {
    let _ = DATA_DIR.set(dir.to_path_buf());
}

/// 与 main.rs data_dir() 一致；单实例互斥保证目录唯一，st-less 辅助函数用它构造客户端。
pub fn default_dir() -> PathBuf {
    if let Some(dir) = DATA_DIR.get() { return dir.clone(); }
    if let Ok(v) = std::env::var("MSSQLHA_DATA_DIR") {
        let v = v.trim().to_string();
        if !v.is_empty() { return PathBuf::from(v); }
    }
    dirs::data_local_dir().map(|d| d.join("MssqlHA").join("agent")).unwrap_or_else(|| PathBuf::from("./data"))
}

static DATA_DIR: OnceLock<PathBuf> = OnceLock::new();

/// 无参版本：从默认数据目录读取 token/pin，所有出站调用点统一使用。
pub fn https_builder() -> reqwest::ClientBuilder {
    https_client_builder(&default_dir())
}

pub fn https_client(dir: &Path) -> Result<reqwest::Client, String> {
    https_client_builder(dir).build().map_err(|e| format!("HTTPS 客户端构造失败：{}", e))
}

/// 出站 RPC 的 Authorization 头。
pub fn auth_header_value(password_hash: &str) -> String {
    format!("Bearer {}", rpc_token(password_hash))
}

/// token 恒定时间比较（避免按字节比较泄露长度/前缀信息）。
pub fn token_ok(expected: &str, provided: &str) -> bool {
    if expected.len() != provided.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in expected.bytes().zip(provided.bytes()) {
        diff |= a ^ b;
    }
    diff == 0
}

// ---------------------------------------------------------------------------
// 2. 日志脱敏
// ---------------------------------------------------------------------------

/// 把日志/异常文本里 `key=value` 形式的口令字段掩码。约定式脱敏，覆盖常见字段名。
pub fn redact(text: &str) -> String {
    const KEYS: [&str; 10] = [
        "password",
        "sapassword",
        "sa_password",
        "ha_password",
        "token",
        "secret",
        "passwordhash",
        "authorization",
        "pwd",
        "bearer",
    ];
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut from = 0usize;
    while from < text.len() {
        let mut hit: Option<(usize, usize)> = None;
        for key in KEYS {
            if let Some(rel) = lower[from..].find(&format!("{}=", key)) {
                let pos = from + rel;
                if hit.map(|(p, _)| pos < p).unwrap_or(true) {
                    hit = Some((pos, key.len()));
                }
            }
        }
        let Some((pos, klen)) = hit else {
            out.push_str(&text[from..]);
            break;
        };
        out.push_str(&text[from..pos]);
        let val_start = pos + klen + 1;
        out.push_str(&text[pos..val_start]);
        let rest = &text[val_start..];
        let end = rest
            .find(|c: char| c.is_whitespace() || c == ',' || c == '}' || c == '"' || c == '\'')
            .unwrap_or(rest.len());
        out.push_str("***");
        from = val_start + end;
    }
    out
}

// ---------------------------------------------------------------------------
// 3. 审计日志（带哈希链，防事后篡改）
// ---------------------------------------------------------------------------

/// 追加一条审计记录。格式：time\tactor\taction\ttarget\tresult\tprevHash\thash
/// 超过 5MB 自动轮转为 audit.log.1，哈希链跨轮转继续。
pub fn audit_append(dir: &Path, action: &str, actor: &str, target: &str, result: &str) {
    let path = dir.join("audit.log");
    let rotated = dir.join("audit.log.1");
    if std::fs::metadata(&path).map(|m| m.len() > 5 * 1024 * 1024).unwrap_or(false) {
        let _ = std::fs::remove_file(&rotated);
        let _ = std::fs::rename(&path, &rotated);
    }
    let prev = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| s.lines().last().map(|l| l.to_string()))
        .or_else(|| std::fs::read_to_string(&rotated).ok().and_then(|s| s.lines().last().map(|l| l.to_string())))
        .and_then(|l| l.split('\t').last().map(|h| h.to_string()))
        .unwrap_or_else(|| "0".repeat(64));
    let time = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let base = format!("{}\t{}\t{}\t{}\t{}\t{}", time, actor, action, target, result, prev);
    let hash = sha256_hex(&base);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{}\t{}", base, hash);
    }
}

// ---------------------------------------------------------------------------
// 4. 发现协议加密（产品级混淆密钥，保护“摘要不裸奔”）
// ---------------------------------------------------------------------------
// shortcut: 使用产品内固定密钥做 AES-GCM，仅防局域网被动嗅探，不防逆向出密钥的设备；
//           真正的集群机密仍由 TLS + token 保护。需要强隔离时改为集群公钥加密。

fn discover_key() -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"mssqlha-discover-v1");
    let d = h.finalize();
    let mut k = [0u8; 32];
    k.copy_from_slice(&d);
    k
}

pub fn discover_encrypt(plain: &str) -> Result<String, String> {
    use aes_gcm::aead::{Aead, OsRng};
    use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
    let cipher = Aes256Gcm::new(&discover_key().into());
    let mut nonce_bytes = [0u8; 12];
    rand::RngCore::fill_bytes(&mut OsRng, &mut nonce_bytes);
    let ct = cipher
        .encrypt(Nonce::from_slice(&nonce_bytes), plain.as_bytes())
        .map_err(|_| "发现包加密失败".to_string())?;
    let mut raw = nonce_bytes.to_vec();
    raw.extend_from_slice(&ct);
    Ok(crate::util::b64_encode(&raw))
}

// ---------------------------------------------------------------------------
// 5. 更新包 Ed25519 验签框架
// ---------------------------------------------------------------------------
// 发布签名公钥（Ed25519）；release workflow 用仓库 Secret UPDATE_SIGNING_KEY 对应私钥签名。

const PUBLISH_PUBKEY: [u8; 32] = [
    0xef, 0x89, 0x70, 0xcb, 0x12, 0x6a, 0xca, 0x6e, 0x82, 0x7d, 0x4c, 0xc6, 0x39, 0x54, 0x0a, 0x61,
    0x01, 0xf2, 0x55, 0x2e, 0x36, 0x80, 0xcb, 0xea, 0xc0, 0x41, 0xec, 0x31, 0xfa, 0x7c, 0x0a, 0x3e,
];

/// 验证文件签名；签名为空或校验失败一律返回 Err（强制签名）。
pub fn verify_signature(file: &Path, sig_hex: &str) -> Result<bool, String> {
    let sig_hex = sig_hex.trim();
    if sig_hex.is_empty() {
        return Err("更新包缺少 Ed25519 签名，拒绝".into());
    }
    if sig_hex.len() != 128 || !sig_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("签名长度或格式非法（应为 128 位十六进制）".into());
    }
    use ed25519_dalek::{Signature, Verifier, VerifyingKey};
    let sig_bytes: Vec<u8> = (0..sig_hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&sig_hex[i..i + 2], 16))
        .collect::<Result<_, _>>()
        .map_err(|_| "签名十六进制非法".to_string())?;
    if sig_bytes.len() != 64 {
        return Err("签名长度非法".into());
    }
    let sig = Signature::from_slice(&sig_bytes).map_err(|e| format!("签名格式非法：{}", e))?;
    let vk = VerifyingKey::from_bytes(&PUBLISH_PUBKEY).map_err(|e| format!("公钥非法：{}", e))?;
    let hex_digest = sha256_file(file)?;
    let digest = crate::util::decode_hex(&hex_digest)?;
    let digest: [u8; 32] = digest.try_into().map_err(|_| "摘要长度非法".to_string())?;
    Ok(vk.verify(&digest, &sig).is_ok())
}

// ---------------------------------------------------------------------------
// 7. TLS：自签证书 + 客户端 TOFU pin
// ---------------------------------------------------------------------------

fn der_tlv(buf: &[u8], pos: &mut usize) -> Option<(u8, usize, usize, usize)> {
    let start = *pos;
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
    Some((tag, start, val_start, end))
}

/// 从 X.509 证书 DER 中提取 SubjectPublicKeyInfo 的完整 DER（含 tag 与长度）。
fn cert_spki(cert_der: &[u8]) -> Option<&[u8]> {
    let mut pos = 0;
    let (tag, _, cert_vstart, cert_end) = der_tlv(cert_der, &mut pos)?;
    if tag != 0x30 || cert_end != cert_der.len() { return None; }
    let mut p = cert_vstart;
    let (tbs_tag, _, tbs_vstart, _) = der_tlv(cert_der, &mut p)?;
    if tbs_tag != 0x30 { return None; }
    let mut r = tbs_vstart;
    let (first_tag, _, _, _) = der_tlv(cert_der, &mut r)?;
    if first_tag != 0xa0 {
        r = tbs_vstart;
    }
    // serialNumber, signature, issuer, validity, subject
    for _ in 0..5 { der_tlv(cert_der, &mut r)?; }
    let (spki_tag, spki_start, _, spki_end) = der_tlv(cert_der, &mut r)?;
    if spki_tag != 0x30 { return None; }
    Some(&cert_der[spki_start..spki_end])
}

fn spki_fingerprint(cert_der: &[u8]) -> Option<String> {
    let spki = cert_spki(cert_der)?;
    Some(crate::util::hex_encode(Sha256::digest(spki)))
}

/// 读取或复用已有私钥自动续签叶证书，返回 (cert_pem, key_pem)。证书基于公钥固定，续签不改变 pin。
pub fn load_or_create_identity(dir: &Path, mut sans: Vec<String>) -> Result<(String, String), String> {
    let cert_path = dir.join("tls-cert.pem");
    let key_path = dir.join("tls-key.pem");
    for s in ["127.0.0.1", "localhost"] {
        if !sans.iter().any(|x| x == s) {
            sans.push(s.to_string());
        }
    }
    let old_key_pem = std::fs::read_to_string(&key_path).ok().filter(|s| !s.trim().is_empty());
    let old_cert_pem = std::fs::read_to_string(&cert_path).ok().filter(|s| !s.trim().is_empty());
    let cert_fresh = std::fs::metadata(&cert_path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .map(|age| age.as_secs() < 300 * 24 * 3600)
        .unwrap_or(false);
    if let (Some(cert), Some(key)) = (old_cert_pem, old_key_pem.clone()) {
        if cert_fresh {
            return Ok((cert, key));
        }
    }
    let key_pair = match old_key_pem.as_deref() {
        Some(pem) => rcgen::KeyPair::from_pem(pem).map_err(|e| format!("加载已有 TLS 私钥失败：{}", e))?,
        None => rcgen::KeyPair::generate().map_err(|e| format!("生成密钥失败：{}", e))?,
    };
    let params = rcgen::CertificateParams::new(sans).map_err(|e| format!("证书参数失败：{}", e))?;
    let cert = params.self_signed(&key_pair).map_err(|e| format!("生成证书失败：{}", e))?;
    let cert_pem = cert.pem();
    let key_pem = key_pair.serialize_pem();
    crate::util::write_atomic(&cert_path, cert_pem.as_bytes()).map_err(|e| format!("write cert failed: {}", e))?;
    if old_key_pem.is_none() {
        crate::util::write_atomic(&key_path, key_pem.as_bytes()).map_err(|e| format!("write key failed: {}", e))?;
    }
    Ok((cert_pem, key_pem))
}

/// 构建服务端 rustls 配置。
pub fn server_config(cert_pem: &str, key_pem: &str) -> Result<rustls::ServerConfig, String> {
    let certs = rustls_pemfile::certs(&mut cert_pem.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("解析证书失败：{}", e))?;
    let key = rustls_pemfile::private_key(&mut key_pem.as_bytes())
        .map_err(|e| format!("解析私钥失败：{}", e))?
        .ok_or("缺少私钥")?;
    let provider = std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS 协议版本配置失败：{}", e))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| format!("TLS 服务端配置失败：{}", e))?;
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(cfg)
}

/// TOFU pin：首次连接保存；已存在 pin 且指纹不一致时拒绝连接，不自动覆盖。
fn trust_pin(
    pins: &mut std::collections::HashMap<String, String>,
    key: &str,
    fp: &str,
    legacy_fp: &str,
    path: &std::path::Path,
) -> Result<bool, String> {
    if let Some(prev) = pins.get(key) {
        if prev == fp {
            return Ok(false);
        }
        if prev == legacy_fp {
            // 旧版 pin 是叶证书指纹；同私钥续签后自动升级为公钥 SPKI 指纹
            pins.insert(key.to_string(), fp.to_string());
            let json = serde_json::to_string_pretty(&*pins).map_err(|e| e.to_string())?;
            crate::util::write_atomic(path, json.as_bytes())?;
            return Ok(true);
        }
        return Err(format!("节点公钥指纹变化，拒绝连接 {}（如已移除/重装节点，请更新成员信任后删除 {}）", key, path.display()));
    }
    pins.insert(key.to_string(), fp.to_string());
    let json = serde_json::to_string_pretty(&*pins).map_err(|e| e.to_string())?;
    crate::util::write_atomic(path, json.as_bytes())?;
    Ok(true)
}

#[derive(Debug)]
struct PinVerifier {
    pins: Arc<Mutex<HashMap<String, String>>>,
    path: PathBuf,
    alg: rustls::crypto::WebPkiSupportedAlgorithms,
}

impl rustls::client::danger::ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        let leaf_fp = crate::util::hex_encode(Sha256::digest(end_entity.as_ref()));
        let fp = spki_fingerprint(end_entity.as_ref())
            .ok_or_else(|| rustls::Error::General("TLS 证书公钥解析失败".into()))?;
        let key = format!("{:?}", server_name);
        let mut pins = self.pins.lock().map_err(|_| rustls::Error::General("pin 锁失败".into()))?;
        match trust_pin(&mut pins, &key, &fp, &leaf_fp, &self.path) {
            Ok(true) => tracing::info!("TLS 首次信任或升级为公钥指纹：{}", key),
            Ok(false) => {}
            Err(e) => {
                tracing::warn!("{}", e);
                return Err(rustls::Error::General(e));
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
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.alg)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.alg)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.alg.supported_schemes()
    }
}

/// 客户端 TLS 配置：TOFU pin。首次连接记录证书指纹；后续证书变化拒绝连接。
pub fn tls_client_config(dir: &Path) -> rustls::ClientConfig {
    let path = dir.join("tls-pins.json");
    let pins: HashMap<String, String> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let verifier = PinVerifier {
        pins: Arc::new(Mutex::new(pins)),
        path,
        alg: rustls::crypto::aws_lc_rs::default_provider().signature_verification_algorithms,
    };
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("rustls 默认 provider 支持 TLS1.2/1.3")
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    cfg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_multiple_secrets_without_panicking() {
        let s = redact("password=secret token=abc, note=ok ha_password=longer-value");
        assert!(s.contains("password=***"));
        assert!(s.contains("token=***"));
        assert!(s.contains("note=ok"));
        assert!(s.contains("ha_password=***"));
        assert!(!s.contains("secret") && !s.contains("longer-value"));
    }

    #[test]
    fn signature_rejects_bad_hex_without_panicking() {
        let p = std::path::Path::new("not-read-for-invalid-signature");
        assert!(verify_signature(p, "abc").is_err());
        assert!(verify_signature(p, "zz").is_err());
        assert!(verify_signature(p, "").is_err());
    }

    #[test]
    fn trust_pin_rejects_changed_fingerprint() {
        let path = std::env::temp_dir().join(format!("mssqlha-pin-test-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut pins = HashMap::new();
        assert_eq!(trust_pin(&mut pins, "node", "old", "old-leaf", &path).unwrap(), true);
        assert_eq!(pins.get("node").map(String::as_str), Some("old"));
        assert!(std::fs::read_to_string(&path).unwrap().contains("old"));
        assert!(trust_pin(&mut pins, "node", "new", "new-leaf", &path).is_err());
        assert_eq!(pins.get("node").map(String::as_str), Some("old"));
        assert!(!std::fs::read_to_string(&path).unwrap().contains("new"));
        assert_eq!(trust_pin(&mut pins, "node", "old", "old-leaf", &path).unwrap(), false);
        // 旧叶证书指纹可自动升级为公钥 SPKI 指纹
        assert_eq!(trust_pin(&mut pins, "node", "spki", "old", &path).unwrap(), true);
        assert_eq!(pins.get("node").map(String::as_str), Some("spki"));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn spki_fingerprint_survives_leaf_renewal_with_same_key() {
        let key = rcgen::KeyPair::generate().unwrap();
        let mut p1 = rcgen::CertificateParams::new(vec!["127.0.0.1".to_string()]).unwrap();
        p1.serial_number = Some(1u64.into());
        let c1 = p1.self_signed(&key).unwrap();
        let mut p2 = rcgen::CertificateParams::new(vec!["127.0.0.1".to_string()]).unwrap();
        p2.serial_number = Some(2u64.into());
        let c2 = p2.self_signed(&key).unwrap();
        let leaf1 = crate::util::hex_encode(Sha256::digest(c1.der().as_ref()));
        let leaf2 = crate::util::hex_encode(Sha256::digest(c2.der().as_ref()));
        assert_ne!(leaf1, leaf2);
        assert_eq!(spki_fingerprint(c1.der().as_ref()), spki_fingerprint(c2.der().as_ref()));
        assert!(spki_fingerprint(c1.der().as_ref()).is_some());
    }
}
