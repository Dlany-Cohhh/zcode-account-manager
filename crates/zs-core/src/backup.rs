//! 备份：.zbak 加密备份导出（与 buddy exporter.js 逐字节兼容）+ zcode-buddy 旧数据一次性导入。
//!
//! .zbak = magic(20B `zcodebuddy-backup v1`) | salt(16) | iv(12) | authTag(16) | AES-256-GCM(JSON)
//! JSON = { exportedAt, accounts: [完整快照], daily: [{date,total,accounts,models}] }
//!
//! 应用只导出、不导入（2026-12-05 起按用户要求移除导入入口）；文件格式不变，
//! 解密实现留在 `crypto::zbak_import`（仅测试），用来保证导出的文件仍然是 buddy 认得的格式。

use std::path::Path;

use serde::Serialize;
use serde_json::Value;

use crate::crypto::zbak_export;
use crate::error::{Result, ZsError};
use crate::paths::read_json_file;
use crate::store::{now_ms, Account, Store};

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportSummary {
    pub imported: usize,
    pub skipped: usize,
    pub daily_added: usize,
}

/// 备份文件的默认文件名：账号名里的路径非法字符换成下划线，空名退回通用名。
pub fn backup_file_name(label: &str) -> String {
    let safe: String = label
        .trim()
        .chars()
        .map(|character| match character {
            '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            other => other,
        })
        .collect();
    if safe.is_empty() {
        "zcode-switch-backup.zbak".to_string()
    } else {
        format!("{safe}.zbak")
    }
}

/// 导出账号快照 + 最近 120 天每日消耗。`ids` 为空表示全部账号；返回写入的账号数。
///
/// 每日消耗是整库的聚合，按单个账号导出时同样整份带上（不含别的账号的登录态）。
pub fn export_backup(store: &Store, path: &Path, passphrase: &str, ids: Option<&[String]>) -> Result<usize> {
    let mut accounts = store.list_accounts(true)?;
    if let Some(ids) = ids.filter(|ids| !ids.is_empty()) {
        let missing: Vec<&str> = ids
            .iter()
            .map(String::as_str)
            .filter(|id| !accounts.iter().any(|account| account.id == *id))
            .collect();
        if !missing.is_empty() {
            return Err(ZsError::msg(format!("要导出的账号不存在：{}", missing.join("、"))));
        }
        accounts.retain(|account| ids.contains(&account.id));
    }
    if accounts.is_empty() {
        return Err(ZsError::msg("还没有任何账号快照可导出"));
    }
    let payload = serde_json::json!({
        "exportedAt": now_ms(),
        "accounts": accounts,
        "daily": store.read_daily_summary(120)?,
    });
    zbak_export(path, passphrase, &payload)?;
    Ok(accounts.len())
}

/// 一次性导入 zcode-buddy 数据（%APPDATA%\zcode-buddy）：accounts/*.json + daily.json。
pub fn import_buddy(store: &Store, buddy_data_dir: &Path) -> Result<ImportSummary> {
    let accounts_dir = buddy_data_dir.join("accounts");
    if !accounts_dir.is_dir() {
        return Err(ZsError::msg(format!(
            "未找到 zcode-buddy 数据目录：{}",
            accounts_dir.display()
        )));
    }
    let mut accounts: Vec<Value> = Vec::new();
    for entry in std::fs::read_dir(&accounts_dir)?.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        if let Some(account) = read_json_file(&path) {
            accounts.push(account);
        }
    }
    let mut summary = import_accounts(store, Some(&Value::Array(accounts)));

    // buddy 的 daily.json 是 {version, days:{date:{accounts,total}}}；转成列表后按「只补缺失日期」合并
    let daily = read_json_file(&buddy_data_dir.join("daily.json"));
    if let Some(days) = daily.as_ref().and_then(|d| d.get("days")).and_then(Value::as_object) {
        let list: Vec<Value> = days
            .iter()
            .map(|(date, day)| {
                serde_json::json!({ "date": date, "accounts": day.get("accounts"), "total": day.get("total") })
            })
            .collect();
        summary.daily_added = store.merge_daily_records(&Value::Array(list))?;
    }
    Ok(summary)
}

fn import_accounts(store: &Store, accounts: Option<&Value>) -> ImportSummary {
    let mut summary = ImportSummary::default();
    let empty: Vec<Value> = Vec::new();
    for raw in accounts.and_then(Value::as_array).unwrap_or(&empty) {
        match serde_json::from_value::<Account>(raw.clone()) {
            Ok(account) => match store.import_account(account) {
                Ok(true) => summary.imported += 1,
                Ok(false) => summary.skipped += 1,
                Err(error) => {
                    tracing::warn!("跳过无法导入的账号快照：{error}");
                    summary.skipped += 1;
                }
            },
            Err(error) => {
                tracing::warn!("跳过格式无效的账号快照：{error}");
                summary.skipped += 1;
            }
        }
    }
    summary
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::zbak_import;

    fn test_store() -> (Store, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut paths = crate::paths::Paths::resolve();
        paths.data_dir = dir.path().to_path_buf();
        (Store::new(paths), dir)
    }

    /// 不经过 capture，直接落一份合法快照（备份测试只关心导出内容）。
    fn seed_account(store: &Store, id: &str, name: &str) {
        let account = Account {
            id: id.into(),
            user_id: format!("{id}00000000"),
            name: name.into(),
            credentials: "{\"seed\":true}".into(),
            captured_at: 1,
            ..Default::default()
        };
        store.import_account(account).unwrap();
    }

    fn exported_ids(file: &Path) -> Vec<String> {
        let payload = zbak_import(file, "pass1234").unwrap();
        payload["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|account| account["id"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn backup_file_name_strips_path_characters() {
        assert_eq!(backup_file_name(" 工作/主号:a? "), "工作_主号_a_.zbak");
        assert_eq!(backup_file_name("   "), "zcode-switch-backup.zbak");
    }

    #[test]
    fn export_writes_every_account_and_the_daily_history() {
        let (store, _dir) = test_store();
        seed_account(&store, "aaaabbbb", "一号");
        seed_account(&store, "ccccdddd", "二号");
        store.record_daily_sample("aaaabbbb", Some(42.0), None);
        let file = tempfile::tempdir().unwrap().path().join("backup.zbak");

        assert_eq!(export_backup(&store, &file, "pass1234", None).unwrap(), 2);

        let mut ids = exported_ids(&file);
        ids.sort();
        assert_eq!(ids, vec!["aaaabbbb", "ccccdddd"]);
        let payload = zbak_import(&file, "pass1234").unwrap();
        assert_eq!(payload["daily"][0]["total"], 42.0);
        // buddy 的格式：错口令必须打不开
        assert!(zbak_import(&file, "wrong-pass").is_err());
    }

    #[test]
    fn export_can_be_limited_to_one_account() {
        let (store, _dir) = test_store();
        seed_account(&store, "aaaabbbb", "一号");
        seed_account(&store, "ccccdddd", "二号");
        let file = tempfile::tempdir().unwrap().path().join("one.zbak");

        assert_eq!(export_backup(&store, &file, "pass1234", Some(&["ccccdddd".to_string()])).unwrap(), 1);

        assert_eq!(exported_ids(&file), vec!["ccccdddd"]);
        // 空列表等于「全部」
        assert_eq!(export_backup(&store, &file, "pass1234", Some(&[])).unwrap(), 2);
    }

    #[test]
    fn export_refuses_unknown_accounts_and_empty_stores() {
        let (store, _dir) = test_store();
        let file = tempfile::tempdir().unwrap().path().join("refused.zbak");
        assert!(export_backup(&store, &file, "pass1234", None).is_err());
        assert!(!file.exists());

        seed_account(&store, "aaaabbbb", "一号");
        let error = export_backup(&store, &file, "pass1234", Some(&["nope".to_string()])).unwrap_err();
        assert!(error.to_string().contains("nope"));
        assert!(!file.exists());
        // 口令过短同样不落盘
        assert!(export_backup(&store, &file, "abc", None).is_err());
        assert!(!file.exists());
    }

    #[test]
    fn buddy_import_copies_snapshots_and_daily() {
        let buddy = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(buddy.path().join("accounts")).unwrap();
        // buddy 快照字段与本项目 Account 完全一致（camelCase）
        std::fs::write(
            buddy.path().join("accounts").join("11112222.json"),
            serde_json::to_string_pretty(&serde_json::json!({
                "id": "11112222", "userId": "111122229999", "name": "buddy一号", "email": "b@example.com",
                "provider": "zai", "capturedAt": 1000, "updatedAt": 2000, "source": "manual",
                "quota": { "total": 10, "used": 4, "remaining": 6, "percentUsed": 40, "items": [], "isEmpty": false },
                "credentials": "{\"buddy\":true}"
            })).unwrap(),
        )
        .unwrap();
        std::fs::write(
            buddy.path().join("daily.json"),
            serde_json::to_string(&serde_json::json!({
                "version": 1,
                "days": { "2026-11-20": { "accounts": { "11112222": { "total": 7.5, "models": { "GLM-5.4": 7.5 } } }, "total": 7.5 } }
            })).unwrap(),
        )
        .unwrap();

        let (store, _dir) = test_store();
        let summary = import_buddy(&store, buddy.path()).unwrap();
        assert_eq!(summary, ImportSummary { imported: 1, skipped: 0, daily_added: 1 });
        let account = store.read_account("11112222").unwrap();
        assert_eq!(account.name, "buddy一号");
        assert_eq!(account.quota.as_ref().unwrap().used, Some(4.0));
        assert_eq!(store.read_daily_used("2026-11-20", Some("11112222")), Some(7.5));

        // 目录不存在时给出可读错误
        assert!(import_buddy(&store, &buddy.path().join("nope")).is_err());
    }

    #[test]
    fn buddy_import_skips_ids_that_would_escape_the_store() {
        let buddy = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(buddy.path().join("accounts")).unwrap();
        std::fs::write(
            buddy.path().join("accounts").join("evil.json"),
            serde_json::json!({ "id": "../evil", "userId": "x", "name": "x", "credentials": "{}" }).to_string(),
        )
        .unwrap();

        let (store, dir) = test_store();
        let summary = import_buddy(&store, buddy.path()).unwrap();

        assert_eq!(summary, ImportSummary { imported: 0, skipped: 1, daily_added: 0 });
        assert!(store.list_accounts(false).unwrap().is_empty());
        assert!(!dir.path().join("evil").exists());
    }
}
