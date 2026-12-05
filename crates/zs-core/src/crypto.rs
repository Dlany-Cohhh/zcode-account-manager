//! ZCode credentials.json 凭据解密 / 按它的格式加密，与 .zbak 备份格式。
//!
//! 实证（zcode-switch-framework.md §1.1，以 ZCode 4.1.2 自身代码为准）：
//! - 值格式：`enc:v1:<n>.<t>.<c>` / `enc:v2:<source>:<keyFingerprint>:<n>.<t>.<c>`，
//!   n/t/c 为 base64url（nonce 12B、tag 16B）；`keyFingerprint` = sha256(key) 的 hex 前 24 位
//! - ZCode 解密时要求指纹等于当前密钥的指纹，否则抛解密错误；host 读到这个错会清空整个 OAuth 会话
//! - `enc:v2:os:` 密钥在 Windows 凭据管理器：TargetName = `<sha256hex(credentials 绝对路径)>.ZCode Credential
//!   Encryption`（cmdkey 实证 + 哈希 MATCH），blob 为 43 字符 base64url → 32 字节密钥
//! - `enc:v1:` 密钥 = sha256("zcode-credential-fallback:<platform>:<homedir>:<username>")，
//!   Node 的 os.platform() 在 Windows 返回 "win32"（不是 "windows"）
//! - `enc:v2:env:` 密钥 = sha256(ZCODE_CREDENTIAL_SECRET 或同目录 credential-secret 文件内容)，
//!   本机未使用该变体

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64URL;
use base64::Engine;
use sha2::{Digest, Sha256};

use crate::error::{Result, ZsError};

pub const V1_PREFIX: &str = "enc:v1:";
pub const V2_PREFIX: &str = "enc:v2:";
pub const V2_OS_SOURCE: &str = "os";
pub const V2_ENV_SOURCE: &str = "env";
pub const V2_OS_PREFIX: &str = "enc:v2:os:";
pub const V2_ENV_PREFIX: &str = "enc:v2:env:";
const KEYRING_SERVICE: &str = "ZCode Credential Encryption";
const NONCE_LEN: usize = 12;
const TAG_LEN: usize = 16;
const FINGERPRINT_LEN: usize = 24;

pub fn is_encrypted(value: &str) -> bool {
    value.starts_with("enc:")
}

/// `enc:v2:` 值按 ZCode `decrypt()` 的规则拆出来的信封。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V2Envelope<'a> {
    /// `os` / `env`
    pub source: &'a str,
    /// sha256(key) 的 hex 前 24 位；旧版 zs-core 漏写这一段时为 None
    pub fingerprint: Option<&'a str>,
    /// `<nonce>.<tag>.<cipher>`
    pub payload: &'a str,
}

/// 凭据值在 ZCode 眼里的信封类别（只看形状，不解密）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Envelope {
    /// 明文：legacy 解密器原样放行，读到后自动迁移成 enc:v2
    Plain,
    /// `enc:v1:`：legacy 解密器用候选密钥解，读到后自动迁移
    V1,
    /// `enc:v2:<source>:<指纹>:<payload>`：ZCode 直接解
    V2,
    /// `enc:v2:<source>:<payload>`（缺指纹）：ZCode 判为损坏
    V2WithoutFingerprint,
    /// 以 `enc:` 开头但哪种都不是：ZCode 判为损坏
    Unknown,
}

pub fn envelope_of(value: &str) -> Envelope {
    if let Some(envelope) = parse_v2(value) {
        return if envelope.fingerprint.is_some() { Envelope::V2 } else { Envelope::V2WithoutFingerprint };
    }
    if value.starts_with(V1_PREFIX) {
        Envelope::V1
    } else if is_encrypted(value) {
        Envelope::Unknown
    } else {
        Envelope::Plain
    }
}

/// 按 ZCode `decrypt()` 的拆分规则解析 `enc:v2:` 值。
///
/// ZCode 要求 `enc:v2:` 之后恰好 3 段（source / 指纹 / payload）。旧版 zs-core 写出的两段式
/// （`enc:v2:os:<n>.<t>.<c>`，缺指纹）ZCode 会判为损坏——这里单独识别出来（`fingerprint = None`），
/// 好让上层修复；其余形状返回 None。
pub fn parse_v2(value: &str) -> Option<V2Envelope<'_>> {
    let rest = value.strip_prefix(V2_PREFIX)?;
    let parts: Vec<&str> = rest.split(':').collect();
    match parts.as_slice() {
        [source, fingerprint, payload] if is_v2_source(source) && is_fingerprint(fingerprint) => Some(V2Envelope {
            source,
            fingerprint: Some(fingerprint),
            payload,
        }),
        [source, payload] if is_v2_source(source) => Some(V2Envelope { source, fingerprint: None, payload }),
        _ => None,
    }
}

fn is_v2_source(text: &str) -> bool {
    text == V2_OS_SOURCE || text == V2_ENV_SOURCE
}

fn sha256(data: &[u8]) -> Vec<u8> {
    Sha256::digest(data).to_vec()
}

fn sha256_hex(data: &[u8]) -> String {
    hex_encode(&sha256(data))
}

fn hex_encode(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}

/// 密钥指纹：sha256(key) 的 hex 前 24 位（ZCode `GSt`），写进每个 `enc:v2:` 值的第 2 段。
pub fn key_fingerprint(key: &[u8]) -> String {
    hex_encode(&sha256(key))[..FINGERPRINT_LEN].to_string()
}

fn is_fingerprint(text: &str) -> bool {
    text.len() == FINGERPRINT_LEN
        && text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Node `path.resolve` 语义的绝对反斜杠路径（不做大小写归一、不加 \\?\ 前缀）。
fn absolute_windows_path(path: &Path) -> String {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let text = abs.to_string_lossy().replace('/', "\\");
    text.strip_prefix("\\\\?\\").map(str::to_string).unwrap_or(text)
}

/// AES-256-GCM payload（`<nonce>.<tag>.<cipher>` base64url 三段）解密。
pub(crate) fn decrypt_payload(payload: &str, key: &[u8]) -> Result<String> {
    let parts: Vec<&str> = payload.split('.').collect();
    if parts.len() != 3 {
        return Err(ZsError::Decrypt("payload 格式不正确".into()));
    }
    if parts
        .iter()
        .any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
    {
        return Err(ZsError::Decrypt("payload 含非法字符".into()));
    }
    let nonce = B64URL.decode(parts[0]).map_err(|_| ZsError::Decrypt("nonce 解码失败".into()))?;
    let tag = B64URL.decode(parts[1]).map_err(|_| ZsError::Decrypt("tag 解码失败".into()))?;
    let cipher = B64URL.decode(parts[2]).map_err(|_| ZsError::Decrypt("cipher 解码失败".into()))?;
    if nonce.len() != NONCE_LEN || tag.len() != TAG_LEN {
        return Err(ZsError::Decrypt("nonce/tag 长度不正确".into()));
    }
    let mut combined = cipher;
    combined.extend_from_slice(&tag);
    let gcm = Aes256Gcm::new_from_slice(key).map_err(|e| ZsError::Decrypt(e.to_string()))?;
    let plain = gcm
        .decrypt(Nonce::from_slice(&nonce), combined.as_ref())
        .map_err(|_| ZsError::Decrypt("AES-GCM 认证失败（密钥不匹配或数据损坏）".into()))?;
    String::from_utf8(plain).map_err(|_| ZsError::Decrypt("明文不是 UTF-8".into()))
}

/// payload 加密（AES-256-GCM，`<nonce>.<tag>.<cipher>` 三段 base64url）。
pub(crate) fn encrypt_payload(key: &[u8], plain: &str) -> Result<String> {
    use rand::RngCore;
    let mut nonce = [0u8; NONCE_LEN];
    rand::thread_rng().fill_bytes(&mut nonce);
    let gcm = Aes256Gcm::new_from_slice(key).map_err(|e| ZsError::Decrypt(e.to_string()))?;
    let combined = gcm
        .encrypt(Nonce::from_slice(&nonce), plain.as_bytes())
        .map_err(|e| ZsError::Decrypt(e.to_string()))?;
    let (cipher, tag) = combined.split_at(combined.len() - TAG_LEN);
    Ok(format!(
        "{}.{}.{}",
        B64URL.encode(nonce),
        B64URL.encode(tag),
        B64URL.encode(cipher)
    ))
}

/// 按 ZCode `encrypt()` 的格式加密：`enc:v2:<source>:<keyFingerprint>:<n>.<t>.<c>`。
pub fn seal_v2(source: &str, key: &[u8], plain: &str) -> Result<String> {
    if !is_v2_source(source) {
        return Err(ZsError::Decrypt(format!("未知的 enc:v2 来源：{source}")));
    }
    Ok(format!(
        "{V2_PREFIX}{source}:{}:{}",
        key_fingerprint(key),
        encrypt_payload(key, plain)?
    ))
}

/// enc:v1 候选密钥（对齐 buddy crypto.js / CLI EOa：env 优先，fallback 兜底，逐个 sha256）。
fn legacy_keys() -> Vec<Vec<u8>> {
    let home = dirs::home_dir()
        .map(|p| p.to_string_lossy().replace('/', "\\"))
        .unwrap_or_default();
    let username = std::env::var("USERNAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| dirs::home_dir().and_then(|h| h.file_name().map(|n| n.to_string_lossy().to_string())))
        .unwrap_or_else(|| "unknown".into());
    #[cfg(target_os = "windows")]
    let platform = "win32";
    #[cfg(target_os = "macos")]
    let platform = "darwin";
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let platform = "linux";
    let fallback = format!("zcode-credential-fallback:{platform}:{home}:{username}");

    let mut candidates: Vec<String> = Vec::new();
    if let Ok(secret) = std::env::var("ZCODE_CREDENTIAL_SECRET") {
        candidates.push(secret.clone());
        candidates.push(secret.trim().to_string());
    }
    candidates.push(fallback);
    let mut keys = Vec::new();
    for candidate in candidates {
        if candidate.is_empty() {
            continue;
        }
        let key = sha256(candidate.as_bytes());
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    keys
}

/// `enc:v2:env:` 的明文 secret：env > credentials.json 同目录 credential-secret 文件。
fn env_secret(credentials_path: &Path) -> Option<String> {
    if let Ok(secret) = std::env::var("ZCODE_CREDENTIAL_SECRET") {
        if !secret.is_empty() {
            return Some(secret);
        }
    }
    let file = credentials_path.parent()?.join("credential-secret");
    let text = std::fs::read_to_string(file).ok()?;
    let len = text.len();
    if (32..=4096).contains(&len) {
        Some(text)
    } else {
        None
    }
}

/// 凭据管理器 blob 可能是 UTF-8 或 UTF-16LE（ZCode 不同版本行为不同），两种都兼容。
fn credential_blob_text(blob: &[u8]) -> String {
    if blob.is_empty() {
        return String::new();
    }
    let text = if blob.contains(&0) && blob.len().is_multiple_of(2) {
        let units: Vec<u16> = blob
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(blob).into_owned()
    };
    text.trim().trim_matches('\0').trim().to_string()
}

/// 读取 Windows 凭据管理器中的 enc:v2:os 主密钥（实证 TargetName 拼法）。
#[cfg(windows)]
fn read_os_key(credentials_path: &Path) -> Result<Vec<u8>> {
    use windows_sys::Win32::Foundation::ERROR_NOT_FOUND;
    use windows_sys::Win32::Security::Credentials::{CredFree, CredReadW, CREDENTIALW, CRED_TYPE_GENERIC};

    let abs = absolute_windows_path(credentials_path);
    let target = format!("{}.{}", sha256_hex(abs.as_bytes()), KEYRING_SERVICE);
    let wide: Vec<u16> = target.encode_utf16().chain(std::iter::once(0)).collect();
    let mut cred_ptr: *mut CREDENTIALW = std::ptr::null_mut();
    let ok = unsafe { CredReadW(wide.as_ptr(), CRED_TYPE_GENERIC, 0, &mut cred_ptr) };
    if ok == 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(ERROR_NOT_FOUND as i32) {
            return Err(ZsError::Keyring(format!(
                "凭据管理器中没有 {KEYRING_SERVICE} 条目（ZCode 尚未在本机保存主密钥）"
            )));
        }
        return Err(ZsError::Keyring(format!("CredReadW 失败：{err}")));
    }
    let result = unsafe {
        let cred = &*cred_ptr;
        let size = cred.CredentialBlobSize as usize;
        let blob = std::slice::from_raw_parts(cred.CredentialBlob as *const u8, size);
        let text = credential_blob_text(blob);
        CredFree(cred_ptr.cast());
        B64URL.decode(text)
            .map_err(|e| ZsError::Keyring(format!("主密钥 base64url 解码失败：{e}")))
    };
    let key = result?;
    if key.len() != 32 {
        return Err(ZsError::Keyring(format!("主密钥长度异常：{} 字节", key.len())));
    }
    Ok(key)
}

#[cfg(not(windows))]
fn read_os_key(_credentials_path: &Path) -> Result<Vec<u8>> {
    Err(ZsError::Keyring(
        "enc:v2:os 解密仅支持 Windows（本机 ZCode 凭据由 Windows 凭据管理器保护）".into(),
    ))
}

/// 凭据解密器：按值前缀选择 v1/v2:os/v2:env 方案；非 enc: 值原样返回。
pub struct CredentialDecryptor {
    credentials_path: PathBuf,
    os_key_cache: OnceLock<Option<Vec<u8>>>,
}

impl CredentialDecryptor {
    pub fn new(credentials_path: impl Into<PathBuf>) -> Self {
        Self {
            credentials_path: credentials_path.into(),
            os_key_cache: OnceLock::new(),
        }
    }

    /// 测试专用：注入固定的 `enc:v2:os` 主密钥，不访问凭据管理器。
    #[cfg(test)]
    pub(crate) fn with_test_os_key(credentials_path: impl Into<PathBuf>, key: [u8; 32]) -> Self {
        let os_key_cache = OnceLock::new();
        let _ = os_key_cache.set(Some(key.to_vec()));
        Self {
            credentials_path: credentials_path.into(),
            os_key_cache,
        }
    }

    fn os_key(&self) -> Result<Vec<u8>> {
        let cached = self.os_key_cache.get_or_init(|| read_os_key(&self.credentials_path).ok());
        cached
            .clone()
            .ok_or_else(|| match read_os_key(&self.credentials_path) {
                Err(e) => e,
                Ok(_) => ZsError::Keyring("主密钥读取不稳定".into()),
            })
    }

    /// 按 source 取 `enc:v2:` 密钥。
    fn v2_key(&self, source: &str) -> Result<Vec<u8>> {
        match source {
            V2_OS_SOURCE => self.os_key(),
            V2_ENV_SOURCE => {
                let secret = env_secret(&self.credentials_path).ok_or_else(|| {
                    ZsError::Decrypt("enc:v2:env 缺少 ZCODE_CREDENTIAL_SECRET 或 credential-secret 文件".into())
                })?;
                Ok(sha256(secret.as_bytes()))
            }
            other => Err(ZsError::Decrypt(format!("未知的 enc:v2 来源：{other}"))),
        }
    }

    pub fn decrypt(&self, value: &str) -> Result<String> {
        if let Some(rest) = value.strip_prefix(V1_PREFIX) {
            for key in legacy_keys() {
                if let Ok(plain) = decrypt_payload(rest, &key) {
                    return Ok(plain);
                }
            }
            return Err(ZsError::Decrypt("enc:v1 所有候选密钥均解密失败".into()));
        }
        if let Some(envelope) = parse_v2(value) {
            let key = self.v2_key(envelope.source)?;
            // ZCode 要求指纹等于当前密钥的指纹；旧格式没有指纹，只能直接试解（留给上层修复）
            if let Some(fingerprint) = envelope.fingerprint {
                if key_fingerprint(&key) != fingerprint {
                    return Err(ZsError::Decrypt(
                        "enc:v2 密钥指纹与当前主密钥不符（凭据由另一把主密钥加密）".into(),
                    ));
                }
            }
            return decrypt_payload(envelope.payload, &key);
        }
        if is_encrypted(value) {
            // 按字符截断：值可能是任意 UTF-8，按字节切会 panic
            let head: String = value.chars().take(12).collect();
            return Err(ZsError::Decrypt(format!("ZCode 无法识别的凭据格式：{head}…")));
        }
        Ok(value.to_string())
    }

    /// 解密失败返回 None（快照兼容场景常用）。
    pub fn decrypt_opt(&self, value: &str) -> Option<String> {
        self.decrypt(value).ok()
    }

    /// 用本机主密钥把明文加密成 ZCode 格式：`enc:v2:<source>:<指纹>:<n>.<t>.<c>`（source = `os` / `env`）。
    ///
    /// 仅用于「构造 / 修复」credentials（例如从网关库导入账号）。`os` 的密钥按
    /// `<sha256(credentials 绝对路径)>.<KEYRING_SERVICE>` 从凭据管理器取，
    /// 所以写出的密文只有在**同一路径**下才能被 ZCode 解开。
    pub fn encrypt_v2(&self, source: &str, plain: &str) -> Result<String> {
        seal_v2(source, &self.v2_key(source)?, plain)
    }
}

// ---------------------------------------------------------------------------
// .zbak 加密备份（与 buddy exporter.js 逐字节兼容）
// 格式：magic(20B ASCII) | salt(16) | iv(12) | authTag(16) | ciphertext(JSON)
// key = PBKDF2-HMAC-SHA256(passphrase, salt, 200000, 32B)
// ---------------------------------------------------------------------------

pub const ZBAK_MAGIC: &[u8; 20] = b"zcodebuddy-backup v1";
const ZBAK_SALT_LEN: usize = 16;
const ZBAK_IV_LEN: usize = 12;
const ZBAK_ITERATIONS: u32 = 200_000;

fn zbak_derive_key(passphrase: &str, salt: &[u8]) -> [u8; 32] {
    let mut key = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(passphrase.as_bytes(), salt, ZBAK_ITERATIONS, &mut key);
    key
}

/// 导出：plain 为完整 JSON（{exportedAt, accounts:[...], daily:[...]}），返回写入字节数。
pub fn zbak_export(path: &Path, passphrase: &str, plain: &serde_json::Value) -> Result<u64> {
    if passphrase.chars().count() < 4 {
        return Err(ZsError::msg("备份口令至少 4 位，请牢记"));
    }
    use rand::RngCore;
    let mut salt = [0u8; ZBAK_SALT_LEN];
    let mut iv = [0u8; ZBAK_IV_LEN];
    rand::thread_rng().fill_bytes(&mut salt);
    rand::thread_rng().fill_bytes(&mut iv);

    let key = zbak_derive_key(passphrase, &salt);
    let gcm = Aes256Gcm::new_from_slice(&key).map_err(|e| ZsError::Decrypt(e.to_string()))?;
    let combined = gcm
        .encrypt(Nonce::from_slice(&iv), plain.to_string().as_bytes())
        .map_err(|e| ZsError::Decrypt(e.to_string()))?;
    let (cipher, tag) = combined.split_at(combined.len() - TAG_LEN);

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut out = Vec::with_capacity(20 + ZBAK_SALT_LEN + ZBAK_IV_LEN + TAG_LEN + cipher.len());
    out.extend_from_slice(ZBAK_MAGIC);
    out.extend_from_slice(&salt);
    out.extend_from_slice(&iv);
    out.extend_from_slice(tag);
    out.extend_from_slice(cipher);
    std::fs::write(path, &out)?;
    Ok(out.len() as u64)
}

/// 解密：校验 magic + 解密 + JSON 解析，返回 {exportedAt, accounts, daily}。
///
/// 应用已不再提供备份导入；这份解密实现只留给测试——它是「导出的文件仍能按 buddy 的
/// 格式解开」的唯一证据，格式一旦写坏，这里会先红。
#[cfg(test)]
pub(crate) fn zbak_import(path: &Path, passphrase: &str) -> Result<serde_json::Value> {
    let buf = std::fs::read(path)?;
    if buf.len() < ZBAK_MAGIC.len() || &buf[..ZBAK_MAGIC.len()] != ZBAK_MAGIC {
        return Err(ZsError::msg("不是有效的 ZCode Buddy 备份文件"));
    }
    let mut offset = ZBAK_MAGIC.len();
    let take = |buf: &[u8], offset: &mut usize, len: usize| -> Result<Vec<u8>> {
        if buf.len() < *offset + len {
            return Err(ZsError::msg("备份文件已截断"));
        }
        let slice = buf[*offset..*offset + len].to_vec();
        *offset += len;
        Ok(slice)
    };
    let salt = take(&buf, &mut offset, ZBAK_SALT_LEN)?;
    let iv = take(&buf, &mut offset, ZBAK_IV_LEN)?;
    let tag = take(&buf, &mut offset, TAG_LEN)?;
    let cipher = buf[offset..].to_vec();

    let key = zbak_derive_key(passphrase, &salt);
    let gcm = Aes256Gcm::new_from_slice(&key).map_err(|e| ZsError::Decrypt(e.to_string()))?;
    let mut combined = cipher;
    combined.extend_from_slice(&tag);
    let plain = gcm
        .decrypt(Nonce::from_slice(&iv), combined.as_ref())
        .map_err(|_| ZsError::msg("解密失败：口令错误或文件已损坏"))?;
    serde_json::from_slice(&plain).map_err(ZsError::Json)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 32] = [7u8; 32];

    #[test]
    fn payload_round_trip() {
        let encrypted = encrypt_payload(&KEY, "hello zcode 汉字").unwrap();
        assert!(encrypted.split('.').count() == 3);
        let plain = decrypt_payload(&encrypted, &KEY).unwrap();
        assert_eq!(plain, "hello zcode 汉字");
    }

    #[test]
    fn payload_rejects_colon_in_nonce_segment() {
        // 指纹属于信封（由 parse_v2 剥离），不属于 payload；混进 payload 的冒号一律拒绝
        let encrypted = encrypt_payload(&KEY, "hello").unwrap();
        let mut parts: Vec<&str> = encrypted.split('.').collect();
        let prefixed = format!("4cb5463fcd4b4c50418d78d0:{}", parts[0]);
        parts[0] = &prefixed;
        assert!(decrypt_payload(&parts.join("."), &KEY).is_err());
    }

    #[test]
    fn payload_rejects_wrong_key() {
        let encrypted = encrypt_payload(&KEY, "secret").unwrap();
        let wrong = [9u8; 32];
        assert!(decrypt_payload(&encrypted, &wrong).is_err());
    }

    #[test]
    fn payload_rejects_short_nonce() {
        // 手工构造 nonce 只有 8 字节的 payload
        let bad = format!("{}.{}.{}", B64URL.encode([1u8; 8]), B64URL.encode([2u8; 16]), B64URL.encode([3u8; 4]));
        assert!(decrypt_payload(&bad, &KEY).is_err());
    }

    #[test]
    fn decryptor_passthrough_plain_values() {
        let dir = tempfile::tempdir().unwrap();
        let dec = CredentialDecryptor::new(dir.path().join("credentials.json"));
        assert_eq!(dec.decrypt("plain-token").unwrap(), "plain-token");
    }

    /// 测试用：固定主密钥的解密器（不碰凭据管理器）。
    fn test_decryptor() -> CredentialDecryptor {
        CredentialDecryptor::with_test_os_key(std::env::temp_dir().join("zs-test-credentials.json"), KEY)
    }

    /// 复刻 ZCode `decrypt()` 对 `enc:v2:` 值的拆分规则：`enc:v2:` 之后恰好 3 段，
    /// 第 1 段是 os/env，第 2 段是 24 位小写 hex 且等于当前密钥的指纹。
    /// 不满足 → ZCode 抛解密错误 → host 判「OAuth 会话损坏」→ 清空整个会话。
    fn zcode_accepts_envelope(value: &str, key: &[u8]) -> bool {
        let Some(rest) = value.strip_prefix("enc:v2:") else { return false };
        let parts: Vec<&str> = rest.split(':').collect();
        parts.len() == 3 && matches!(parts[0], "os" | "env") && is_fingerprint(parts[1]) && key_fingerprint(key) == parts[1]
    }

    #[test]
    fn encrypt_v2_emits_zcode_envelope() {
        let decryptor = test_decryptor();
        let sealed = decryptor.encrypt_v2(V2_OS_SOURCE, "zai").unwrap();
        assert!(zcode_accepts_envelope(&sealed, &KEY), "ZCode 解不开这个值：{sealed}");
        // 与本机 ZCode 写出的同明文值等长（真实快照里 oauth:active_provider = 79 字符）
        assert_eq!(sealed.len(), 79);
        assert_eq!(decryptor.decrypt(&sealed).unwrap(), "zai");
    }

    #[test]
    fn legacy_envelope_without_fingerprint_is_what_zcode_rejects() {
        // 早期版本写出的形状（漏指纹）
        let legacy = format!("{V2_OS_PREFIX}{}", encrypt_payload(&KEY, "zai").unwrap());
        assert!(!zcode_accepts_envelope(&legacy, &KEY), "ZCode 会拒绝这种形状");
        assert_eq!(legacy.len(), 54, "本机被拒快照里 oauth:active_provider 的实际长度");
        // 自己的解密器仍要能解开，才能把它修复成正确格式
        assert_eq!(test_decryptor().decrypt(&legacy).unwrap(), "zai");
    }

    #[test]
    fn decrypt_rejects_fingerprint_of_another_key() {
        let sealed = format!(
            "{V2_OS_PREFIX}{}:{}",
            key_fingerprint(&KEY),
            encrypt_payload(&KEY, "zai").unwrap()
        );
        let other = CredentialDecryptor::with_test_os_key(std::env::temp_dir().join("zs-test-credentials.json"), [9u8; 32]);
        let err = other.decrypt(&sealed).unwrap_err();
        assert!(err.to_string().contains("指纹"), "unexpected: {err}");
    }

    #[test]
    fn v1_round_trip_via_legacy_key() {
        // 用与实现相同的 fallback 串推导密钥，构造一条 enc:v1 记录验证整条链路
        let keys = legacy_keys();
        assert!(!keys.is_empty());
        let encrypted = format!("{V1_PREFIX}{}", encrypt_payload(&keys[0], "jwt-payload").unwrap());
        let dir = tempfile::tempdir().unwrap();
        let dec = CredentialDecryptor::new(dir.path().join("credentials.json"));
        assert_eq!(dec.decrypt(&encrypted).unwrap(), "jwt-payload");
    }

    #[test]
    fn v2_env_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("credential-secret"), "x".repeat(48)).unwrap();
        let secret = std::fs::read_to_string(dir.path().join("credential-secret")).unwrap();
        let key = sha256(secret.as_bytes());
        let encrypted = seal_v2(V2_ENV_SOURCE, &key, "env-value").unwrap();
        assert!(encrypted.starts_with(V2_ENV_PREFIX));
        let dec = CredentialDecryptor::new(dir.path().join("credentials.json"));
        assert_eq!(dec.decrypt(&encrypted).unwrap(), "env-value");
    }

    #[test]
    fn envelope_of_classifies_values() {
        assert_eq!(envelope_of("plain-token"), Envelope::Plain);
        assert_eq!(envelope_of("enc:v1:aaa.bbb.ccc"), Envelope::V1);
        let good = seal_v2(V2_OS_SOURCE, &KEY, "x").unwrap();
        assert_eq!(envelope_of(&good), Envelope::V2);
        let legacy = format!("{V2_OS_PREFIX}{}", encrypt_payload(&KEY, "x").unwrap());
        assert_eq!(envelope_of(&legacy), Envelope::V2WithoutFingerprint);
        assert_eq!(envelope_of("enc:v9:os:x"), Envelope::Unknown);
        // 段数不对 / 指纹不是 24 位小写 hex → ZCode 同样判损坏
        assert_eq!(parse_v2("enc:v2:os:a:b:c"), None);
        assert_eq!(parse_v2("enc:v2:os:ZZZZ:aaa.bbb.ccc"), None);
        assert_eq!(seal_v2("keychain", &KEY, "x").unwrap_err().to_string(), "凭据解密失败：未知的 enc:v2 来源：keychain");
    }

    /// 实机核对（只读）：用本机真实主密钥加密出的值，必须与 ZCode 自己写进 credentials.json 的值
    /// 同指纹、同结构——这是「ZCode 解得开我们写的值」的直接证据。
    /// 运行：`ZS_LIVE_KEYRING_PROBE=1 cargo test -p zs-core live_keyring -- --ignored --nocapture`
    /// 不输出任何明文或密钥。
    #[test]
    #[ignore = "读本机凭据管理器与真实 credentials.json（只读，仅比对指纹与长度）"]
    fn live_keyring_matches_zcode_written_values() {
        assert_eq!(
            std::env::var("ZS_LIVE_KEYRING_PROBE").ok().as_deref(),
            Some("1"),
            "需要 ZS_LIVE_KEYRING_PROBE=1（默认不读真实凭据）"
        );
        let paths = crate::paths::Paths::resolve();
        let decryptor = CredentialDecryptor::new(&paths.credentials_file);
        let live: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&paths.credentials_file).unwrap()).unwrap();
        // 任取一个 ZCode 自己写的 enc:v2:os 值作参照
        let reference = live
            .as_object()
            .unwrap()
            .values()
            .filter_map(serde_json::Value::as_str)
            .find(|value| matches!(envelope_of(value), Envelope::V2) && value.starts_with(V2_OS_PREFIX))
            .expect("当前登录态里没有 ZCode 写的 enc:v2:os 值");
        let reference_envelope = parse_v2(reference).unwrap();
        let plain = decryptor.decrypt(reference).unwrap();
        let ours = decryptor.encrypt_v2(V2_OS_SOURCE, &plain).unwrap();
        let ours_envelope = parse_v2(&ours).unwrap();
        assert_eq!(ours_envelope.source, reference_envelope.source);
        assert_eq!(
            ours_envelope.fingerprint, reference_envelope.fingerprint,
            "我们算的密钥指纹与 ZCode 写入的不一致"
        );
        assert_eq!(ours.len(), reference.len(), "同明文下密文总长度应一致");
        assert_eq!(decryptor.decrypt(&ours).unwrap(), plain);
        eprintln!("实机核对通过：与 ZCode 写入值同指纹、同长度（{} 字符）", reference.len());
    }

    #[test]
    fn zbak_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("backup.zbak");
        let plain = serde_json::json!({ "exportedAt": 1i64, "accounts": [{ "id": "abc12345" }], "daily": [] });
        zbak_export(&path, "pass1234", &plain).unwrap();
        let restored = zbak_import(&path, "pass1234").unwrap();
        assert_eq!(restored, plain);
        assert!(zbak_import(&path, "wrong!").is_err());
        assert!(zbak_export(&path, "abc", &plain).is_err()); // 口令过短
    }

    #[test]
    fn absolute_windows_path_normalizes_slashes() {
        let path = PathBuf::from("C:/Users/test/.zcode/v2/credentials.json");
        assert_eq!(absolute_windows_path(&path), "C:\\Users\\test\\.zcode\\v2\\credentials.json");
    }

    #[test]
    fn credential_blob_accepts_utf8_and_utf16() {
        let key = "A".repeat(43);
        assert_eq!(credential_blob_text(key.as_bytes()), key);
        let wide: Vec<u8> = key.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        assert_eq!(credential_blob_text(&wide), key);
    }
}
