//! 只读体检：逐个快照核对「ZCode 冷启动会不会接受这份登录态」。
//!
//! 复刻的是 ZCode host `restoreCachedSessionState` 的判定顺序：
//!   1. 每个会话键的密文必须是 ZCode 认得的信封（`enc:v2:<source>:<24hex 指纹>:<n>.<t>.<c>`）且能解开；
//!   2. `oauth:active_provider` 解出来必须是已知 provider；
//!   3. `oauth:<provider>:user_info` 必须能解析出资料；
//!   4. `zcodejwttoken` / `oauth:<provider>:access_token` 的 JWT 不能过期。
//!
//! 不写任何文件、不动 ZCode；**不输出任何明文值**——密文只报信封形状与长度，
//! JWT 只报 exp/iat 时间，JSON 只报字段名与类型。
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine as _;
use serde_json::Value;
use zs_core::crypto::CredentialDecryptor;
use zs_core::paths::Paths;
use zs_core::store::Store;

fn is_lower_hex24(text: &str) -> bool {
    text.len() == 24
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// 按 ZCode `decrypt()` 的拆分规则给密文归类。
fn envelope(value: &str) -> &'static str {
    if let Some(rest) = value.strip_prefix("enc:v2:") {
        let parts: Vec<&str> = rest.split(':').collect();
        return match parts.as_slice() {
            [source, fingerprint, _] if is_lower_hex24(fingerprint) => {
                let known = matches!(*source, "os" | "env");
                if known {
                    "v2-ok"
                } else {
                    "v2-未知source"
                }
            }
            [_, _] => "v2-缺指纹",
            _ => "v2-段数错误",
        };
    }
    if value.starts_with("enc:v1:") {
        "v1"
    } else if value.starts_with("enc:") {
        "enc:?（ZCode 判为损坏）"
    } else {
        "plain"
    }
}

fn jwt_times(token: &str) -> Option<(Option<i64>, Option<i64>)> {
    let payload = token.split('.').nth(1)?;
    let parsed: Value = serde_json::from_slice(&B64.decode(payload).ok()?).ok()?;
    Some((
        parsed.get("exp").and_then(Value::as_i64),
        parsed.get("iat").and_then(Value::as_i64),
    ))
}

fn fmt_time(seconds: Option<i64>) -> String {
    seconds
        .and_then(|s| chrono::DateTime::from_timestamp(s, 0))
        .map(|t| {
            t.with_timezone(&chrono::Local)
                .format("%m-%d %H:%M:%S")
                .to_string()
        })
        .unwrap_or_else(|| "-".into())
}

fn describe_plain(plain: &str) -> String {
    let trimmed = plain.trim();
    let Ok(json) = serde_json::from_str::<Value>(trimmed) else {
        return format!("text(len={})", plain.len());
    };
    match &json {
        Value::Object(fields) => {
            let shape = fields
                .iter()
                .map(|(key, value)| {
                    let kind = match value {
                        Value::String(s) => {
                            if s.is_empty() {
                                "str(空)"
                            } else {
                                "str"
                            }
                        }
                        Value::Null => "null",
                        other => match other {
                            Value::Bool(_) => "bool",
                            Value::Number(_) => "num",
                            _ => "nested",
                        },
                    };
                    format!("{key}:{kind}")
                })
                .collect::<Vec<_>>()
                .join(", ");
            format!("json{{{shape}}}")
        }
        Value::String(_) => "json-string".to_string(),
        _ => "json-other".to_string(),
    }
}

fn main() {
    let paths = Paths::resolve();
    let store = Store::new(paths.clone());
    let decryptor = CredentialDecryptor::new(&paths.credentials_file);
    let now_ms = zs_core::store::now_ms();
    let accounts = store.list_accounts(true).expect("读取快照目录失败");
    let only = std::env::args().nth(1);

    for account in accounts
        .iter()
        .filter(|a| only.as_deref().is_none_or(|id| a.id == id))
    {
        println!(
            "\n===== {} / {} / provider={} / source={} =====",
            account.id, account.name, account.provider, account.source
        );
        let Ok(credentials) = serde_json::from_str::<Value>(&account.credentials) else {
            println!("  credentials 不是 JSON");
            continue;
        };
        let Some(entries) = credentials.as_object() else {
            println!("  credentials 不是对象");
            continue;
        };
        for (key, raw) in entries {
            let Some(raw) = raw.as_str() else {
                println!("  {key} => 非字符串值");
                continue;
            };
            let shown = if key.starts_with("project-key-location") {
                "project-key-location[…]"
            } else {
                key
            };
            match decryptor.decrypt(raw) {
                Ok(plain) => {
                    let mut detail = describe_plain(&plain);
                    // 三段式再按 JWT 试读 exp/iat；不是 JWT（解不出载荷）就保持原描述
                    if plain.split('.').count() == 3 {
                        if let Some((exp, iat)) = jwt_times(&plain) {
                            let left = exp.map(|e| (e * 1000 - now_ms) / 60_000);
                            detail = format!(
                                "jwt(exp={} 剩{} iat={})",
                                fmt_time(exp),
                                left.map(|minutes| format!("{minutes}m"))
                                    .unwrap_or_else(|| "-".into()),
                                fmt_time(iat)
                            );
                        }
                    }
                    println!(
                        "  {:<22} len={:<5} OK   {shown} => {detail}",
                        envelope(raw),
                        raw.len()
                    );
                }
                Err(error) => println!(
                    "  {:<22} len={:<5} FAIL {shown} => {error}",
                    envelope(raw),
                    raw.len()
                ),
            }
        }

        // 预演：在内存里走一遍切换前的「修复 → 验收预检」，不写任何文件
        match zs_core::session::prepare_for_zcode(&decryptor, &credentials, now_ms) {
            Ok((prepared, repaired)) => {
                println!("  预检通过；写入前会修复 {} 个键", repaired.len());
                println!("  写入时的信封形状：{}", summarize_envelopes(&prepared));
            }
            Err(error) => println!("  预检拒绝：{error}"),
        }
    }
}

/// 一份登录态里各类信封的数量，如 `v2-ok×6`
fn summarize_envelopes(credentials: &serde_json::Value) -> String {
    let mut counts: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
    for value in credentials
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(_, v)| v.as_str())
    {
        *counts.entry(envelope(value)).or_default() += 1;
    }
    counts
        .into_iter()
        .map(|(kind, count)| format!("{kind}×{count}"))
        .collect::<Vec<_>>()
        .join(" ")
}
