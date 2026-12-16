//! 安全基础设施：RPC token、审计、日志脱敏、自签证书 + TOFU pin、
//! 发现协议加密、更新包 Ed25519 验签、Windows DPAPI 凭据加密。
//! 设计目标：最小改动接入现有集群，不改变“未入集群设备可被发现/认领”的既有语义。

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};

use crate::util::{decode_b64, sha256_hex};

// ---------------------------------------------------------------------------
// 1. RPC 鉴权 token
// ---------------------------------------------------------------------------

/// 由集群共享口令哈希派生 RPC token；集群内各节点/控制台口令一致即可互认。
pub fn rpc_token(password_hash: &str) -> String {
    sha256_hex(&format!("mssqlha-rpc-token|{}", password_hash))
}

/// 引导/发现阶段必须允许匿名调用，否则无法组建或加入集群。
pub fn is_public_method(m: &str) -> bool {
    matches!(
        m,
        "app.info"
            | "cluster.probe"
            | "cluster.discover"
            | "cluster.scanLan"
            | "cluster.scanJoinable"
            | "cluster.auth"
            | "cluster.create"
            | "cluster.verifySelf"
            | "cluster.verifyNode"
    )
}

/// 构造带 TOFU pin 的 HTTPS 客户端，供所有出站 RPC 使用。
fn password_hash_of(dir: &Path) -> String {
    std::fs::read_to_string(dir.join("cluster.json")).ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("passwordHash").or_else(|| v.get("password_hash")).and_then(|x| x.as_str()).map(|x| x.to_string()))
        .unwrap_or_default()
}

/// 预配置的 HTTPS ClientBuilder：TOFU pin + 默认注入集群 RPC token。
/// 所有出站 RPC 都用此构造，调用点只需改 URL 为 https 并换掉 reqwest::Client::builder()。
pub fn https_client_builder(dir: &Path) -> reqwest::ClientBuilder {
    let mut headers = reqwest::header::HeaderMap::new();
    let ph = password_hash_of(dir);
    if !ph.is_empty() {
        if let Ok(v) = reqwest::header::HeaderValue::from_str(&auth_header_value(&ph)) {
            headers.insert(reqwest::header::AUTHORIZATION, v);
        }
    }
    reqwest::Client::builder()
        .default_headers(headers)
        .use_preconfigured_tls(tls_client_config(dir))
}

/// 与 main.rs data_dir() 一致；单实例互斥保证目录唯一，st-less 辅助函数用它构造客户端。
pub fn default_dir() -> PathBuf {
    if let Ok(v) = std::env::var("MSSQLHA_DATA_DIR") {
        let v = v.trim().to_string();
        if !v.is_empty() { return PathBuf::from(v); }
    }
    dirs::data_local_dir().map(|d| d.join("MssqlHA").join("agent")).unwrap_or_else(|| PathBuf::from("./data"))
}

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
pub fn audit_append(dir: &Path, action: &str, actor: &str, target: &str, result: &str) {
    let path = dir.join("audit.log");
    let prev = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| s.lines().last().map(|l| l.to_string()))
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

pub fn discover_decrypt(payload: &str) -> Result<String, String> {
    use aes_gcm::aead::{Aead, Payload as AeadPayload};
    use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
    let raw = decode_b64(payload.trim())?;
    if raw.len() < 12 {
        return Err("发现包长度非法".into());
    }
    let (nonce, ct) = raw.split_at(12);
    let cipher = Aes256Gcm::new(&discover_key().into());
    let plain = cipher
        .decrypt(Nonce::from_slice(nonce), AeadPayload { msg: ct, aad: b"" })
        .map_err(|_| "发现包解密失败（密钥不匹配或被篡改）".to_string())?;
    String::from_utf8(plain).map_err(|_| "发现包明文非法".into())
}

// ---------------------------------------------------------------------------
// 5. 更新包 Ed25519 验签框架
// ---------------------------------------------------------------------------
// shortcut: 内置开发公钥；外部 latest.json 未带 signature 时“放行并告警”，不破坏现有更新源。
//           接入正式签名时把 PUBLISH_PUBKEY 替换为发布方公钥并要求必带签名。

const PUBLISH_PUBKEY: [u8; 32] = [
    0xd7, 0x5a, 0x1c, 0x3b, 0x92, 0x6e, 0x4f, 0x80, 0xa1, 0x22, 0x0d, 0x33, 0x45, 0x77, 0x88,
    0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff, 0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef,
    0x10, 0x32,
];

/// 验证文件签名。sig_hex 为空 → Ok(false) 表示“无签名”（调用方按策略放行+告警）。
pub fn verify_signature(file: &Path, sig_hex: &str) -> Result<bool, String> {
    let sig_hex = sig_hex.trim();
    if sig_hex.is_empty() {
        return Ok(false);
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
    let bytes = std::fs::read(file).map_err(|e| format!("读取更新包失败：{}", e))?;
    let mut h = Sha256::new();
    h.update(&bytes);
    let digest = h.finalize();
    Ok(vk.verify(&digest, &sig).is_ok())
}

// ---------------------------------------------------------------------------
// 6. Windows DPAPI 凭据加密（落盘脱敏）
// ---------------------------------------------------------------------------

const DPAPI_PREFIX: &str = "DPAPI:";

#[cfg(windows)]
mod dpapi {
    use std::ffi::c_void;
    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }
    #[link(name = "crypt32")]
    extern "system" {
        fn CryptProtectData(
            data_in: *const DataBlob,
            desc: *const u16,
            entropy: *const DataBlob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            data_out: *mut DataBlob,
        ) -> i32;
        fn CryptUnprotectData(
            data_in: *const DataBlob,
            desc: *mut *mut u16,
            entropy: *const DataBlob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            data_out: *mut DataBlob,
        ) -> i32;
        fn LocalFree(h: *mut c_void) -> *mut c_void;
    }

    pub fn protect(plain: &[u8]) -> Result<Vec<u8>, String> {
        let mut input = DataBlob {
            cb_data: plain.len() as u32,
            pb_data: plain.as_ptr() as *mut u8,
        };
        let mut output = DataBlob { cb_data: 0, pb_data: std::ptr::null_mut() };
        let ok = unsafe {
            CryptProtectData(
                &input,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                0,
                &mut output,
            )
        };
        input.pb_data = std::ptr::null_mut();
        if ok == 0 {
            return Err("DPAPI 加密失败".into());
        }
        let bytes = unsafe {
            std::slice::from_raw_parts(output.pb_data, output.cb_data as usize).to_vec()
        };
        unsafe { LocalFree(output.pb_data as *mut c_void) };
        Ok(bytes)
    }

    pub fn unprotect(blob: &[u8]) -> Result<Vec<u8>, String> {
        let mut input = DataBlob {
            cb_data: blob.len() as u32,
            pb_data: blob.as_ptr() as *mut u8,
        };
        let mut output = DataBlob { cb_data: 0, pb_data: std::ptr::null_mut() };
        let ok = unsafe {
            CryptUnprotectData(
                &input,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                0,
                &mut output,
            )
        };
        input.pb_data = std::ptr::null_mut();
        if ok == 0 {
            return Err("DPAPI 解密失败".into());
        }
        let bytes = unsafe {
            std::slice::from_raw_parts(output.pb_data, output.cb_data as usize).to_vec()
        };
        unsafe { LocalFree(output.pb_data as *mut c_void) };
        Ok(bytes)
    }
}

/// 加密凭据：Windows 用 DPAPI，其它平台回退到自密钥 XOR（由 util 提供）。
pub fn encrypt_credential(plain: &str, key_material: &str) -> String {
    if plain.is_empty() {
        return String::new();
    }
    #[cfg(windows)]
    {
        if let Ok(blob) = dpapi::protect(plain.as_bytes()) {
            return format!("{}{}", DPAPI_PREFIX, crate::util::b64_encode(&blob));
        }
        // DPAPI 失败回退到兼容格式
    }
    crate::util::encrypt_secret(plain, key_material)
}

/// 解密凭据：同时兼容 DPAPI 新格式与旧 XOR 格式（平滑升级）。
pub fn decrypt_credential(enc: &str, key_material: &str) -> String {
    if enc.is_empty() {
        return String::new();
    }
    #[cfg(windows)]
    if let Some(blob_b64) = enc.strip_prefix(DPAPI_PREFIX) {
        if let Ok(blob) = decode_b64(blob_b64) {
            if let Ok(plain) = dpapi::unprotect(&blob) {
                return String::from_utf8_lossy(&plain).to_string();
            }
        }
        return String::new();
    }
    crate::util::decrypt_secret(enc, key_material)
}

// ---------------------------------------------------------------------------
// 7. TLS：自签证书 + 客户端 TOFU pin
// ---------------------------------------------------------------------------

/// 读取或首次生成自签证书，返回 (cert_pem, key_pem)。SAN 含回环、主机名、局域网 IP、VIP。
pub fn load_or_create_identity(dir: &Path, mut sans: Vec<String>) -> Result<(String, String), String> {
    let cert_path = dir.join("tls-cert.pem");
    let key_path = dir.join("tls-key.pem");
    if cert_path.is_file() && key_path.is_file() {
        let cert_pem = std::fs::read_to_string(&cert_path).map_err(|e| e.to_string())?;
        let key_pem = std::fs::read_to_string(&key_path).map_err(|e| e.to_string())?;
        if !cert_pem.is_empty() && !key_pem.is_empty() {
            return Ok((cert_pem, key_pem));
        }
    }
    for s in ["127.0.0.1", "localhost"] {
        if !sans.iter().any(|x| x == s) {
            sans.push(s.to_string());
        }
    }
    let params = rcgen::CertificateParams::new(sans).map_err(|e| format!("证书参数失败：{}", e))?;
    let key_pair = rcgen::KeyPair::generate().map_err(|e| format!("生成密钥失败：{}", e))?;
    let cert = params.self_signed(&key_pair).map_err(|e| format!("生成证书失败：{}", e))?;
    let cert_pem = cert.pem();
    let key_pem = key_pair.serialize_pem();
    std::fs::write(&cert_path, cert_pem.as_bytes()).map_err(|e| format!("写证书失败：{}", e))?;
    std::fs::write(&key_path, key_pem.as_bytes()).map_err(|e| format!("写私钥失败：{}", e))?;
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
    let mut cfg = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| format!("TLS 服务端配置失败：{}", e))?;
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(cfg)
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
        let fp = crate::util::hex_encode(Sha256::digest(end_entity.as_ref()));
        let key = format!("{:?}", server_name);
        let mut pins = self.pins.lock().map_err(|_| rustls::Error::General("pin 锁失败".into()))?;
        match pins.get(&key) {
            Some(expected) if expected == &fp => Ok(rustls::client::danger::ServerCertVerified::assertion()),
            Some(_) => Err(rustls::Error::General(format!("TLS pin 不匹配（{} 疑似中间人）", key))),
            None => {
                pins.insert(key.clone(), fp);
                if let Ok(mut f) = std::fs::File::create(&self.path) {
                    let _ = serde_json::to_writer(&mut f, &*pins);
                }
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

/// 客户端 TLS 配置：TOFU pin。首次连接记录证书指纹，后续不一致则拒绝。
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
    let mut cfg = rustls::ClientConfig::builder()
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
        assert_eq!(verify_signature(p, "").unwrap(), false);
    }
}
