//! 登录态（credentials.json）的「ZCode 验收预检」与「修复」。
//!
//! 切换 = 把快照写进 credentials.json 再让 ZCode 读。ZCode host 冷启动时按
//! `restoreCachedSessionState` / `loadSessionSnapshot` 判定这份登录态（规则见
//! zcode-switch-framework.md §1.1.1）。任何一项不过都不是「报错」，而是**静默清空会话**
//! ——用户看到的就是「切换后被登出」。所以写入之前先在这里逐项核对：能修的修，
//! 修不了的拒绝切换——此时还没杀进程、没写文件。

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::crypto::{envelope_of, parse_v2, CredentialDecryptor, Envelope};
use crate::error::{Result, ZsError};
use crate::fingerprint::decode_jwt;

pub const ACTIVE_PROVIDER_KEY: &str = "oauth:active_provider";
pub const JWT_KEY: &str = "zcodejwttoken";
pub const SESSION_REVISION_KEY: &str = "oauth:session_revision";

/// ZCode 判 JWT 过期的宽限：`now + 30s >= exp` 即算过期
const JWT_EXPIRY_GRACE_MS: i64 = 30_000;
/// 距过期不足 24 小时视为「即将过期」，提前提醒用户续期
pub const SOON_EXPIRY_WINDOW_MS: i64 = 24 * 60 * 60 * 1000;

/// 面向前端/CLI 的登录态健康摘要（本地只读解密 + JWT 过期解析，零网络流量）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionHealth {
    /// `valid` | `expiring` | `expired` | `invalid`
    pub status: String,
    /// 各令牌中最早的过期时间（毫秒）；无 `exp` 字段时为 None
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    /// 异常或过期原因（供界面展示）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// zai 系：ZCode 对它的 user_info 另接受上游原始资料形状
pub fn is_zai_provider(provider: &str) -> bool {
    provider == "zai" || provider == "zai_cn"
}

/// 本机实证启用的 provider adapter（zai_cn 见 ZCode 常量）
fn is_known_provider(provider: &str) -> bool {
    is_zai_provider(provider) || provider == "bigmodel"
}

/// 一条会让 ZCode 拒绝（清空）这份登录态的问题。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    /// credentials 不是 JSON 对象
    NotAnObject,
    /// 某个值既不是字符串也不是 null：ZCode 读取时直接抛错
    NotStringValue {
        key: String,
    },
    /// 密文信封是 ZCode 不认的形状（以 `enc:` 开头但不是 v1 / 完整的 v2）
    UnreadableEnvelope {
        key: String,
    },
    /// 形状对但解不开（密钥不符 / 数据损坏 / 主密钥读不到）
    Undecryptable {
        key: String,
        reason: String,
    },
    MissingActiveProvider,
    UnknownProvider(String),
    MissingToken {
        key: String,
    },
    /// user_info 解析不出账号资料
    UnparsableProfile {
        key: String,
    },
    ExpiredToken {
        key: String,
        expires_at_ms: i64,
    },
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Problem::NotAnObject => write!(f, "登录态不是 JSON 对象"),
            Problem::NotStringValue { key } => write!(f, "「{key}」不是字符串值"),
            Problem::UnreadableEnvelope { key } => {
                write!(
                    f,
                    "「{key}」的密文格式 ZCode 不认（会被判为损坏并清空整个会话）"
                )
            }
            Problem::Undecryptable { key, reason } => write!(f, "「{key}」无法解密：{reason}"),
            Problem::MissingActiveProvider => {
                write!(f, "缺少 {ACTIVE_PROVIDER_KEY}（ZCode 会当作未登录）")
            }
            Problem::UnknownProvider(provider) => write!(
                f,
                "{ACTIVE_PROVIDER_KEY} 是 ZCode 不认识的 provider：{provider}"
            ),
            Problem::MissingToken { key } => write!(f, "缺少 {key}"),
            Problem::UnparsableProfile { key } => {
                write!(
                    f,
                    "「{key}」解析不出账号资料（需要字符串 id / username / displayName）"
                )
            }
            Problem::ExpiredToken { key, expires_at_ms } => {
                let at = chrono::DateTime::from_timestamp_millis(*expires_at_ms)
                    .map(|t| {
                        t.with_timezone(&chrono::Local)
                            .format("%m-%d %H:%M")
                            .to_string()
                    })
                    .unwrap_or_else(|| expires_at_ms.to_string());
                write!(f, "「{key}」已于 {at} 过期（请在来源处刷新后重新导入）")
            }
        }
    }
}

/// 复刻 ZCode `parseStoredUserProfile`：`{id, username, displayName}` 三者都是字符串；
/// zai 系账号另接受上游原始资料 `{user_id, name, email, avatar}`（`toOAuthUserProfileFromRawZaiUser`）。
pub fn profile_parses(provider: &str, plain: &str) -> bool {
    let Ok(Value::Object(fields)) = serde_json::from_str::<Value>(plain) else {
        return false;
    };
    if profile_is_normalized(&fields) {
        return true;
    }
    if !is_zai_provider(provider) {
        return false;
    }
    let user_id = fields
        .get("user_id")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let name = fields
        .get("name")
        .and_then(Value::as_str)
        .map(|n| n.trim())
        .unwrap_or("");
    let email = fields.get("email").and_then(Value::as_str).unwrap_or("");
    !name.is_empty() || !email.is_empty() || user_id != "unknown"
}

fn profile_is_normalized(fields: &Map<String, Value>) -> bool {
    ["id", "username", "displayName"]
        .iter()
        .all(|name| fields.get(*name).is_some_and(Value::is_string))
}

/// 把 zai 原始资料形状的 user_info 改写成 ZCode 对所有 provider 都认的
/// `{id, username, displayName, email, avatarUrl}`——与参考项目 wjsqqj/zcode-switch 存的形状一致。
/// 已经能被 ZCode 解析、或不是这种形状时返回 None（不需要改）。
pub fn normalize_profile(plain: &str) -> Option<String> {
    let Ok(Value::Object(fields)) = serde_json::from_str::<Value>(plain) else {
        return None;
    };
    if profile_is_normalized(&fields) {
        return None;
    }
    let text = |name: &str| {
        fields
            .get(name)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let id = text("user_id")?;
    let name = text("name").or_else(|| text("email")).unwrap_or(id);
    Some(
        serde_json::json!({
            "id": id,
            "username": name,
            "displayName": name,
            "email": text("email").unwrap_or(""),
            "avatarUrl": text("avatar").unwrap_or(""),
        })
        .to_string(),
    )
}

/// 按 ZCode 冷启动的判定逐项核对一份登录态，返回全部问题（空 = ZCode 会接受）。
pub fn check_session(
    decryptor: &CredentialDecryptor,
    credentials: &Value,
    now_ms: i64,
) -> Vec<Problem> {
    let mut problems = Vec::new();
    let Some(entries) = credentials.as_object() else {
        problems.push(Problem::NotAnObject);
        return problems;
    };

    // 1) 会话键 ZCode 都得能解开（plain = 键 → 解密后的明文）
    let mut plain = std::collections::BTreeMap::new();
    for (key, value) in entries {
        match value {
            Value::Null => {}
            Value::String(text) => match envelope_of(text) {
                Envelope::Plain => {
                    plain.insert(key.clone(), text.clone());
                }
                Envelope::V1 | Envelope::V2 => match decryptor.decrypt(text) {
                    Ok(decrypted) => {
                        plain.insert(key.clone(), decrypted);
                    }
                    Err(error) => problems.push(Problem::Undecryptable {
                        key: key.clone(),
                        reason: error.to_string(),
                    }),
                },
                Envelope::V2WithoutFingerprint | Envelope::Unknown => {
                    problems.push(Problem::UnreadableEnvelope { key: key.clone() });
                }
            },
            _ => problems.push(Problem::NotStringValue { key: key.clone() }),
        }
    }
    let text_of = |key: &str| {
        plain
            .get(key)
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    };

    // 2) active provider 必须是 ZCode 认识的
    let Some(provider) = text_of(ACTIVE_PROVIDER_KEY) else {
        problems.push(Problem::MissingActiveProvider);
        return problems;
    };
    if !is_known_provider(&provider) {
        problems.push(Problem::UnknownProvider(provider));
        return problems;
    }

    // 3) 身份令牌与访问令牌缺一不可（没有 access_token 就没有 token set，等于未登录）
    let token_keys = [
        JWT_KEY.to_string(),
        format!("oauth:{provider}:access_token"),
    ];
    for key in &token_keys {
        if text_of(key).is_none() {
            problems.push(Problem::MissingToken { key: key.clone() });
        }
    }

    // 4) user_info 解析不出资料 = 未登录
    let profile_key = format!("oauth:{provider}:user_info");
    if let Some(profile) = text_of(&profile_key) {
        if !profile_parses(&provider, &profile) {
            problems.push(Problem::UnparsableProfile { key: profile_key });
        }
    }

    // 5) 带 exp 的 JWT 不能过期。ZCode 对个别 provider 豁免 access_token 的检查，
    //    这里一律检查（从严）：放过一个过期的，写进去也是被清空
    for key in &token_keys {
        let Some(token) = text_of(key) else { continue };
        if let Some(expires_at_ms) = jwt_expires_at_ms(&token) {
            if now_ms + JWT_EXPIRY_GRACE_MS >= expires_at_ms {
                problems.push(Problem::ExpiredToken {
                    key: key.clone(),
                    expires_at_ms,
                });
            }
        }
    }
    problems
}

fn jwt_expires_at_ms(token: &str) -> Option<i64> {
    let exp = decode_jwt(token)?.get("exp")?.as_f64()?;
    (exp.is_finite() && exp > 0.0).then_some((exp * 1000.0) as i64)
}

/// 评估一份登录态的健康状态（valid / expiring / expired / invalid）与最早令牌过期时间。
pub fn inspect_session_health(
    decryptor: &CredentialDecryptor,
    credentials: &Value,
    now_ms: i64,
    soon_window_ms: i64,
) -> SessionHealth {
    let problems = check_session(decryptor, credentials, now_ms);
    let expires_at = earliest_token_expiry_ms(decryptor, credentials);
    if let Some(expired_ms) = problems.iter().find_map(|p| match p {
        Problem::ExpiredToken { expires_at_ms, .. } => Some(*expires_at_ms),
        _ => None,
    }) {
        let reason = problems
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("；");
        return SessionHealth {
            status: "expired".into(),
            expires_at: Some(expires_at.unwrap_or(expired_ms)),
            reason: Some(reason),
        };
    }
    if !problems.is_empty() {
        let reason = problems
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("；");
        return SessionHealth {
            status: "invalid".into(),
            expires_at,
            reason: Some(reason),
        };
    }
    if let Some(exp) = expires_at {
        if soon_window_ms > 0 && exp.saturating_sub(now_ms) <= soon_window_ms {
            return SessionHealth {
                status: "expiring".into(),
                expires_at: Some(exp),
                reason: None,
            };
        }
    }
    SessionHealth {
        status: "valid".into(),
        expires_at,
        reason: None,
    }
}

fn earliest_token_expiry_ms(decryptor: &CredentialDecryptor, credentials: &Value) -> Option<i64> {
    let entries = credentials.as_object()?;
    let provider = entries
        .get(ACTIVE_PROVIDER_KEY)
        .and_then(Value::as_str)
        .and_then(|raw| decryptor.decrypt_opt(raw))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut keys = vec![JWT_KEY.to_string()];
    if let Some(provider) = provider {
        keys.push(format!("oauth:{provider}:access_token"));
    }
    keys.iter()
        .filter_map(|key| entries.get(key)?.as_str())
        .filter_map(|raw| decryptor.decrypt_opt(raw))
        .filter_map(|token| jwt_expires_at_ms(token.trim()))
        .min()
}

/// 把明文按「原值的写法」落回密文：原来是 enc:v2 就按同一个 source 重新封装，
/// 原来是明文 / enc:v1 就保持明文（ZCode 的 legacy 解密器放行，读到后自动迁移）。
pub(crate) fn reseal_like(
    decryptor: &CredentialDecryptor,
    original: &str,
    plain: &str,
) -> Result<String> {
    match envelope_of(original) {
        Envelope::V2 | Envelope::V2WithoutFingerprint => {
            let source = parse_v2(original)
                .map(|envelope| envelope.source)
                .unwrap_or("os");
            decryptor.encrypt_v2(source, plain)
        }
        Envelope::Plain | Envelope::V1 | Envelope::Unknown => Ok(plain.to_string()),
    }
}

/// 把快照里 ZCode 不认、但我们知道正确写法的值修掉，返回修过的键名。
///
/// - 旧版漏指纹的 `enc:v2:<source>:<payload>`：解开，按完整格式重新封装
/// - 非 zai 系账号的 user_info 是 zai 原始资料形状：改写成通用形状（见 `normalize_profile`）
pub fn repair_session(
    decryptor: &CredentialDecryptor,
    credentials: &mut Value,
) -> Result<Vec<String>> {
    let Some(entries) = credentials.as_object_mut() else {
        return Err(ZsError::msg("登录态不是 JSON 对象"));
    };
    let mut repaired = Vec::new();

    let legacy_keys: Vec<String> = entries
        .iter()
        .filter(|(_, value)| {
            value
                .as_str()
                .is_some_and(|text| matches!(envelope_of(text), Envelope::V2WithoutFingerprint))
        })
        .map(|(key, _)| key.clone())
        .collect();
    for key in legacy_keys {
        let original = entries
            .get(&key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let plain = decryptor
            .decrypt(&original)
            .map_err(|error| ZsError::msg(format!("修复「{key}」失败：{error}")))?;
        entries.insert(
            key.clone(),
            Value::String(reseal_like(decryptor, &original, &plain)?),
        );
        repaired.push(key);
    }

    let provider = entries
        .get(ACTIVE_PROVIDER_KEY)
        .and_then(Value::as_str)
        .and_then(|raw| decryptor.decrypt_opt(raw))
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    if let Some(provider) = provider.filter(|provider| !is_zai_provider(provider)) {
        let key = format!("oauth:{provider}:user_info");
        if let Some(original) = entries.get(&key).and_then(Value::as_str) {
            if let Some(normalized) = decryptor
                .decrypt_opt(original)
                .and_then(|plain| normalize_profile(&plain))
            {
                entries.insert(
                    key.clone(),
                    Value::String(reseal_like(decryptor, original, &normalized)?),
                );
                repaired.push(key);
            }
        }
    }
    Ok(repaired)
}

/// 切换前的完整预处理：修复已知旧写法 → 换新的会话代号 → 逐项核对。
///
/// 返回处理后的登录态与修复过的键名。有问题时返回 Err，消息里列出全部问题。
pub fn prepare_for_zcode(
    decryptor: &CredentialDecryptor,
    credentials: &Value,
    now_ms: i64,
) -> Result<(Value, Vec<String>)> {
    let mut prepared = credentials.clone();
    let repaired = repair_session(decryptor, &mut prepared)?;

    // 会话代号：ZCode 每次提交会话都 `id()` 生成新值，只用它检测「读到的还是不是同一份会话」。
    // 切换就是换了会话，必须换新——早期网关导入的快照把别的账号的代号原样抄了过来，
    // 沿用的话 ZCode host（热切换时不重启）看不出会话变过。
    let fresh = uuid::Uuid::new_v4().to_string();
    if let Some(entries) = prepared.as_object_mut() {
        let previous = entries
            .get(SESSION_REVISION_KEY)
            .and_then(Value::as_str)
            .unwrap_or("");
        entries.insert(
            SESSION_REVISION_KEY.into(),
            Value::String(reseal_like(decryptor, previous, &fresh)?),
        );
    }

    let problems = check_session(decryptor, &prepared, now_ms);
    if problems.is_empty() {
        return Ok((prepared, repaired));
    }
    let listed = problems
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("；");
    Err(ZsError::msg(format!(
        "ZCode 不会接受这份登录态，已取消切换（未做任何改动）：{listed}"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{encrypt_payload, seal_v2, V2_OS_PREFIX};
    use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
    use base64::Engine as _;

    const KEY: [u8; 32] = [7u8; 32];
    const OTHER_KEY: [u8; 32] = [9u8; 32];
    const UID: &str = "12345678-aaaa-bbbb-cccc-000000000000";
    /// 整秒时间戳，便于 exp 秒/毫秒换算不失真
    const NOW: i64 = 1_765_000_000_000;

    fn decryptor() -> CredentialDecryptor {
        CredentialDecryptor::with_test_os_key(
            std::env::temp_dir().join("zs-test-credentials.json"),
            KEY,
        )
    }

    fn jwt(exp_offset_ms: Option<i64>) -> String {
        let mut payload = serde_json::json!({ "user_id": UID });
        if let Some(offset) = exp_offset_ms {
            payload["exp"] = ((NOW + offset) / 1000).into();
        }
        format!("h.{}.s", B64.encode(payload.to_string()))
    }

    /// 一份完整、ZCode 会接受的明文登录态
    fn session(provider: &str) -> Value {
        let mut credentials = serde_json::json!({
            ACTIVE_PROVIDER_KEY: provider,
            SESSION_REVISION_KEY: "old-revision",
            JWT_KEY: jwt(None),
        });
        let entries = credentials.as_object_mut().unwrap();
        entries.insert(
            format!("oauth:{provider}:access_token"),
            Value::String("access-token-value-000000000000".into()),
        );
        entries.insert(
            format!("oauth:{provider}:user_info"),
            Value::String(
                serde_json::json!({ "id": UID, "username": "tester", "displayName": "tester" })
                    .to_string(),
            ),
        );
        credentials
    }

    #[test]
    fn complete_session_passes() {
        for provider in ["zai", "zai_cn", "bigmodel"] {
            assert!(
                check_session(&decryptor(), &session(provider), NOW).is_empty(),
                "{provider}"
            );
        }
    }

    #[test]
    fn encrypted_session_passes() {
        let decryptor = decryptor();
        let mut credentials = session("zai");
        for value in credentials.as_object_mut().unwrap().values_mut() {
            *value = Value::String(decryptor.encrypt_v2("os", value.as_str().unwrap()).unwrap());
        }
        assert!(check_session(&decryptor, &credentials, NOW).is_empty());
    }

    #[test]
    fn zai_raw_profile_passes_for_zai_only() {
        let raw = serde_json::json!({ "user_id": UID, "name": "L Bing" }).to_string();
        let mut zai = session("zai");
        zai["oauth:zai:user_info"] = Value::String(raw.clone());
        assert!(check_session(&decryptor(), &zai, NOW).is_empty());

        // 旧版网关导入给 bigmodel 写的就是这种形状：ZCode 只对 zai 系认它
        let mut bigmodel = session("bigmodel");
        bigmodel["oauth:bigmodel:user_info"] = Value::String(raw);
        assert_eq!(
            check_session(&decryptor(), &bigmodel, NOW),
            vec![Problem::UnparsableProfile {
                key: "oauth:bigmodel:user_info".into()
            }]
        );
    }

    #[test]
    fn missing_and_unknown_provider_are_reported() {
        let decryptor = decryptor();
        assert_eq!(
            check_session(&decryptor, &serde_json::json!({ "other": "x" }), NOW),
            vec![Problem::MissingActiveProvider]
        );
        let mut credentials = session("zai");
        credentials[ACTIVE_PROVIDER_KEY] = Value::String("openai".into());
        assert_eq!(
            check_session(&decryptor, &credentials, NOW),
            vec![Problem::UnknownProvider("openai".into())]
        );
    }

    #[test]
    fn missing_tokens_are_reported() {
        let decryptor = decryptor();
        let mut credentials = session("zai");
        credentials.as_object_mut().unwrap().remove(JWT_KEY);
        credentials["oauth:zai:access_token"] = Value::String("   ".into());
        assert_eq!(
            check_session(&decryptor, &credentials, NOW),
            vec![
                Problem::MissingToken {
                    key: JWT_KEY.into()
                },
                Problem::MissingToken {
                    key: "oauth:zai:access_token".into()
                },
            ]
        );
    }

    #[test]
    fn expired_jwt_is_rejected() {
        let decryptor = decryptor();
        let mut credentials = session("zai");
        credentials[JWT_KEY] = Value::String(jwt(Some(60_000))); // 还剩 60 秒 → 通过
        assert!(check_session(&decryptor, &credentials, NOW).is_empty());

        credentials[JWT_KEY] = Value::String(jwt(Some(10_000))); // 落进 ZCode 的 30 秒宽限 → 过期
        assert_eq!(
            check_session(&decryptor, &credentials, NOW),
            vec![Problem::ExpiredToken {
                key: JWT_KEY.into(),
                expires_at_ms: NOW + 10_000
            }]
        );
    }

    #[test]
    fn unreadable_values_are_reported() {
        let decryptor = decryptor();
        let mut credentials = session("zai");
        // 另一把主密钥加密的值：形状对，解不开（active_provider 读不出来，所以还会连带报缺 provider）
        credentials[ACTIVE_PROVIDER_KEY] = Value::String(seal_v2("os", &OTHER_KEY, "zai").unwrap());
        let problems = check_session(&decryptor, &credentials, NOW);
        assert!(
            problems
                .iter()
                .any(|problem| matches!(problem, Problem::Undecryptable { key, .. } if key == ACTIVE_PROVIDER_KEY)),
            "{problems:?}"
        );
        assert!(
            problems.contains(&Problem::MissingActiveProvider),
            "{problems:?}"
        );

        let mut credentials = session("zai");
        // 旧版漏指纹的值 / 未知前缀 / 非字符串
        credentials[JWT_KEY] = Value::String(format!(
            "{V2_OS_PREFIX}{}",
            encrypt_payload(&KEY, "jwt").unwrap()
        ));
        credentials["oauth:zai:access_token"] = Value::String("enc:v9:x".into());
        credentials["oauth:zai:user_info"] = serde_json::json!(5);
        // 键的遍历顺序随 JSON 实现而定，比对前两边都排序
        let sorted = |problems: &[Problem]| {
            let mut texts = problems.iter().map(ToString::to_string).collect::<Vec<_>>();
            texts.sort();
            texts
        };
        assert_eq!(
            sorted(&check_session(&decryptor, &credentials, NOW)),
            sorted(&[
                Problem::UnreadableEnvelope {
                    key: JWT_KEY.into()
                },
                Problem::NotStringValue {
                    key: "oauth:zai:user_info".into()
                },
                Problem::UnreadableEnvelope {
                    key: "oauth:zai:access_token".into()
                },
                Problem::MissingToken {
                    key: JWT_KEY.into()
                },
                Problem::MissingToken {
                    key: "oauth:zai:access_token".into()
                },
            ])
        );

        assert_eq!(
            check_session(&decryptor, &serde_json::json!("[]"), NOW),
            vec![Problem::NotAnObject]
        );
    }

    #[test]
    fn repair_reseals_legacy_envelopes_with_fingerprint() {
        let decryptor = decryptor();
        let mut credentials = session("zai");
        let mut keys = [
            ACTIVE_PROVIDER_KEY,
            JWT_KEY,
            "oauth:zai:access_token",
            "oauth:zai:user_info",
        ];
        keys.sort_unstable(); // 修复的先后顺序随键遍历顺序而定，比对前先排好
        for key in keys {
            let plain = credentials[key].as_str().unwrap();
            credentials[key] = Value::String(format!(
                "{V2_OS_PREFIX}{}",
                encrypt_payload(&KEY, plain).unwrap()
            ));
        }
        let before = credentials.clone();
        // 修复前：四个值 ZCode 都不认（令牌读不出来，还会连带报缺令牌）
        let unreadable = |problems: &[Problem]| {
            problems
                .iter()
                .filter(|problem| matches!(problem, Problem::UnreadableEnvelope { .. }))
                .count()
        };
        assert_eq!(unreadable(&check_session(&decryptor, &credentials, NOW)), 4);

        let mut repaired = repair_session(&decryptor, &mut credentials).unwrap();
        repaired.sort();
        assert_eq!(repaired, keys, "四个值都应被修复");
        for key in keys {
            let sealed = credentials[key].as_str().unwrap();
            assert!(matches!(envelope_of(sealed), Envelope::V2), "{key}");
            assert_eq!(
                decryptor.decrypt(sealed).unwrap(),
                decryptor.decrypt(before[key].as_str().unwrap()).unwrap()
            );
        }
        assert!(check_session(&decryptor, &credentials, NOW).is_empty());
    }

    #[test]
    fn repair_rewrites_raw_profile_for_non_zai_providers() {
        let decryptor = decryptor();
        let mut credentials = session("bigmodel");
        credentials["oauth:bigmodel:user_info"] =
            Value::String(serde_json::json!({ "user_id": UID, "name": "vhwtesn7" }).to_string());
        let repaired = repair_session(&decryptor, &mut credentials).unwrap();
        assert_eq!(repaired, vec!["oauth:bigmodel:user_info"]);
        let profile: Value =
            serde_json::from_str(credentials["oauth:bigmodel:user_info"].as_str().unwrap())
                .unwrap();
        assert_eq!(
            profile,
            serde_json::json!({ "id": UID, "username": "vhwtesn7", "displayName": "vhwtesn7", "email": "", "avatarUrl": "" })
        );
        assert!(check_session(&decryptor, &credentials, NOW).is_empty());
    }

    #[test]
    fn prepare_rotates_revision_and_refuses_broken_session() {
        let decryptor = decryptor();
        let (prepared, repaired) = prepare_for_zcode(&decryptor, &session("zai"), NOW).unwrap();
        assert!(repaired.is_empty());
        let revision = prepared[SESSION_REVISION_KEY].as_str().unwrap();
        assert_ne!(revision, "old-revision");
        assert!(
            uuid::Uuid::parse_str(revision).is_ok(),
            "会话代号应是 uuid：{revision}"
        );

        let mut broken = session("zai");
        broken["oauth:zai:access_token"] =
            Value::String(seal_v2("os", &OTHER_KEY, "token").unwrap());
        let error = prepare_for_zcode(&decryptor, &broken, NOW)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("未做任何改动") && error.contains("oauth:zai:access_token"),
            "{error}"
        );
    }

    #[test]
    fn problem_messages_name_the_cause() {
        let problem = Problem::ExpiredToken {
            key: JWT_KEY.into(),
            expires_at_ms: NOW,
        };
        let text = problem.to_string();
        assert!(text.contains(JWT_KEY) && text.contains("过期"), "{text}");
    }

    #[test]
    fn inspect_session_health_classifies_valid_expiring_expired_and_invalid() {
        let decryptor = decryptor();
        // 1) valid (far future)
        let mut creds = session("zai");
        creds[JWT_KEY] = Value::String(jwt(Some(7 * 24 * 3600 * 1000)));
        let health = inspect_session_health(&decryptor, &creds, NOW, SOON_EXPIRY_WINDOW_MS);
        assert_eq!(health.status, "valid");
        assert!(health.expires_at.is_some());
        assert!(health.reason.is_none());

        // 2) expiring (within 24h)
        creds[JWT_KEY] = Value::String(jwt(Some(2 * 3600 * 1000)));
        let health = inspect_session_health(&decryptor, &creds, NOW, SOON_EXPIRY_WINDOW_MS);
        assert_eq!(health.status, "expiring");
        assert_eq!(health.expires_at, Some(NOW + 2 * 3600 * 1000));

        // 3) expired
        creds["oauth:zai:access_token"] = Value::String(jwt(Some(-60_000)));
        let health = inspect_session_health(&decryptor, &creds, NOW, SOON_EXPIRY_WINDOW_MS);
        assert_eq!(health.status, "expired");
        assert_eq!(health.expires_at, Some(NOW - 60_000));
        assert!(health.reason.as_deref().unwrap_or("").contains("过期"));

        // 4) invalid (missing active provider)
        let broken = serde_json::json!({ "other": "x" });
        let health = inspect_session_health(&decryptor, &broken, NOW, SOON_EXPIRY_WINDOW_MS);
        assert_eq!(health.status, "invalid");
        assert!(health.reason.is_some());
    }
}
