//! 一次性探针：打印本机 credentials.json 里每个键的**结构**（不打印任何令牌明文）。
//! 用途：为「从网关库导入账号」确认 user_info / access_token 的真实形状。
use zs_core::crypto::CredentialDecryptor;
use zs_core::paths::Paths;

fn jwt_keys(token: &str) -> Option<Vec<String>> {
    let payload = token.split('.').nth(1)?;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
    use base64::Engine;
    let bytes = B64.decode(payload).ok()?;
    let v: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    Some(v.as_object()?.keys().cloned().collect())
}

fn describe(plain: &str) -> String {
    if plain.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(plain) {
            if let Some(o) = v.as_object() {
                let parts: Vec<String> = o
                    .iter()
                    .map(|(k, val)| match val {
                        serde_json::Value::String(s) => format!("{k}:str({})", s.len()),
                        serde_json::Value::Number(n) => format!("{k}:num({n})"),
                        serde_json::Value::Bool(b) => format!("{k}:bool({b})"),
                        serde_json::Value::Null => format!("{k}:null"),
                        other => format!("{k}:{}", if other.is_array() { "array" } else { "object" }),
                    })
                    .collect();
                return format!("json{{ {} }}", parts.join(", "));
            }
        }
    }
    if let Some(keys) = jwt_keys(plain) {
        return format!("jwt{{ {} }}", keys.join(", "));
    }
    format!("text({})", plain.len())
}

fn main() {
    let paths = Paths::resolve();
    let decryptor = CredentialDecryptor::new(&paths.credentials_file);
    let text = std::fs::read_to_string(&paths.credentials_file).expect("credentials.json");
    let value: serde_json::Value = serde_json::from_str(&text).expect("json");
    for (key, val) in value.as_object().expect("object") {
        let raw = val.as_str().unwrap_or_default();
        match decryptor.decrypt_opt(raw) {
            Some(plain) => println!("{key}\n    => {}", describe(&plain)),
            None => println!("{key}\n    => DECRYPT FAILED"),
        }
    }
}
