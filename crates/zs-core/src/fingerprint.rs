//! 账号指纹：从登录态提取唯一标识（JWT payload.user_id 为最稳定标识）。
//! 口径对齐 buddy fingerprint.js，但 config.json 已在 4.1.2 移除，仅作旧快照兼容。

use base64::Engine as _;
use serde::Serialize;
use serde_json::Value;

use crate::crypto::CredentialDecryptor;

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Fingerprint {
    pub user_id: String,
    pub short_id: String,
    pub email: Option<String>,
    pub name: Option<String>,
    pub provider: String,
    pub label: String,
}

/// 解析 JWT payload（不验签，只读内容）。
pub fn decode_jwt(jwt: &str) -> Option<Value> {
    let parts: Vec<&str> = jwt.split('.').collect();
    if parts.len() < 2 {
        return None;
    }
    // base64url 容忍缺省 padding（Buffer.from(x,'base64url') 语义）
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(parts[1])
        .or_else(|_| base64::engine::general_purpose::STANDARD.decode(parts[1]))
        .ok()?;
    serde_json::from_slice(&decoded).ok()
}

fn str_field(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        value.get(*key).and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(str::to_string)
    })
}

/// 从一份登录态提取指纹（credentials/config 为原始 JSON 对象，快照与当前登录态均可）。
pub fn extract_from(
    decryptor: &CredentialDecryptor,
    credentials: &Value,
    config: Option<&Value>,
) -> Option<Fingerprint> {
    let obj = credentials.as_object()?;
    let active_provider = obj
        .get("oauth:active_provider")
        .and_then(|v| v.as_str())
        .and_then(|s| decryptor.decrypt_opt(s))
        .unwrap_or_else(|| "bigmodel".into());

    // 1) zcodejwttoken payload.user_id 是首选标识
    let mut user_id: Option<String> = None;
    if let Some(token) = obj.get("zcodejwttoken").and_then(Value::as_str) {
        if let Some(payload) = decryptor.decrypt_opt(token).as_deref().and_then(decode_jwt) {
            if let Some(id) = payload.get("user_id").filter(|v| !v.is_null()) {
                user_id = Some(match id {
                    Value::String(s) => s.clone(),
                    other => other.to_string().trim_matches('"').to_string(),
                });
            }
        }
    }

    // 2) 旧快照兜底：config.json 里启用 provider 的 apiKey JWT
    let mut provider_id: Option<String> = None;
    if let Some(config) = config.and_then(Value::as_object) {
        let providers = config.get("provider").and_then(Value::as_object);
        if let Some(providers) = providers {
            let mut candidates: Vec<(&String, &Value)> = providers
                .iter()
                .filter(|(_, p)| {
                    p.get("options")
                        .and_then(|o| o.get("apiKey"))
                        .and_then(Value::as_str)
                        .is_some_and(|k| k.len() > 30)
                })
                .collect();
            candidates.sort_by_key(|(_, p)| {
                u8::from(p.get("enabled").and_then(Value::as_bool).unwrap_or(false)) == 0
            });
            for (id, p) in candidates {
                let key = p["options"]["apiKey"].as_str().unwrap_or("");
                if let Some(payload) = decode_jwt(key) {
                    if let Some(id_value) = payload.get("user_id").filter(|v| !v.is_null()) {
                        if user_id.is_none() {
                            user_id = Some(match id_value {
                                Value::String(s) => s.clone(),
                                other => other.to_string().trim_matches('"').to_string(),
                            });
                        }
                        provider_id = Some(id.clone());
                        break;
                    }
                }
            }
        }
    }

    // 3) 展示信息：oauth:<provider>:user_info 的邮箱/昵称
    let user_info = obj
        .get(format!("oauth:{active_provider}:user_info").as_str())
        .and_then(Value::as_str)
        .and_then(|s| decryptor.decrypt_opt(s))
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .unwrap_or(Value::Null);
    let email = str_field(&user_info, &["email"]);
    let name = str_field(&user_info, &["name", "username", "displayName"]);

    let user_id = user_id?;
    let short_id: String = user_id.chars().take(8).collect();
    let label = email
        .clone()
        .or(name.clone())
        .unwrap_or_else(|| format!("账号-{short_id}"));
    Some(Fingerprint {
        user_id,
        short_id,
        email,
        name,
        provider: provider_id.unwrap_or(active_provider),
        label,
    })
}

/// 额度查询 token 候选（对齐 buddy quota.js tokenCandidates 顺序）：
/// zcodejwttoken → oauth:<active>:access_token → 旧快照 config providers 的 apiKey（原始值，非 enc:）。
pub fn token_candidates(
    decryptor: &CredentialDecryptor,
    credentials: &Value,
    config: Option<&Value>,
) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    let push = |value: Option<String>, tokens: &mut Vec<String>| {
        if let Some(plain) = value {
            let plain = plain.trim().to_string();
            if plain.len() > 20 && !tokens.contains(&plain) {
                tokens.push(plain);
            }
        }
    };
    if let Some(obj) = credentials.as_object() {
        let active_provider = obj
            .get("oauth:active_provider")
            .and_then(Value::as_str)
            .and_then(|s| decryptor.decrypt_opt(s))
            .unwrap_or_else(|| "bigmodel".into());
        push(
            obj.get("zcodejwttoken").and_then(Value::as_str).and_then(|s| decryptor.decrypt_opt(s)),
            &mut tokens,
        );
        push(
            obj.get(format!("oauth:{active_provider}:access_token").as_str())
                .and_then(Value::as_str)
                .and_then(|s| decryptor.decrypt_opt(s)),
            &mut tokens,
        );
    }
    if let Some(providers) = config.and_then(|c| c.get("provider")).and_then(Value::as_object) {
        for p in providers.values() {
            if let Some(key) = p.get("options").and_then(|o| o.get("apiKey")).and_then(Value::as_str) {
                if key.len() > 30 && !key.starts_with("enc:") {
                    push(Some(key.to_string()), &mut tokens);
                }
            }
        }
    }
    tokens
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
    use base64::Engine;

    fn fake_jwt(payload: &serde_json::Value) -> String {
        let header = B64.encode(br#"{"alg":"none"}"#);
        let body = B64.encode(payload.to_string());
        format!("{header}.{body}.sig")
    }

    fn dec() -> CredentialDecryptor {
        CredentialDecryptor::new(std::env::temp_dir().join("zs-test-credentials.json"))
    }

    #[test]
    fn decode_jwt_reads_payload() {
        let payload = serde_json::json!({ "user_id": 12345678901i64, "sub": "u" });
        let jwt = fake_jwt(&payload);
        let decoded = decode_jwt(&jwt).unwrap();
        assert_eq!(decoded["user_id"].as_i64(), Some(12345678901));
        assert!(decode_jwt("not-a-jwt").is_none());
    }

    #[test]
    fn extract_from_uses_zcode_jwt() {
        let payload = serde_json::json!({ "user_id": "87654321123456789" });
        let credentials = serde_json::json!({
            "zcodejwttoken": fake_jwt(&payload),
            "oauth:active_provider": "zai",
            "oauth:zai:user_info": serde_json::to_string(&serde_json::json!({
                "email": "dev@example.com", "name": "开发者"
            })).unwrap(),
        });
        let fp = extract_from(&dec(), &credentials, None).unwrap();
        assert_eq!(fp.user_id, "87654321123456789");
        assert_eq!(fp.short_id, "87654321");
        assert_eq!(fp.email.as_deref(), Some("dev@example.com"));
        assert_eq!(fp.label, "dev@example.com");
        assert_eq!(fp.provider, "zai");
    }

    #[test]
    fn extract_from_falls_back_to_config_jwt() {
        let payload = serde_json::json!({ "user_id": "1111111122222222" });
        let credentials = serde_json::json!({ "oauth:active_provider": "bigmodel" });
        let config = serde_json::json!({
            "provider": {
                "zai": { "enabled": false, "options": { "apiKey": fake_jwt(&payload) } },
                "bigmodel": { "enabled": true, "options": { "apiKey": fake_jwt(&payload) } },
            }
        });
        let fp = extract_from(&dec(), &credentials, Some(&config)).unwrap();
        assert_eq!(fp.short_id, "11111111");
        assert_eq!(fp.provider, "bigmodel");
        assert_eq!(fp.label, "账号-11111111");
    }

    #[test]
    fn extract_from_rejects_unknown_identity() {
        let credentials = serde_json::json!({ "oauth:active_provider": "zai" });
        assert!(extract_from(&dec(), &credentials, None).is_none());
    }

    #[test]
    fn token_candidates_order() {
        let payload = serde_json::json!({ "user_id": "u" });
        let credentials = serde_json::json!({
            "zcodejwttoken": fake_jwt(&payload),
            "oauth:zai:access_token": "access-token-value-0000000000000000",
            "oauth:active_provider": "zai",
        });
        let config = serde_json::json!({
            "provider": { "zai": { "enabled": true, "options": { "apiKey": "raw-api-key-value-0000000000000000" } } }
        });
        let tokens = token_candidates(&dec(), &credentials, Some(&config));
        assert_eq!(tokens.len(), 3);
        assert!(tokens[0].split('.').count() == 3);
        assert!(tokens[1].starts_with("access-token"));
        assert!(tokens[2].starts_with("raw-api-key"));
    }
}
