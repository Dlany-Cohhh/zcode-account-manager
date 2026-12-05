//! 从 zcode2api 网关库导入**可切换**的账号快照。
//!
//! 链路（实证，见 PROGRESS 第十四章）：
//! 1. `data/secret.key` 是 64 位 hex 文本，实际密钥 = `sha256(该文本)`（32B）；
//! 2. `accounts.enc_tokens` 是 `enc:v1:<nonce>.<tag>.<cipher>` 的 AES-256-GCM 明文 JSON，
//!    键为 `active_provider` / `business_token` / `oauth_access` / `zcode_jwt`；
//! 3. 用本机 ZCode 的 `enc:v2:os` 主密钥重加密，拼成 `credentials.json` 结构，再按 ZCode 冷启动的
//!    判定做一遍验收预检（`session::check_session`），ZCode 不认的不入库；
//! 4. `project-key-location:v1:[…]` 无法凭空生成，只能从**现有** credentials.json 里
//!    按 user_id 复制（ZCode 之前登录过这些账号，条目还在），找不到就跳过该账号。
//!
//! 凭据组成对齐参考项目 wjsqqj/zcode-switch 的 `assemble_credentials_with_token`：
//! active_provider / access_token / user_info / zcodejwttoken，外加一个新的 session_revision。
//!
//! 安全边界：只读取网关库与 secret.key，只写应用自己的账号快照目录；
//! 不改写网关库，也不写 ZCode 的 credentials.json（真正的写入发生在用户点「切换」时）。

use std::collections::{HashMap, HashSet};
use std::path::Path;

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64URL;
use base64::Engine;
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::crypto::{CredentialDecryptor, V2_OS_SOURCE};
use crate::error::{Result, ZsError};
use crate::paths::{read_json_file, Paths};
use crate::session;
use crate::store::{now_ms, Account, Store};

const PROJECT_KEY_PREFIX: &str = "project-key-location:v1:";

#[derive(Debug, Clone)]
pub struct ImportedAccount {
    pub id: String,
    pub name: String,
    pub provider: String,
    /// false = 已有同 id 快照
    pub created: bool,
}

#[derive(Debug, Clone)]
pub struct SkippedAccount {
    pub label: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default)]
pub struct GatewayImportReport {
    pub imported: Vec<ImportedAccount>,
    pub skipped: Vec<SkippedAccount>,
}

/// 网关 `enc_tokens` 一行。
#[derive(Debug, Clone)]
struct GatewayRow {
    label: String,
    tokens: Map<String, Value>,
}

/// `sha256(secret.key 的文本内容)` —— 实测密钥派生方式。
fn gateway_key(gateway_root: &Path) -> Result<Vec<u8>> {
    let path = gateway_root.join("secret.key");
    let text = std::fs::read_to_string(&path)
        .map_err(|e| ZsError::GatewayDb(format!("读取 {} 失败：{e}", path.display())))?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(ZsError::GatewayDb("secret.key 为空，无法解密网关令牌".into()));
    }
    Ok(Sha256::digest(trimmed.as_bytes()).to_vec())
}

fn decrypt_v1(payload: &str, key: &[u8]) -> Result<String> {
    let rest = payload
        .strip_prefix("enc:v1:")
        .ok_or_else(|| ZsError::Decrypt("网关令牌不是 enc:v1 格式".into()))?;
    let parts: Vec<&str> = rest.split('.').collect();
    if parts.len() != 3 {
        return Err(ZsError::Decrypt("网关令牌 payload 段数不正确".into()));
    }
    let nonce = B64URL.decode(parts[0]).map_err(|_| ZsError::Decrypt("nonce 解码失败".into()))?;
    let tag = B64URL.decode(parts[1]).map_err(|_| ZsError::Decrypt("tag 解码失败".into()))?;
    let cipher = B64URL.decode(parts[2]).map_err(|_| ZsError::Decrypt("cipher 解码失败".into()))?;
    let mut combined = cipher;
    combined.extend_from_slice(&tag);
    let gcm = Aes256Gcm::new_from_slice(key).map_err(|e| ZsError::Decrypt(e.to_string()))?;
    let plain = gcm
        .decrypt(Nonce::from_slice(&nonce), combined.as_ref())
        .map_err(|_| ZsError::Decrypt("网关令牌认证失败（secret.key 不匹配）".into()))?;
    String::from_utf8(plain).map_err(|_| ZsError::Decrypt("网关令牌明文不是 UTF-8".into()))
}

fn read_rows(gateway_root: &Path) -> Result<Vec<GatewayRow>> {
    let db = gateway_root.join("zcode2api.db");
    if !db.exists() {
        return Err(ZsError::GatewayDb(format!("网关库不存在：{}", db.display())));
    }
    // 只读 + 不阻塞网关（WAL 多读单写）
    let conn = Connection::open_with_flags(
        &db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| ZsError::GatewayDb(e.to_string()))?;
    let _ = conn.busy_timeout(std::time::Duration::from_secs(3));
    let mut stmt = conn
        .prepare("select label, enc_tokens from accounts order by created_at desc")
        .map_err(|e| ZsError::GatewayDb(e.to_string()))?;
    let rows = stmt
        .query_map([], |row| {
            let label: String = row.get(0)?;
            let raw: String = row.get(1)?;
            Ok((label, raw))
        })
        .map_err(|e| ZsError::GatewayDb(e.to_string()))?;

    let mut out = Vec::new();
    for row in rows {
        let (label, raw) = row.map_err(|e| ZsError::GatewayDb(e.to_string()))?;
        // enc_tokens 是「字段名 → enc:v1 密文」的 JSON 对象
        let Ok(Value::Object(tokens)) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        out.push(GatewayRow { label, tokens });
    }
    Ok(out)
}

/// 从 JWT 载荷取字段（不验签，只读内容）。
fn jwt_payload(token: &str) -> Option<Value> {
    let part = token.split('.').nth(1)?;
    let bytes = B64URL.decode(part).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn jwt_field(token: &str, key: &str) -> Option<String> {
    let payload = jwt_payload(token)?;
    payload
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|s| !s.is_empty())
}

/// 账号显示名：优先 username，其次网关 label 去掉 `OAuth-` 前缀（如 `zai-6b97`），最后 user_id。
fn friendly_name(label: &str, username: Option<&str>, user_id: &str) -> String {
    if let Some(name) = username.map(str::trim).filter(|s| !s.is_empty() && *s != user_id) {
        return name.to_string();
    }
    if let Some(rest) = label.strip_prefix("OAuth-").filter(|s| !s.is_empty()) {
        return rest.to_string();
    }
    if !label.trim().is_empty() {
        return label.to_string();
    }
    user_id.to_string()
}

/// 在现有 credentials.json 里按 user_id 找 `project-key-location` 条目（键与密文值都原样复制）。
fn find_project_key(template: &Value, user_id: &str) -> Option<(String, Value)> {
    let obj = template.as_object()?;
    for (key, value) in obj {
        let Some(encoded) = key.strip_prefix(PROJECT_KEY_PREFIX) else {
            continue;
        };
        let Ok(decoded) = percent_decode(encoded) else { continue };
        let Ok(Value::Array(parts)) = serde_json::from_str::<Value>(&decoded) else {
            continue;
        };
        if parts.get(2).and_then(Value::as_str) == Some(user_id) {
            return Some((key.clone(), value.clone()));
        }
    }
    None
}

/// 最小 percent-decoding（键里只有 %5B %22 %2C %5D %3A %2F 这几类）。
fn percent_decode(input: &str) -> Result<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(ZsError::msg("percent 编码不完整"));
            }
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).map_err(|_| ZsError::msg("percent 编码非法"))?;
            let byte = u8::from_str_radix(hex, 16).map_err(|_| ZsError::msg("percent 编码非法"))?;
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| ZsError::msg("percent 解码结果不是 UTF-8"))
}

/// 账号资料：ZCode 对所有 provider 都认的归一化形状 `{id, username, displayName, …}`
/// （与参考项目 wjsqqj/zcode-switch 存的一致）。ZCode 自己给 zai 账号存的是上游原始资料
/// `{user_id, name, …}`，但那形状它只对 zai 系认——bigmodel 账号必须用这一种。
/// `id` 必须等于上游的 user_id：ZCode 启动后会拿 `/api/v1/oauth/profile` 的返回核对主体。
fn build_user_info(user_id: &str, display_name: &str) -> Value {
    json!({
        "id": user_id,
        "username": display_name,
        "displayName": display_name,
        "email": "",
        "avatarUrl": "",
    })
}

/// 拼出一份 ZCode 可用的 credentials.json。`seal` 负责把明文加密成 ZCode 格式（测试里可直接传明文）。
fn build_credentials(
    seal: &dyn Fn(&str) -> Result<String>,
    template: &Value,
    provider: &str,
    user_id: &str,
    zcode_jwt: &str,
    business_token: &str,
    user_info: &Value,
) -> Result<Value> {
    let (pk_key, pk_value) =
        find_project_key(template, user_id).ok_or_else(|| {
            ZsError::msg("现有 credentials.json 里没有该账号的 project-key-location，无法构造登录态")
        })?;
    let seal_value = |plain: &str| Ok::<_, ZsError>(Value::String(seal(plain)?));

    let mut out = Map::new();
    out.insert(pk_key, pk_value);
    out.insert(session::ACTIVE_PROVIDER_KEY.into(), seal_value(provider)?);
    // 会话代号：ZCode 每次提交会话都新生成一个随机 uuid，只用来检测会话变没变。
    // 不能从现有 credentials.json 抄——那是别的账号的会话代号。
    out.insert(
        session::SESSION_REVISION_KEY.into(),
        seal_value(&uuid::Uuid::new_v4().to_string())?,
    );
    out.insert(format!("oauth:{provider}:access_token"), seal_value(business_token)?);
    out.insert(format!("oauth:{provider}:user_info"), seal_value(&user_info.to_string())?);
    out.insert(session::JWT_KEY.into(), seal_value(zcode_jwt)?);
    Ok(Value::Object(out))
}

/// 只读网关账号的 `label -> enc_tokens` 原文，不解密、不写库。
/// 浏览器登录前后各取一次，就能知道本次授权新增 / 刷新了哪几个账号。
pub fn gateway_token_snapshot(gateway_root: &Path) -> Result<HashMap<String, String>> {
    read_rows(gateway_root)?
        .into_iter()
        .map(|row| Ok((row.label, serde_json::to_string(&row.tokens)?)))
        .collect()
}

/// 快照里新增或令牌发生变化的 label。
pub fn changed_labels(before: &HashMap<String, String>, after: &HashMap<String, String>) -> HashSet<String> {
    after
        .iter()
        .filter(|(label, tokens)| before.get(*label) != Some(*tokens))
        .map(|(label, _)| label.clone())
        .collect()
}

/// 只导入 `before` 之后新增 / 变化的网关账号。
/// `before` 为 None（授权前读快照失败）或授权后读快照失败时退回全量导入，避免登录后没账号。
pub fn import_changed_since(
    paths: &Paths,
    gateway_root: &Path,
    before: Option<&HashMap<String, String>>,
) -> Result<GatewayImportReport> {
    let Some(before) = before else {
        return import_from_gateway(paths, gateway_root);
    };
    let after = match gateway_token_snapshot(gateway_root) {
        Ok(after) => after,
        Err(_) => return import_from_gateway(paths, gateway_root),
    };
    let wanted = changed_labels(before, &after);
    if wanted.is_empty() {
        return Ok(GatewayImportReport::default());
    }
    import_gateway_labels(paths, gateway_root, &wanted)
}

/// 导入网关库里的全部账号。显式「从网关导入账号」入口仍用这个语义。
pub fn import_from_gateway(paths: &Paths, gateway_root: &Path) -> Result<GatewayImportReport> {
    let decryptor = CredentialDecryptor::new(&paths.credentials_file);
    import_from_root(paths, gateway_root, None, &|plain| decryptor.encrypt_v2(V2_OS_SOURCE, plain))
}

/// 只导入指定 label 的网关账号（浏览器登录用）。
pub fn import_gateway_labels(
    paths: &Paths,
    gateway_root: &Path,
    wanted: &HashSet<String>,
) -> Result<GatewayImportReport> {
    let decryptor = CredentialDecryptor::new(&paths.credentials_file);
    import_from_root(paths, gateway_root, Some(wanted), &|plain| decryptor.encrypt_v2(V2_OS_SOURCE, plain))
}

fn import_from_root(
    paths: &Paths,
    gateway_root: &Path,
    wanted: Option<&HashSet<String>>,
    seal: &dyn Fn(&str) -> Result<String>,
) -> Result<GatewayImportReport> {
    let key = gateway_key(gateway_root)?;
    let mut rows = read_rows(gateway_root)?;
    if let Some(wanted) = wanted {
        rows.retain(|row| wanted.contains(&row.label));
    }
    let template = read_json_file(&paths.credentials_file).unwrap_or_else(|| json!({}));
    let decryptor = CredentialDecryptor::new(&paths.credentials_file);
    let store = Store::new(paths.clone());
    Ok(import_rows(rows, &key, &template, &decryptor, seal, &store))
}

/// 逐个网关账号：解令牌 → 拼登录态 → ZCode 验收预检 → 落快照。
/// 单个账号的问题记进 `report.skipped`，不中断其余账号。
fn import_rows(
    rows: Vec<GatewayRow>,
    key: &[u8],
    template: &Value,
    decryptor: &CredentialDecryptor,
    seal: &dyn Fn(&str) -> Result<String>,
    store: &Store,
) -> GatewayImportReport {
    let mut report = GatewayImportReport::default();

    for row in rows {
        let mut plain = Map::new();
        let mut decrypt_failed = None;
        for (name, value) in &row.tokens {
            let Some(text) = value.as_str() else { continue };
            match decrypt_v1(text, key) {
                Ok(p) => {
                    plain.insert(name.clone(), Value::String(p));
                }
                Err(e) => decrypt_failed = Some(e.to_string()),
            }
        }
        if plain.is_empty() {
            report.skipped.push(SkippedAccount {
                label: row.label,
                reason: decrypt_failed.unwrap_or_else(|| "没有可识别的令牌".into()),
            });
            continue;
        }

        let str_of = |k: &str| plain.get(k).and_then(Value::as_str).map(str::to_string);
        let Some(zcode_jwt) = str_of("zcode_jwt") else {
            report.skipped.push(SkippedAccount {
                label: row.label,
                reason: "缺少 zcode_jwt".into(),
            });
            continue;
        };
        let Some(user_id) = jwt_field(&zcode_jwt, "user_id") else {
            report.skipped.push(SkippedAccount {
                label: row.label,
                reason: "zcode_jwt 里没有 user_id".into(),
            });
            continue;
        };
        let Some(business_token) = str_of("business_token") else {
            report.skipped.push(SkippedAccount {
                label: row.label,
                reason: "缺少 business_token（会拿不到模型权限）".into(),
            });
            continue;
        };
        let provider = str_of("active_provider").unwrap_or_else(|| "zai".into());

        // user_info：网关没存，用 business_token 里的 username + user_id 拼归一化结构
        let username = jwt_field(&business_token, "username");
        let display_name = friendly_name(&row.label, username.as_deref(), &user_id);
        let user_info = build_user_info(&user_id, &display_name);

        let credentials = match build_credentials(
            seal,
            template,
            &provider,
            &user_id,
            &zcode_jwt,
            &business_token,
            &user_info,
        ) {
            Ok(v) => v,
            Err(e) => {
                report.skipped.push(SkippedAccount {
                    label: row.label,
                    reason: e.to_string(),
                });
                continue;
            }
        };

        // 入库前按 ZCode 冷启动的判定过一遍：ZCode 不认的快照，切过去只会被它清空会话
        let now = now_ms();
        let problems = session::check_session(decryptor, &credentials, now);
        if !problems.is_empty() {
            report.skipped.push(SkippedAccount {
                label: row.label,
                reason: format!(
                    "ZCode 不会接受这份登录态：{}",
                    problems.iter().map(ToString::to_string).collect::<Vec<_>>().join("；")
                ),
            });
            continue;
        }
        let credentials_text = match serde_json::to_string(&credentials) {
            Ok(text) => text,
            Err(error) => {
                report.skipped.push(SkippedAccount {
                    label: row.label,
                    reason: error.to_string(),
                });
                continue;
            }
        };

        let short_id: String = user_id.chars().take(8).collect();
        let existing = store.read_account(&short_id);
        let created = existing.is_none();
        let account = match existing {
            // 同一账号已有真实登录快照：ZCode 自己写的那份更完整，保留不动
            Some(existing) if existing.source != "gateway" => {
                report.imported.push(ImportedAccount {
                    id: existing.id,
                    name: existing.name,
                    provider: existing.provider,
                    created: false,
                });
                continue;
            }
            Some(mut existing) => {
                // 只在旧凭据会被 ZCode 拒收、或上游已判过期时才覆盖：切过去之后 ZCode 会回写
                // 更完整的登录态，那一份可能比网关库里的还新
                let stored = serde_json::from_str::<Value>(&existing.credentials).unwrap_or(Value::Null);
                let stale = existing.token_status.as_deref() == Some("expired")
                    || !session::check_session(decryptor, &stored, now).is_empty();
                if stale {
                    existing.credentials = credentials_text;
                    existing.provider = provider.clone();
                    existing.user_id = user_id.clone();
                    existing.updated_at = now;
                    existing.token_status = None;
                    // 早先导入的快照可能把 UUID 当了名字，顺带纠正成可读名
                    if existing.name.trim().is_empty() || existing.name == user_id {
                        existing.name = display_name.clone();
                    }
                }
                existing
            }
            None => Account {
                id: short_id.clone(),
                user_id: user_id.clone(),
                name: display_name.clone(),
                email: None,
                provider: provider.clone(),
                captured_at: now,
                updated_at: now,
                last_used_at: None,
                source: "gateway".into(),
                quota: None,
                quota_refreshed_at: None,
                token_status: None,
                today_used: None,
                today_used_at: None,
                history: Vec::new(),
                virtual_device_mid: None,
                credentials: credentials_text,
                config: None,
            },
        };
        if let Err(error) = store.save_account(&account) {
            report.skipped.push(SkippedAccount {
                label: row.label,
                reason: format!("写入快照失败：{error}"),
            });
            continue;
        }
        report.imported.push(ImportedAccount {
            id: short_id,
            name: account.name.clone(),
            provider,
            created,
        });
    }

    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::encrypt_payload;
    use crate::session::profile_parses;
    use rusqlite::params;

    const USER_ID: &str = "12345678-aaaa-bbbb-cccc-000000000000";
    const OTHER_ID: &str = "87654321-aaaa-bbbb-cccc-000000000000";
    const SECRET_HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const SHORT_ID: &str = "12345678";
    const ACCESS_TOKEN: &str = "access-token-value-000000000000";

    #[test]
    fn percent_decode_round_trip() {
        let raw = "%5B%22https%3A%2F%2Fapi.z.ai%22%2C%22zai%22%2C%22abc%22%2Cnull%2C1%5D";
        let decoded = percent_decode(raw).unwrap();
        assert_eq!(decoded, r#"["https://api.z.ai","zai","abc",null,1]"#);
    }

    #[test]
    fn find_project_key_matches_user() {
        let template = json!({
            "project-key-location:v1:%5B%22https%3A%2F%2Fapi.z.ai%22%2C%22zai%22%2C%22uid-1%22%2Cnull%2C1%5D": "enc:v2:os:xxx",
            "zcodejwttoken": "enc:v2:os:yyy"
        });
        let found = find_project_key(&template, "uid-1").unwrap();
        assert!(found.0.starts_with(PROJECT_KEY_PREFIX));
        assert_eq!(found.1, json!("enc:v2:os:xxx"));
        assert!(find_project_key(&template, "uid-2").is_none());
    }

    #[test]
    fn decrypt_rejects_wrong_key() {
        // nonce 12B / tag 16B 的合法 base64url 长度，密钥错误应落到「认证失败」
        let payload = "enc:v1:AAAAAAAAAAAAAAAA.AAAAAAAAAAAAAAAAAAAAAA.AAAAAAAA";
        let err = decrypt_v1(payload, &[7u8; 32]).unwrap_err();
        assert!(err.to_string().contains("认证失败"), "unexpected: {err}");
    }

    // ---------------- 拼登录态 ----------------

    /// 测试里不碰凭据管理器：seal 直接传明文（ZCode 的 legacy 解密器放行明文）
    fn plain_seal(plain: &str) -> Result<String> {
        Ok(plain.to_string())
    }

    /// 现有 credentials.json 的键：只编码 JSON 结构字符，URL 与 uuid 原样保留
    fn project_key_for(user_id: &str) -> String {
        format!("project-key-location:v1:%5B%22https%3A%2F%2Fapi.z.ai%22%2C%22zai%22%2C%22{user_id}%22%2Cnull%2C1%5D")
    }

    /// 与本机真实文件同构的模板：别的账号的会话代号 + 本账号的 project-key-location
    fn template() -> Value {
        json!({
            project_key_for(USER_ID): "plain-project-key",
            session::SESSION_REVISION_KEY: "revision-of-another-account",
        })
    }

    fn user_jwt(user_id: &str) -> String {
        format!("h.{}.s", B64URL.encode(json!({ "user_id": user_id }).to_string()))
    }

    fn build(provider: &str) -> Result<Value> {
        build_credentials(
            &plain_seal,
            &template(),
            provider,
            USER_ID,
            &user_jwt(USER_ID),
            ACCESS_TOKEN,
            &build_user_info(USER_ID, "zai-5cad"),
        )
    }

    /// 导入产出的登录态必须过 ZCode 冷启动那一关——网关账号「切换后被拒」的第一道防线
    #[test]
    fn built_session_passes_zcode_check_for_every_provider() {
        let decryptor = CredentialDecryptor::new(std::env::temp_dir().join("zs-test-credentials.json"));
        for provider in ["zai", "bigmodel"] {
            let credentials = build(provider).unwrap();
            let problems = session::check_session(&decryptor, &credentials, 0);
            assert!(problems.is_empty(), "{provider}: {problems:?}");
        }
    }

    #[test]
    fn session_revision_is_fresh_not_copied_from_template() {
        let credentials = build("zai").unwrap();
        let revision = credentials[session::SESSION_REVISION_KEY].as_str().unwrap();
        assert_ne!(revision, "revision-of-another-account");
        assert!(uuid::Uuid::parse_str(revision).is_ok(), "会话代号应是 uuid：{revision}");
    }

    /// zai 原始资料形状 `{user_id,name}` ZCode 只对 zai 系认；归一化形状对所有 provider 都认
    #[test]
    fn user_info_uses_shape_every_provider_accepts() {
        let profile = build_user_info(USER_ID, "zai-5cad").to_string();
        assert!(profile_parses("zai", &profile));
        assert!(profile_parses("bigmodel", &profile));
        assert_eq!(build("bigmodel").unwrap()["oauth:bigmodel:user_info"], json!(profile));
    }

    // ---------------- 端到端：网关令牌 → 快照 ----------------

    /// 模拟从网关库读出的一行：令牌已用 secret.key 派生的密钥加密。
    /// ZCode 的 credentials.json（模板）与应用数据目录都指向同一个临时目录，
    /// 反复调用 `import()` 都落在同一个快照库上，相当于用户「再点一次从网关导入」。
    struct Fixture {
        _temp: tempfile::TempDir,
        paths: Paths,
        key: Vec<u8>,
        rows: Vec<GatewayRow>,
    }

    fn fixture(label: &str) -> Fixture {
        let temp = tempfile::tempdir().unwrap();
        let mut paths = Paths::resolve();
        paths.data_dir = temp.path().join("data");
        paths.credentials_file = temp.path().join("credentials.json");
        std::fs::write(&paths.credentials_file, template().to_string()).unwrap();

        // 密钥派生与 gateway_key 一致：sha256(secret.key 的文本)
        let secret = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let key = Sha256::digest(secret.as_bytes()).to_vec();
        let encrypted: Map<String, Value> = gateway_tokens()
            .as_object()
            .unwrap()
            .iter()
            .map(|(name, value)| {
                let plain = value.as_str().unwrap();
                (name.clone(), json!(format!("enc:v1:{}", encrypt_payload(&key, plain).unwrap())))
            })
            .collect();
        Fixture {
            _temp: temp,
            paths,
            key,
            rows: vec![GatewayRow { label: label.to_string(), tokens: encrypted }],
        }
    }

    /// 网关库里一个账号的明文令牌
    fn gateway_tokens() -> Value {
        json!({
            "active_provider": "zai",
            "business_token": ACCESS_TOKEN,
            "zcode_jwt": user_jwt(USER_ID),
        })
    }

    impl Fixture {
        fn import(&self) -> GatewayImportReport {
            let template = read_json_file(&self.paths.credentials_file).unwrap();
            let decryptor = CredentialDecryptor::new(self.paths.credentials_file.clone());
            let store = Store::new(self.paths.clone());
            import_rows(self.rows.clone(), &self.key, &template, &decryptor, &plain_seal, &store)
        }

        fn read(&self) -> Account {
            Store::new(self.paths.clone()).read_account(SHORT_ID).unwrap()
        }

        fn save(&self, account: &Account) {
            Store::new(self.paths.clone()).save_account(account).unwrap();
        }

        fn credentials_of(&self, account: &Account) -> Value {
            serde_json::from_str(&account.credentials).unwrap()
        }
    }

    #[test]
    fn import_creates_switchable_snapshot() {
        let fixture = fixture("OAuth-zai-5cad");
        let report = fixture.import();
        assert!(report.skipped.is_empty(), "{:?}", report.skipped);
        let imported = &report.imported[0];
        assert_eq!(
            (imported.id.as_str(), imported.name.as_str(), imported.provider.as_str()),
            (SHORT_ID, "zai-5cad", "zai")
        );
        assert!(imported.created);

        let account = fixture.read();
        assert_eq!((account.source.as_str(), account.user_id.as_str()), ("gateway", USER_ID));
        let credentials = fixture.credentials_of(&account);
        assert_eq!(credentials[session::JWT_KEY], json!(user_jwt(USER_ID)));
        assert_eq!(credentials["oauth:zai:access_token"], json!(ACCESS_TOKEN));
        assert_eq!(credentials[project_key_for(USER_ID)], json!("plain-project-key"), "project-key-location 原样复制");
    }

    /// 重新导入：健康的网关快照原样保留——切过去之后 ZCode 会回写登录态，那一份可能比网关库里的还新
    #[test]
    fn reimport_keeps_healthy_gateway_snapshot() {
        let fixture = fixture("OAuth-zai-5cad");
        fixture.import();
        let mut account = fixture.read();
        account.name = "我的小号".into();
        // ZCode 回写过的健康登录态：令牌已被它刷新
        let mut refreshed = build("zai").unwrap();
        refreshed["oauth:zai:access_token"] = json!("refreshed-by-zcode-0000000000000");
        account.credentials = refreshed.to_string();
        fixture.save(&account);

        let report = fixture.import();
        assert!(!report.imported[0].created);
        let after = fixture.read();
        assert_eq!(after.name, "我的小号");
        assert_eq!(
            fixture.credentials_of(&after)["oauth:zai:access_token"],
            json!("refreshed-by-zcode-0000000000000"),
            "健康凭据不该被网关库里的旧令牌覆盖"
        );
    }

    /// 重新导入：旧凭据是早期版本写坏的（ZCode 不认）→ 用网关的新令牌覆盖，命名保留
    #[test]
    fn reimport_replaces_credentials_zcode_would_reject() {
        let fixture = fixture("OAuth-zai-5cad");
        fixture.import();
        let mut account = fixture.read();
        account.name = "我的小号".into();
        // 早期版本给 bigmodel 账号写的是 zai 原始资料形状的 user_info：ZCode 解不出资料
        account.credentials = json!({
            session::ACTIVE_PROVIDER_KEY: "bigmodel",
            session::JWT_KEY: user_jwt(USER_ID),
            "oauth:bigmodel:access_token": "old-access-token-value-00000000",
            "oauth:bigmodel:user_info": json!({ "user_id": USER_ID, "name": "x" }).to_string(),
        })
        .to_string();
        fixture.save(&account);

        let report = fixture.import();
        assert_eq!(report.imported.len(), 1);
        let after = fixture.read();
        assert_eq!(after.name, "我的小号", "命名保留");
        assert_eq!(after.provider, "zai");
        let credentials = fixture.credentials_of(&after);
        assert_eq!(credentials["oauth:zai:access_token"], json!(ACCESS_TOKEN), "凭据应换成网关的新令牌");
        assert!(session::check_session(
            &CredentialDecryptor::new(fixture.paths.credentials_file.clone()),
            &credentials,
            0
        )
        .is_empty());
    }

    /// 重新导入：上游已判过期的快照 → 用网关的新令牌覆盖，并清掉过期标记
    #[test]
    fn reimport_replaces_expired_gateway_credentials() {
        let fixture = fixture("OAuth-zai-5cad");
        fixture.import();
        let mut account = fixture.read();
        account.token_status = Some("expired".into());
        // 令牌已被上游作废，ZCode 回写进了快照
        let mut credentials = fixture.credentials_of(&account);
        credentials["oauth:zai:access_token"] = json!("token-that-died-0000000000000000");
        account.credentials = credentials.to_string();
        fixture.save(&account);

        fixture.import();
        let after = fixture.read();
        assert_eq!(after.token_status, None, "换上新令牌后过期标记应清掉");
        assert_eq!(fixture.credentials_of(&after)["oauth:zai:access_token"], json!(ACCESS_TOKEN));
    }

    /// 同一账号已经有真实登录快照：ZCode 自己写的那份更完整，网关导入不碰它
    #[test]
    fn real_login_snapshot_is_never_overwritten() {
        let fixture = fixture("OAuth-zai-5cad");
        fixture.import();
        let mut account = fixture.read();
        account.source = "manual".into();
        account.name = "真实登录".into();
        account.credentials = "{\"zcode-written\":true}".to_string();
        fixture.save(&account);

        let report = fixture.import();
        let after = fixture.read();
        assert_eq!(after.credentials, "{\"zcode-written\":true}");
        assert_eq!(after.name, "真实登录");
        assert!(!report.imported[0].created);
    }

    /// ZCode 不会接受的登录态（模板里没有该账号的 project-key-location）不入库，原因带回前端
    #[test]
    fn session_zcode_would_reject_is_skipped() {
        let fixture = fixture("OAuth-zai-5cad");
        std::fs::write(&fixture.paths.credentials_file, "{}").unwrap();
        let report = fixture.import();
        assert!(report.imported.is_empty());
        assert_eq!(report.skipped.len(), 1);
        let reason = &report.skipped[0].reason;
        assert!(reason.contains("project-key-location"), "{reason}");
        assert!(Store::new(fixture.paths.clone()).read_account(SHORT_ID).is_none());
    }

    // ---------------- 浏览器登录的差异导入 ----------------

    fn encrypted_tokens_for(user_id: &str) -> Map<String, Value> {
        let key = Sha256::digest(SECRET_HEX.as_bytes()).to_vec();
        json!({
            "active_provider": "zai",
            "business_token": ACCESS_TOKEN,
            "zcode_jwt": user_jwt(user_id),
        })
        .as_object()
        .unwrap()
        .iter()
        .map(|(name, value)| {
            let plain = value.as_str().unwrap();
            (name.clone(), json!(format!("enc:v1:{}", encrypt_payload(&key, plain).unwrap())))
        })
        .collect()
    }

    fn add_gateway_row(root: &tempfile::TempDir, label: &str, user_id: &str) {
        let raw = serde_json::to_string(&encrypted_tokens_for(user_id)).unwrap();
        let conn = Connection::open(root.path().join("zcode2api.db")).unwrap();
        conn.execute(
            "insert into accounts (label, enc_tokens, created_at) values (?1, ?2, ?3)",
            params![label, raw, 1i64],
        )
        .unwrap();
    }

    fn gateway_root_with(rows: &[(&str, &str)]) -> tempfile::TempDir {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("secret.key"), SECRET_HEX).unwrap();
        let conn = Connection::open(temp.path().join("zcode2api.db")).unwrap();
        conn.execute_batch(
            "create table accounts (label text not null, enc_tokens text not null, created_at integer not null)",
        )
        .unwrap();
        drop(conn);
        for (label, user_id) in rows {
            add_gateway_row(&temp, label, user_id);
        }
        temp
    }

    #[test]
    fn changed_labels_includes_a_refreshed_existing_account() {
        let before = HashMap::from([("OAuth-a".to_string(), "old-tokens".to_string())]);
        let after = HashMap::from([("OAuth-a".to_string(), "new-tokens".to_string())]);
        assert_eq!(changed_labels(&before, &after), HashSet::from(["OAuth-a".to_string()]));
    }

    #[test]
    fn token_snapshot_detects_only_the_newly_authorized_account() {
        let root = gateway_root_with(&[("OAuth-old", OTHER_ID)]);
        let before = gateway_token_snapshot(root.path()).unwrap();
        assert_eq!(before.len(), 1);

        // 授权完成后，网关库里多了一行；旧账号的令牌没动
        add_gateway_row(&root, "OAuth-new", USER_ID);
        let after = gateway_token_snapshot(root.path()).unwrap();
        let changed = changed_labels(&before, &after);
        assert_eq!(changed.len(), 1);
        assert!(changed.contains("OAuth-new"));
        assert!(!changed.contains("OAuth-old"));
    }

    #[test]
    fn filtered_import_does_not_resurrect_deleted_accounts() {
        let root = gateway_root_with(&[("OAuth-old", OTHER_ID), ("OAuth-new", USER_ID)]);
        let temp = tempfile::tempdir().unwrap();
        let mut paths = Paths::resolve();
        paths.data_dir = temp.path().join("data");
        paths.credentials_file = temp.path().join("credentials.json");
        std::fs::write(
            &paths.credentials_file,
            json!({
                project_key_for(OTHER_ID): "plain-other",
                project_key_for(USER_ID): "plain-project-key",
                session::SESSION_REVISION_KEY: "revision-of-another-account",
            })
            .to_string(),
        )
        .unwrap();

        let wanted = HashSet::from(["OAuth-new".to_string()]);
        let report = import_from_root(&paths, root.path(), Some(&wanted), &plain_seal).unwrap();
        assert!(report.skipped.is_empty(), "{:?}", report.skipped);
        assert_eq!(report.imported.len(), 1);
        assert_eq!(report.imported[0].id, SHORT_ID);

        let store = Store::new(paths);
        assert!(store.read_account(SHORT_ID).is_some());
        assert!(store.read_account("87654321").is_none(), "已删掉的账号不该被同步回来");
    }
}
