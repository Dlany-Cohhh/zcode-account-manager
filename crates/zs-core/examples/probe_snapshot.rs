//! 无损校验：读取某个账号快照的 credentials，用 ZCode 主密钥逐字段解密并核对 user_id。
//! 不写任何文件、不启动/关闭 ZCode。
use zs_core::crypto::CredentialDecryptor;
use zs_core::paths::Paths;
use zs_core::store::Store;

fn main() {
    let id = std::env::args().nth(1).unwrap_or_else(|| "869cdf71".into());
    let paths = Paths::resolve();
    let store = Store::new(paths.clone());
    let account = match store.read_account(&id) {
        Some(a) => a,
        None => {
            println!("找不到账号快照：{id}");
            return;
        }
    };
    println!("账号：{} / {} / provider={} / source={}", account.id, account.name, account.provider, account.source);
    let decryptor = CredentialDecryptor::new(&paths.credentials_file);
    let value: serde_json::Value = serde_json::from_str(&account.credentials).expect("快照 credentials 不是 JSON");
    let mut fail = 0;
    let mut uid_seen = Vec::new();
    for (key, val) in value.as_object().expect("object") {
        let raw = val.as_str().unwrap_or_default();
        let shown = if key.starts_with("project-key-location") {
            key.rsplit("%22").next().unwrap_or(key).replace("%5D", "").to_string()
        } else {
            key.clone()
        };
        match decryptor.decrypt(raw) {
            Ok(plain) => {
                let kind = if plain.starts_with('{') {
                    let v: serde_json::Value = serde_json::from_str(&plain).unwrap_or_default();
                    if let Some(uid) = v.get("user_id").and_then(|x| x.as_str()) {
                        uid_seen.push(uid.to_string());
                    }
                    format!("json{{{}}}", v.as_object().map(|o| o.keys().cloned().collect::<Vec<_>>().join(",")).unwrap_or_default())
                } else if plain.split('.').count() == 3 {
                    use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
                    use base64::Engine;
                    let payload = plain.split('.').nth(1).unwrap_or_default();
                    let parsed: serde_json::Value = B64
                        .decode(payload)
                        .ok()
                        .and_then(|b| serde_json::from_slice(&b).ok())
                        .unwrap_or_default();
                    if let Some(uid) = parsed.get("user_id").and_then(|x| x.as_str()) {
                        uid_seen.push(uid.to_string());
                    }
                    format!("jwt{{{}}}", parsed.as_object().map(|o| o.keys().cloned().collect::<Vec<_>>().join(",")).unwrap_or_default())
                } else {
                    format!("text({})", plain.len())
                };
                println!("  OK   {shown} => {kind}");
            }
            Err(_) => {
                fail += 1;
                println!("  FAIL {shown} => 解密失败");
            }
        }
    }
    let all_same = uid_seen.windows(2).all(|w| w[0] == w[1]);
    println!(
        "user_id 一致性：{}（{} 处，样例 {}）",
        if all_same { "一致" } else { "不一致" },
        uid_seen.len(),
        uid_seen.first().cloned().unwrap_or_default()
    );
    println!("结论：{} 个字段解密失败", fail);
}
