//! 账号快照存储：每个账号一个 JSON 文件（accounts/<shortId>.json）。
//! 字段与 buddy store.js 完全一致（camelCase），保证 .zbak / buddy 导入兼容。

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::crypto::CredentialDecryptor;
use crate::error::{Result, ZsError};
use crate::fingerprint::{extract_from, Fingerprint};
use crate::paths::{atomic_write, read_json_file, read_text_file, Paths};
use crate::quota::QuotaInfo;

/// 账号 id（fingerprint.shortId）允许字符集，写文件前强校验防目录穿越。
const ACCOUNT_ID_RE_OK: fn(&str) -> bool = |id: &str| {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
};

const DAILY_MAX_DAYS: usize = 120;
const HISTORY_MAX_POINTS: usize = 576;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HistoryPoint {
    pub t: i64,
    pub used: Option<f64>,
    pub total: Option<f64>,
    pub remaining: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Account {
    pub id: String,
    pub user_id: String,
    pub name: String,
    pub email: Option<String>,
    pub provider: String,
    pub captured_at: i64,
    pub updated_at: i64,
    pub last_used_at: Option<i64>,
    pub source: String,
    pub quota: Option<QuotaInfo>,
    pub quota_refreshed_at: Option<i64>,
    pub token_status: Option<String>,
    pub today_used: Option<f64>,
    pub today_used_at: Option<i64>,
    pub history: Vec<HistoryPoint>,
    /// 账号级设备标识（活动/领取/额度请求都用它，避免多账号共用一台设备的画像互相污染）。
    /// 旧快照没有该字段，读取时为 None，首次使用时惰性生成。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub virtual_device_mid: Option<String>,
    /// 运行时计算的登录态健康摘要（不落盘，随 list_accounts_with_health 实时计算）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_health: Option<crate::session::SessionHealth>,
    /// credentials.json 原文（快照 payload；列表视图不输出）
    #[serde(skip_serializing_if = "String::is_empty")]
    pub credentials: String,
    /// config.json 原文；ZCode 4.1.2 起该文件已不存在，仅旧快照有值
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config: Option<String>,
}

impl Account {
    pub fn meta_view(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DailySummaryDay {
    pub date: String,
    pub total: Option<f64>,
    pub accounts: Value,
    pub models: Value,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CredentialDiagnosis {
    /// credentials.json 是否存在且可解析
    pub exists: bool,
    /// 字符串字段总数
    pub total: usize,
    /// 成功解密的字段数
    pub decrypted: usize,
    /// 值前缀计数，如 {"enc:v2:os": 8}
    pub prefixes: std::collections::BTreeMap<String, usize>,
    /// credential-source 文件内容（os / env…）
    pub source: Option<String>,
    pub first_error: Option<String>,
}

/// 一条领取历史（仅套餐元数据，不含任何凭证）。时间单位毫秒。
pub struct ClaimRecord<'a> {
    pub account_id: &'a str,
    pub user_id: Option<&'a str>,
    pub plan_id: &'a str,
    pub plan_name: &'a str,
    pub starts_at: Option<i64>,
    pub ends_at: Option<i64>,
    /// 权益真实生效时刻（0 = 立即生效），**不是** starts_at
    pub effective_at: Option<i64>,
}

pub struct Store {
    paths: Paths,
    decryptor: CredentialDecryptor,
}

impl Store {
    pub fn new(paths: Paths) -> Self {
        let decryptor = CredentialDecryptor::new(paths.credentials_file.clone());
        Self { paths, decryptor }
    }

    pub fn paths(&self) -> &Paths {
        &self.paths
    }
    pub fn decryptor(&self) -> &CredentialDecryptor {
        &self.decryptor
    }

    fn ensure_store(&self) -> Result<()> {
        std::fs::create_dir_all(self.paths.store_dir())?;
        Ok(())
    }

    fn account_file(&self, id: &str) -> Result<PathBuf> {
        if !ACCOUNT_ID_RE_OK(id) {
            return Err(ZsError::msg(format!(
                "非法的账号标识：{}",
                truncate(id, 32)
            )));
        }
        Ok(self.paths.store_dir().join(format!("{id}.json")))
    }

    pub fn read_account(&self, id: &str) -> Option<Account> {
        let file = self.account_file(id).ok()?;
        let text = std::fs::read_to_string(file).ok()?;
        serde_json::from_str(&text).ok()
    }

    fn write_account(&self, account: &Account) -> Result<()> {
        self.ensure_store()?;
        let file = self.account_file(&account.id)?;
        let mut to_save = account.clone();
        to_save.session_health = None;
        atomic_write(&file, &serde_json::to_string_pretty(&to_save)?)
    }

    /// 整体写回一份快照。与 `import_account` 不同：不做「已存在则保留旧文件」的合并，
    /// 由调用方决定哪些字段保留——用于刷新**我们自己构造**的凭据（如网关重新导入）。
    pub fn save_account(&self, account: &Account) -> Result<()> {
        self.write_account(account)
    }

    /// 抓取当前登录态，保存/更新为一份账号快照。
    /// 同一账号（user_id 相同）重复 capture 更新原有快照，除非 overwrite=false。
    pub fn capture_current(
        &self,
        name: Option<&str>,
        overwrite: bool,
        source: Option<&str>,
    ) -> Result<(Account, bool)> {
        let credentials_text = read_text_file(&self.paths.credentials_file).ok_or_else(|| {
            ZsError::msg(format!(
                "读取登录态失败：{} 不存在，请先登录 ZCode",
                self.paths.credentials_file.display()
            ))
        })?;
        let config_text = read_text_file(&self.paths.config_file);

        let credentials: Value = serde_json::from_str(&credentials_text)
            .map_err(|e| ZsError::msg(format!("credentials.json 不是有效 JSON：{e}")))?;
        let config = config_text
            .as_deref()
            .and_then(|t| serde_json::from_str::<Value>(t).ok());
        let fp = extract_from(&self.decryptor, &credentials, config.as_ref())
            .ok_or_else(|| ZsError::msg("无法从登录态中识别账号身份（user_id）"))?;

        let existing = self.read_account(&fp.short_id);
        if !overwrite {
            if let Some(existing) = existing.as_ref() {
                return Err(ZsError::msg(format!(
                    "账号已存在：{}（{}）",
                    existing.name, existing.id
                )));
            }
        }
        let now = now_ms();
        let account = Account {
            id: fp.short_id.clone(),
            user_id: fp.user_id,
            name: name
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| existing.as_ref().map(|e| e.name.clone()))
                // 登录态里的显示名（如 "L Bing"）比 label（多数是邮箱）更像账号名；
                // 但部分账号上游会下发字面量 "None"/"null"，此时回退到邮箱或短 id
                .or_else(|| {
                    fp.name.clone().filter(|s| {
                        let t = s.trim();
                        !t.is_empty() && !t.eq_ignore_ascii_case("none") && !t.eq_ignore_ascii_case("null")
                    })
                })
                .unwrap_or(fp.label),
            email: fp.email,
            provider: fp.provider,
            captured_at: existing.as_ref().map(|e| e.captured_at).unwrap_or(now),
            updated_at: now,
            last_used_at: existing.as_ref().and_then(|e| e.last_used_at),
            source: source
                .map(str::to_string)
                .or_else(|| existing.as_ref().map(|e| e.source.clone()))
                .unwrap_or_else(|| "manual".into()),
            quota: existing.as_ref().and_then(|e| e.quota.clone()),
            quota_refreshed_at: existing.as_ref().and_then(|e| e.quota_refreshed_at),
            token_status: existing.as_ref().and_then(|e| e.token_status.clone()),
            today_used: existing.as_ref().and_then(|e| e.today_used),
            today_used_at: existing.as_ref().and_then(|e| e.today_used_at),
            history: existing
                .as_ref()
                .map(|e| e.history.clone())
                .unwrap_or_default(),
            virtual_device_mid: existing
                .as_ref()
                .and_then(|e| e.virtual_device_mid.clone())
                .or_else(|| self.live_device_mid_if_unused()),
            session_health: None,
            credentials: credentials_text,
            config: config_text,
        };
        self.write_account(&account)?;
        Ok((account, existing.is_some()))
    }

    /// 当前登录态的设备标识（`telemetry-state.json` 的 deviceMid），若尚未被别的账号占用。
    /// 首个快照沿用它，账号画像才与 ZCode 实际请求一致。
    fn live_device_mid_if_unused(&self) -> Option<String> {
        let live = read_json_file(&self.paths.telemetry_state_file)
            .and_then(|state| {
                state
                    .get("deviceMid")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .filter(|mid| !mid.trim().is_empty())?;
        let taken = self
            .list_accounts(true)
            .map(|accounts| {
                accounts
                    .iter()
                    .any(|account| account.virtual_device_mid.as_deref() == Some(live.as_str()))
            })
            .unwrap_or(false);
        (!taken).then_some(live)
    }

    /// 取（必要时生成）账号的设备标识。生成后落盘，保证后续请求稳定。
    pub fn ensure_device_mid(&self, id: &str) -> Result<String> {
        let Some(mut account) = self.read_account(id) else {
            return Err(ZsError::msg(format!("账号不存在：{id}")));
        };
        if let Some(mid) = account
            .virtual_device_mid
            .as_ref()
            .map(|mid| mid.trim())
            .filter(|mid| !mid.is_empty())
        {
            return Ok(mid.to_string());
        }
        let mid = uuid::Uuid::new_v4().to_string();
        account.virtual_device_mid = Some(mid.clone());
        account.updated_at = now_ms();
        self.write_account(&account)?;
        Ok(mid)
    }

    /// 切换/保存前把「当前登录但还没入库」的登录态存成快照——绝不丢号。
    ///
    /// 返回新快照（没有需要保留的登录态时为 None）；任何失败都只影响这一步，
    /// 由调用方决定是否阻断切换。
    pub fn preserve_live_login(&self) -> Result<Option<Account>> {
        if !self.paths.credentials_file.exists() {
            return Ok(None);
        }
        let Some(fingerprint) = self.current_fingerprint()? else {
            return Ok(None);
        };
        if self.read_account(&fingerprint.short_id).is_some() {
            return Ok(None);
        }
        let name = format!("自动保留 {}", chrono::Local::now().format("%m-%d %H:%M"));
        let (account, _) = self.capture_current(Some(&name), true, Some("auto"))?;
        Ok(Some(account))
    }

    /// 切换前把「ZCode 运行期间刷新过的登录态」回写进对应快照。
    ///
    /// 不做的后果：ZCode 在跑的时候 token 会被刷新，快照里还是旧的；
    /// 切走再切回来就带回一份过期登录态（表现为切完立刻掉登录）。
    pub fn sync_live_back(&self) -> Result<Option<String>> {
        let Some(credentials) = read_text_file(&self.paths.credentials_file) else {
            return Ok(None);
        };
        let Some(fingerprint) = self.current_fingerprint()? else {
            return Ok(None);
        };
        let Some(mut account) = self.read_account(&fingerprint.short_id) else {
            return Ok(None);
        };
        let config = read_text_file(&self.paths.config_file);
        if account.credentials == credentials && account.config == config {
            return Ok(None);
        }
        account.credentials = credentials;
        account.config = config;
        account.updated_at = now_ms();
        self.write_account(&account)?;
        Ok(Some(account.id))
    }

    /// 领取历史文件（与 accounts/ 同级，单独一个文件，便于排查）。
    pub fn claim_history_file(&self) -> PathBuf {
        self.paths.store_dir().join("claim-history.json")
    }

    /// 领取成功后追加一条历史（仅套餐元数据，不含凭证）。失败静默（best-effort）。
    ///
    /// `user_id` 必须一起落：退出重登会换 accountId，只按 accountId 查会让已领取记录凭空消失。
    pub fn record_claim_history(&self, record: ClaimRecord<'_>) {
        let file = self.claim_history_file();
        let mut items: Vec<Value> = read_json_file(&file)
            .and_then(|value| value.as_array().cloned())
            .unwrap_or_default();
        items.push(serde_json::json!({
            "accountId": record.account_id,
            "userId": record.user_id,
            "planId": record.plan_id,
            "planName": record.plan_name,
            "claimedAt": now_ms(),
            "startsAt": record.starts_at,
            "endsAt": record.ends_at,
            "effectiveAt": record.effective_at,
        }));
        if items.len() > 200 {
            let drop = items.len() - 200;
            items.drain(0..drop);
        }
        let _ = atomic_write(&file, &serde_json::to_string(&items).unwrap_or_default());
    }

    /// 读取某账号的领取历史：`accountId` 命中**或** `userId` 命中（重登后 accountId 会变）。
    pub fn claim_history_for(&self, account_id: &str, user_id: Option<&str>) -> Vec<Value> {
        let items: Vec<Value> = read_json_file(&self.claim_history_file())
            .and_then(|value| value.as_array().cloned())
            .unwrap_or_default();
        let user_id = user_id.map(str::trim).filter(|id| !id.is_empty());
        items
            .into_iter()
            .filter(|item| {
                if item.get("accountId").and_then(Value::as_str) == Some(account_id) {
                    return true;
                }
                match (item.get("userId").and_then(Value::as_str), user_id) {
                    (Some(saved), Some(current)) => !saved.is_empty() && saved == current,
                    _ => false,
                }
            })
            .collect()
    }

    /// 已经领取过的「账号:套餐」键集合，供自动领取去重（同一活动不重复发起）。
    pub fn claimed_plan_keys(&self) -> std::collections::HashSet<String> {
        let items: Vec<Value> = read_json_file(&self.claim_history_file())
            .and_then(|value| value.as_array().cloned())
            .unwrap_or_default();
        items
            .into_iter()
            .filter_map(|item| {
                let account = item.get("accountId").and_then(Value::as_str)?;
                let plan = item.get("planId").and_then(Value::as_str)?;
                Some(format!("{account}:{plan}"))
            })
            .collect()
    }

    /// 后台探测的节奏状态（上次探测时间 / 当日次数 / 静默期）。坏文件按「从没探过」处理。
    pub fn read_probe_state(&self) -> crate::activity::ProbeState {
        read_json_file(&self.paths.store_dir().join("probe-state.json"))
            .and_then(|value| serde_json::from_value(value).ok())
            .unwrap_or_default()
    }

    /// 写回探测节奏状态（原子写；失败只影响重启后的节奏，不阻断流程）。
    pub fn write_probe_state(&self, state: &crate::activity::ProbeState) {
        if let Ok(text) = serde_json::to_string_pretty(state) {
            let _ = atomic_write(&self.paths.store_dir().join("probe-state.json"), &text);
        }
    }

    /// 列出所有快照。排序：名称中数字小的在前，无数字按名称排最后。
    pub fn list_accounts(&self, with_payload: bool) -> Result<Vec<Account>> {
        self.ensure_store()?;
        let mut accounts = Vec::new();
        for entry in std::fs::read_dir(self.paths.store_dir())?.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Some(stem) = path.file_stem() else {
                continue;
            };
            let id = stem.to_string_lossy().to_string();
            // accounts/ 目录下还放着 probe-state.json / claim-history.json 等状态文件，不能当账号快照读
            if id == "probe-state" || id == "claim-history" {
                continue;
            }
            if let Some(account) = self.read_account(&id) {
                if !account.id.trim().is_empty() {
                    accounts.push(account);
                }
            }
        }
        accounts.sort_by(|a, b| {
            let num = |account: &Account| first_number(&account.name);
            match (num(a), num(b)) {
                (Some(na), Some(nb)) if na != nb => na.cmp(&nb),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                _ => a
                    .name
                    .cmp(&b.name)
                    .then_with(|| a.captured_at.cmp(&b.captured_at)),
            }
        });
        if with_payload {
            Ok(accounts)
        } else {
            Ok(accounts
                .into_iter()
                .map(|mut a| {
                    a.credentials = String::new();
                    a.config = None;
                    a
                })
                .collect())
        }
    }

    /// 评估单个快照的登录态健康状态（本地解密 + JWT 过期判定，零网络请求）。
    pub fn inspect_account_health(&self, account: &Account, now_ms: i64) -> crate::session::SessionHealth {
        let Ok(creds) = serde_json::from_str::<Value>(&account.credentials) else {
            return crate::session::SessionHealth {
                status: "invalid".into(),
                expires_at: None,
                reason: Some("快照 credentials 不是有效 JSON".into()),
            };
        };
        crate::session::inspect_session_health(
            &self.decryptor,
            &creds,
            now_ms,
            crate::session::SOON_EXPIRY_WINDOW_MS,
        )
    }

    /// 列出所有快照并附带实时计算的 `session_health`（不含 credentials/config 原文）。
    pub fn list_accounts_with_health(&self, now_ms: i64) -> Result<Vec<Account>> {
        let accounts = self.list_accounts(true)?;
        Ok(accounts
            .into_iter()
            .map(|mut a| {
                a.session_health = Some(self.inspect_account_health(&a, now_ms));
                a.credentials = String::new();
                a.config = None;
                a
            })
            .collect())
    }

    /// 按 id / 完整 user_id / id 前缀（唯一）/ 名称精确 / 名称包含（唯一）查找。
    pub fn find_account(&self, query: &str) -> Option<Account> {
        let all = self.list_accounts(true).ok()?;
        if all.is_empty() {
            return None;
        }
        if let Some(hit) = all.iter().find(|a| a.id == query) {
            return Some(hit.clone());
        }
        // 用户常从 JWT/日志里粘贴完整 user_id
        if let Some(hit) = all.iter().find(|a| a.user_id == query) {
            return Some(hit.clone());
        }
        let prefix_hits: Vec<&Account> = all.iter().filter(|a| a.id.starts_with(query)).collect();
        if prefix_hits.len() == 1 {
            return Some(prefix_hits[0].clone());
        }
        if let Some(hit) = all.iter().find(|a| a.name == query) {
            return Some(hit.clone());
        }
        let name_hits: Vec<&Account> = all.iter().filter(|a| a.name.contains(query)).collect();
        if name_hits.len() == 1 {
            return Some(name_hits[0].clone());
        }
        None
    }

    pub fn rename_account(&self, id: &str, name: &str) -> Result<Account> {
        let mut account = self
            .read_account(id)
            .ok_or_else(|| ZsError::msg(format!("账号不存在：{id}")))?;
        account.name = name.trim().to_string();
        account.updated_at = now_ms();
        self.write_account(&account)?;
        Ok(account)
    }

    pub fn delete_account(&self, id: &str) -> Result<()> {
        let file = self.account_file(id)?;
        if !file.exists() {
            return Err(ZsError::msg(format!("账号不存在：{id}")));
        }
        std::fs::remove_file(file)?;
        Ok(())
    }

    /// 导入一份快照：id 已存在则保留本地命名/使用记录，仅补充缺失的额度与历史（返回 false）；
    /// 否则写入（返回 true）。来自外部备份的 id 会拼进文件路径，必须先校验。
    pub fn import_account(&self, mut account: Account) -> Result<bool> {
        if !ACCOUNT_ID_RE_OK(&account.id) || account.credentials.trim().is_empty() {
            return Err(ZsError::msg(format!(
                "非法的账号快照（id 或 credentials 无效）：{}",
                truncate(&account.id, 32)
            )));
        }
        if let Some(mut existing) = self.read_account(&account.id) {
            if existing.quota.is_none() {
                existing.quota = account.quota.take();
            }
            if existing.history.is_empty() {
                existing.history = std::mem::take(&mut account.history);
            }
            existing.updated_at = now_ms();
            self.write_account(&existing)?;
            return Ok(false);
        }
        self.ensure_store()?;
        self.write_account(&account)?;
        Ok(true)
    }

    /// 当前登录态的账号指纹；解密失败时返回 Err（区别于「未登录」的 Ok(None)）。
    pub fn current_fingerprint(&self) -> Result<Option<Fingerprint>> {
        let Some(credentials) = read_json_file(&self.paths.credentials_file) else {
            return Ok(None);
        };
        let config = read_json_file(&self.paths.config_file);
        Ok(extract_from(&self.decryptor, &credentials, config.as_ref()))
    }

    /// 诊断当前登录态的凭据可解密性（只输出计数与错误，不输出任何明文）。
    pub fn diagnose_credentials(&self) -> CredentialDiagnosis {
        let mut diagnosis = CredentialDiagnosis {
            source: read_text_file(&self.paths.zcode_v2_dir.join("credential-source"))
                .map(|text| text.trim().to_string())
                .filter(|text| !text.is_empty()),
            ..Default::default()
        };
        let Some(credentials) = read_json_file(&self.paths.credentials_file) else {
            return diagnosis;
        };
        diagnosis.exists = true;
        let Some(entries) = credentials.as_object() else {
            return diagnosis;
        };
        for value in entries.values().filter_map(Value::as_str) {
            diagnosis.total += 1;
            let prefix = ["enc:v2:os:", "enc:v2:env:", "enc:v1:"]
                .iter()
                .find(|prefix| value.starts_with(**prefix))
                .map(|prefix| prefix.trim_end_matches(':').to_string())
                .unwrap_or_else(|| "plain".to_string());
            *diagnosis.prefixes.entry(prefix).or_insert(0) += 1;
            match self.decryptor.decrypt(value) {
                Ok(_) => diagnosis.decrypted += 1,
                Err(error) if diagnosis.first_error.is_none() => {
                    diagnosis.first_error = Some(error.to_string());
                }
                Err(_) => {}
            }
        }
        diagnosis
    }

    /// 更新快照的额度缓存并追加历史；同时记录当日消耗到 daily.json。
    pub fn save_quota(&self, id: &str, quota: QuotaInfo, token_status: Option<&str>) -> Result<()> {
        let mut account = match self.read_account(id) {
            Some(a) => a,
            None => return Ok(()),
        };
        account.quota = Some(quota.clone());
        account.quota_refreshed_at = Some(now_ms());
        if let Some(status) = token_status {
            account.token_status = Some(status.to_string());
        }
        if quota.used.is_some() {
            let now = now_ms();
            let point = HistoryPoint {
                t: now,
                used: quota.used,
                total: quota.total,
                remaining: quota.remaining,
            };
            let replace_last = account
                .history
                .last()
                .is_some_and(|last| now - last.t < 60_000);
            if replace_last {
                account.history.pop();
            }
            account.history.push(point);
            if account.history.len() > HISTORY_MAX_POINTS {
                account
                    .history
                    .drain(..account.history.len() - HISTORY_MAX_POINTS);
            }
        }

        // 当日消耗：各活跃额度的 used 之和（每日续期，used 随续期清零）
        let mut today_used: Option<f64> = None;
        let mut models: std::collections::BTreeMap<String, f64> = std::collections::BTreeMap::new();
        for item in &quota.items {
            let Some(used) = item.used else { continue };
            let used = used.max(0.0);
            today_used = Some(today_used.unwrap_or(0.0) + used);
            if !item.name.is_empty() {
                *models.entry(item.name.clone()).or_insert(0.0) += used;
            }
        }
        account.today_used = today_used;
        account.today_used_at = Some(now_ms());
        if let Some(total) = today_used {
            self.record_daily_sample(id, Some(total), Some(&models));
        }
        self.write_account(&account)?;
        Ok(())
    }

    pub fn mark_token_expired(&self, id: &str) -> Result<()> {
        if let Some(mut account) = self.read_account(id) {
            account.token_status = Some("expired".into());
            self.write_account(&account)?;
        }
        Ok(())
    }

    pub fn touch(&self, id: &str) -> Result<()> {
        if let Some(mut account) = self.read_account(id) {
            account.last_used_at = Some(now_ms());
            self.write_account(&account)?;
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // daily.json 每日聚合（与 buddy 同构）
    // -----------------------------------------------------------------------

    fn read_daily_raw(&self) -> Value {
        read_json_file(&self.paths.daily_file())
            .filter(|d| d.get("days").and_then(Value::as_object).is_some())
            .unwrap_or_else(|| serde_json::json!({ "version": 1, "days": {} }))
    }

    fn write_daily(&self, data: &Value) -> Result<()> {
        atomic_write(
            &self.paths.daily_file(),
            &serde_json::to_string_pretty(data)?,
        )
    }

    fn prune_daily(&self, data: &mut Value) {
        let Some(days) = data.get_mut("days").and_then(Value::as_object_mut) else {
            return;
        };
        let mut keys: Vec<String> = days.keys().cloned().collect();
        keys.sort();
        let excess = keys.len().saturating_sub(DAILY_MAX_DAYS);
        for key in keys.into_iter().take(excess) {
            days.remove(&key);
        }
    }

    pub fn record_daily_sample(
        &self,
        account_id: &str,
        today_used: Option<f64>,
        models: Option<&std::collections::BTreeMap<String, f64>>,
    ) -> bool {
        let Some(today_used) = today_used else {
            return false;
        };
        if account_id.is_empty() {
            return false;
        }
        let mut data = self.read_daily_raw();
        let key = local_date_key(now_ms());
        let obj = data.as_object_mut().expect("daily root");
        let days = obj
            .entry("days")
            .or_insert_with(|| Value::Object(Default::default()));
        let day = days
            .as_object_mut()
            .expect("days object")
            .entry(key.clone())
            .or_insert_with(|| serde_json::json!({ "accounts": {} }));
        let day_obj = day.as_object_mut().expect("day object");
        let accounts = day_obj
            .entry("accounts")
            .or_insert_with(|| Value::Object(Default::default()));
        let mut entry = serde_json::json!({ "total": today_used.max(0.0) });
        if let Some(models) = models.filter(|m| !m.is_empty()) {
            let map: serde_json::Map<String, Value> = models
                .iter()
                .map(|(name, used)| (name.clone(), serde_json::json!(used.max(0.0))))
                .collect();
            entry
                .as_object_mut()
                .expect("entry object")
                .insert("models".into(), Value::Object(map));
        }
        accounts
            .as_object_mut()
            .expect("accounts object")
            .insert(account_id.to_string(), entry);
        // 重算 day.total（兼容旧版纯数字账号值）
        let total: f64 = accounts
            .as_object()
            .expect("accounts")
            .values()
            .map(|v| {
                if v.is_object() {
                    v.get("total").and_then(Value::as_f64).unwrap_or(0.0)
                } else {
                    v.as_f64().unwrap_or(0.0)
                }
            })
            .sum();
        day_obj.insert("total".into(), serde_json::json!(total));
        obj.insert("updatedAt".into(), serde_json::json!(now_ms()));
        self.prune_daily(&mut data);
        self.write_daily(&data).is_ok()
    }

    /// 最近 N 天每日消耗（日期升序）。缺采样的日期不会出现在结果里。
    pub fn read_daily_summary(&self, days: usize) -> Result<Vec<DailySummaryDay>> {
        let data = self.read_daily_raw();
        let Some(days_obj) = data.get("days").and_then(Value::as_object) else {
            return Ok(Vec::new());
        };
        let mut keys: Vec<&String> = days_obj.keys().collect();
        keys.sort();
        let keys: Vec<&String> = keys.into_iter().rev().take(days.max(1)).collect();
        let mut summary = Vec::new();
        for key in keys.into_iter().rev() {
            let day = &days_obj[key];
            let mut total = 0.0;
            let mut accounts = serde_json::Map::new();
            let mut models: std::collections::BTreeMap<String, f64> =
                std::collections::BTreeMap::new();
            if let Some(day_accounts) = day.get("accounts").and_then(Value::as_object) {
                for (id, value) in day_accounts {
                    let (entry_total, entry_models) = normalize_account_entry(value);
                    let Some(entry_total) = entry_total else {
                        continue;
                    };
                    total += entry_total;
                    let mut account_entry = serde_json::json!({ "total": entry_total });
                    if !entry_models.is_empty() {
                        account_entry
                            .as_object_mut()
                            .expect("account entry object")
                            .insert("models".into(), Value::Object(entry_models.clone()));
                    }
                    accounts.insert(id.clone(), account_entry);
                    for (name, used) in &entry_models {
                        if let Some(used) = used.as_f64() {
                            *models.entry(name.clone()).or_insert(0.0) += used;
                        }
                    }
                }
            }
            let day_total = if accounts.is_empty() {
                day.get("total").and_then(Value::as_f64)
            } else {
                Some(total)
            };
            summary.push(DailySummaryDay {
                date: key.clone(),
                total: day_total,
                accounts: Value::Object(accounts),
                models: Value::Object(
                    models
                        .into_iter()
                        .map(|(name, used)| (name, serde_json::json!(used)))
                        .collect(),
                ),
            });
        }
        Ok(summary)
    }

    pub fn read_daily_used(&self, date_key: &str, account_id: Option<&str>) -> Option<f64> {
        let data = self.read_daily_raw();
        let day = data.get("days")?.get(date_key)?;
        match account_id {
            None => day.get("total").and_then(Value::as_f64),
            Some(id) => {
                let value = day.get("accounts")?.get(id)?;
                if value.is_object() {
                    value.get("total").and_then(Value::as_f64)
                } else {
                    value.as_f64()
                }
            }
        }
    }

    /// 合并补录每日消耗（备份导入用）：只填本地缺失日期，返回补入天数。
    pub fn merge_daily_records(&self, days: &Value) -> Result<usize> {
        let Some(day_list) = days.as_array() else {
            return Ok(0);
        };
        let mut data = self.read_daily_raw();
        let mut added = 0usize;
        for day in day_list {
            let Some(date) = day.get("date").and_then(Value::as_str) else {
                continue;
            };
            if !is_date_key(date) || data["days"].get(date).is_some() {
                continue;
            }
            let mut accounts = serde_json::Map::new();
            if let Some(day_accounts) = day.get("accounts").and_then(Value::as_object) {
                for (id, value) in day_accounts {
                    let (total, models) = normalize_account_entry(value);
                    let Some(total) = total else { continue };
                    let mut entry = serde_json::json!({ "total": total });
                    if !models.is_empty() {
                        entry
                            .as_object_mut()
                            .expect("entry object")
                            .insert("models".into(), Value::Object(models.clone()));
                    }
                    accounts.insert(id.clone(), entry);
                }
            }
            if accounts.is_empty() {
                continue;
            }
            let total: f64 = accounts
                .values()
                .filter_map(|v| v.get("total").and_then(Value::as_f64))
                .sum();
            data["days"].as_object_mut().expect("days object").insert(
                date.to_string(),
                serde_json::json!({ "accounts": accounts, "total": total }),
            );
            added += 1;
        }
        if added == 0 {
            return Ok(0);
        }
        self.prune_daily(&mut data);
        self.write_daily(&data)?;
        Ok(added)
    }
}

/// (total, models)
fn normalize_account_entry(value: &Value) -> (Option<f64>, serde_json::Map<String, Value>) {
    if value.is_object() {
        let total = value.get("total").and_then(Value::as_f64);
        let models = value
            .get("models")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        (total, models)
    } else {
        (value.as_f64(), Default::default())
    }
}

fn first_number(name: &str) -> Option<u64> {
    let bytes = name.as_bytes();
    let mut start: Option<usize> = None;
    for (index, byte) in bytes.iter().enumerate() {
        if byte.is_ascii_digit() {
            if start.is_none() {
                start = Some(index);
            }
        } else if let Some(s) = start {
            return name[s..index].parse().ok();
        }
    }
    start.and_then(|s| name[s..].parse().ok())
}

fn is_date_key(text: &str) -> bool {
    text.len() == 10
        && text.as_bytes()[4] == b'-'
        && text.as_bytes()[7] == b'-'
        && text
            .bytes()
            .enumerate()
            .all(|(i, b)| (i == 4 || i == 7) || b.is_ascii_digit())
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// 本地时区 YYYY-MM-DD（「今日/昨日」语义跟随本机时钟）。
pub fn local_date_key(ts_ms: i64) -> String {
    use chrono::TimeZone;
    chrono::Local
        .timestamp_millis_opt(ts_ms)
        .single()
        .map(|dt| dt.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

/// 本地时区的小时（0–23），活动探测按时段排节奏用。
pub fn local_hour(ts_ms: i64) -> u32 {
    use chrono::{TimeZone, Timelike};
    chrono::Local
        .timestamp_millis_opt(ts_ms)
        .single()
        .map(|dt| dt.hour())
        .unwrap_or(0)
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        text.chars().take(max).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::QuotaItem;
    use base64::Engine as _;

    fn test_store() -> (Store, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut paths = Paths::resolve();
        paths.data_dir = dir.path().to_path_buf();
        paths.credentials_file = dir.path().join("fake-credentials.json");
        paths.config_file = dir.path().join("fake-config.json");
        paths.telemetry_state_file = dir.path().join("fake-telemetry-state.json");
        std::fs::write(&paths.credentials_file, "{}").unwrap();
        (Store::new(paths), dir)
    }

    fn capture_fixture(store: &Store, credentials: &Value, name: Option<&str>) -> Account {
        std::fs::write(
            store.paths().credentials_file.clone(),
            serde_json::to_string(credentials).unwrap(),
        )
        .unwrap();
        store.capture_current(name, true, None).unwrap().0
    }

    fn credentials_fixture(user_id: &str) -> Value {
        serde_json::json!({
            "zcodejwttoken": format!("h.{}.s", base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(serde_json::json!({ "user_id": user_id }).to_string())),
            "oauth:active_provider": "zai",
            "oauth:zai:user_info": serde_json::to_string(
                &serde_json::json!({ "email": format!("{user_id}@example.com"), "name": "测试" })
            ).unwrap(),
        })
    }

    #[test]
    fn capture_and_list_and_find() {
        let (store, _dir) = test_store();
        let account = capture_fixture(
            &store,
            &credentials_fixture("1112223334445566"),
            Some("工作主号"),
        );
        assert_eq!(account.id, "11122233");
        assert_eq!(account.name, "工作主号");

        let listed = store.list_accounts(false).unwrap();
        assert_eq!(listed.len(), 1);
        assert!(listed[0].credentials.is_empty()); // 列表不带 payload

        assert!(store.find_account("1112223334445566").is_some());
        assert!(store.find_account("1112").is_some()); // 前缀
        assert!(store.find_account("工作主号").is_some()); // 精确名
        assert!(store.find_account("不存在").is_none());
    }

    #[test]
    fn capture_prefers_profile_name_over_email() {
        let (store, _dir) = test_store();
        // 不指定名字时，昵称（user_info.name）应当优先于 label（label 会退化成邮箱）
        let account = capture_fixture(&store, &credentials_fixture("1112223334445566"), None);
        assert_eq!(account.name, "测试");
        assert_eq!(
            account.email.as_deref(),
            Some("1112223334445566@example.com")
        );
    }

    #[test]
    fn capture_updates_existing() {
        let (store, _dir) = test_store();
        capture_fixture(
            &store,
            &credentials_fixture("1112223334445566"),
            Some("一号"),
        );
        let (account, updated) = store.capture_current(None, true, Some("login")).unwrap();
        assert!(updated);
        assert_eq!(account.name, "一号");
        assert_eq!(account.source, "login");
        assert!(store.capture_current(None, false, None).is_err()); // 不允许覆盖
    }

    #[test]
    fn save_quota_updates_history_and_daily() {
        let (store, dir) = test_store();
        let account = capture_fixture(&store, &credentials_fixture("1112223334445566"), None);
        let quota = QuotaInfo {
            total: Some(100.0),
            used: Some(40.0),
            remaining: Some(60.0),
            percent_used: Some(40.0),
            items: vec![
                QuotaItem {
                    name: "GLM-5.4".into(),
                    used: Some(30.0),
                    ..Default::default()
                },
                QuotaItem {
                    name: "GLM-5.4-Flash".into(),
                    used: Some(10.0),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        store.save_quota(&account.id, quota.clone(), None).unwrap();
        let updated = store.read_account(&account.id).unwrap();
        assert_eq!(updated.history.len(), 1);
        assert_eq!(updated.today_used, Some(40.0));

        let today = local_date_key(now_ms());
        assert_eq!(store.read_daily_used(&today, Some(&account.id)), Some(40.0));
        assert_eq!(store.read_daily_used(&today, None), Some(40.0));
        let summary = store.read_daily_summary(14).unwrap();
        assert_eq!(summary.len(), 1);
        assert_eq!(summary[0].date, today);
        assert_eq!(summary[0].total, Some(40.0));
        let models = summary[0].models.as_object().unwrap();
        assert_eq!(models["GLM-5.4"], serde_json::json!(30.0));
        assert!(dir.path().join("daily.json").exists());
    }

    #[test]
    fn merge_daily_fills_missing_dates_only() {
        let (store, _dir) = test_store();
        let account = capture_fixture(&store, &credentials_fixture("1112223334445566"), None);
        store.record_daily_sample(&account.id, Some(10.0), None);
        let today = local_date_key(now_ms());
        let imported = serde_json::json!({
            "days": [
                { "date": "2026-11-01", "accounts": { "old1": { "total": 5.0 } } },
                { "date": today, "accounts": { "old1": { "total": 999.0 } } },
                { "date": "bad-date!", "accounts": {} },
            ]
        });
        let added = store.merge_daily_records(&imported["days"]).unwrap();
        assert_eq!(added, 1); // 今天不覆盖，坏日期跳过
        assert_eq!(store.read_daily_used("2026-11-01", Some("old1")), Some(5.0));
        assert_eq!(store.read_daily_used(&today, Some("old1")), None);
    }

    #[test]
    fn account_id_validation_blocks_traversal() {
        let (store, _dir) = test_store();
        assert!(store.account_file("../evil").is_err());
        assert!(store.account_file("a/b").is_err());
        assert!(store.account_file("ab-XY_09").is_ok());
    }

    #[test]
    fn list_sorts_numbered_names_first() {
        let (store, _dir) = test_store();
        for (user_id, name) in [
            ("2222333344445566", "02号"),
            ("1111222233334444", "01号"),
            ("3333444455556666", "备用"),
        ] {
            capture_fixture(&store, &credentials_fixture(user_id), Some(name));
        }
        let names: Vec<String> = store
            .list_accounts(false)
            .unwrap()
            .into_iter()
            .map(|a| a.name)
            .collect();
        assert_eq!(names, vec!["01号", "02号", "备用"]);
    }

    #[test]
    fn claim_history_matches_account_or_user_id() {
        let (store, _dir) = test_store();
        store.record_claim_history(ClaimRecord {
            account_id: "acc-1",
            user_id: Some("user-1"),
            plan_id: "plan-a",
            plan_name: "活动包",
            starts_at: Some(1),
            ends_at: Some(2),
            effective_at: Some(3),
        });
        assert_eq!(store.claim_history_for("acc-1", None).len(), 1);
        // 重登换 accountId 后，只能靠 userId 找回
        assert_eq!(store.claim_history_for("acc-2", Some("user-1")).len(), 1);
        // 别人的账号不能被 userId 误命中
        assert!(store.claim_history_for("acc-3", Some("user-9")).is_empty());
        // 缺 userId 的老记录只按 accountId 匹配
        store.record_claim_history(ClaimRecord {
            account_id: "legacy-id",
            user_id: None,
            plan_id: "plan-old",
            plan_name: "旧包",
            starts_at: None,
            ends_at: None,
            effective_at: None,
        });
        assert_eq!(store.claim_history_for("legacy-id", None).len(), 1);
        assert!(store.claim_history_for("another-id", Some("user-1")).len() == 1);
    }

    #[test]
    fn device_mid_is_stable_per_account() {
        let (store, _dir) = test_store();
        let first = capture_fixture(&store, &credentials_fixture("1112223334445566"), None);
        let second = capture_fixture(&store, &credentials_fixture("9998887776665555"), None);
        let mid_a = store.ensure_device_mid(&first.id).unwrap();
        let mid_b = store.ensure_device_mid(&second.id).unwrap();
        assert_ne!(mid_a, mid_b, "不同账号必须有不同的设备标识");
        assert_eq!(
            mid_a,
            store.ensure_device_mid(&first.id).unwrap(),
            "同一账号要稳定"
        );
    }

    #[test]
    fn preserve_live_login_only_when_unknown() {
        let (store, _dir) = test_store();
        capture_fixture(
            &store,
            &credentials_fixture("1112223334445566"),
            Some("已入库"),
        );
        // 已入库的登录态不该重复保留
        assert!(store.preserve_live_login().unwrap().is_none());
        // 换成一个未入库的登录态 → 自动保留
        std::fs::write(
            store.paths().credentials_file.clone(),
            serde_json::to_string(&credentials_fixture("7777666655554444")).unwrap(),
        )
        .unwrap();
        let preserved = store.preserve_live_login().unwrap().expect("应自动保留");
        assert!(preserved.name.starts_with("自动保留"));
        assert!(
            store.preserve_live_login().unwrap().is_none(),
            "保留过就不该重复"
        );
        assert_eq!(store.list_accounts(false).unwrap().len(), 2);
    }

    /// 领取过的键集合与探测节奏：自动领取据此去重，探测节奏重启后接着算。
    #[test]
    fn claimed_plan_keys_and_probe_state_round_trip() {
        let (store, _dir) = test_store();
        store.record_claim_history(ClaimRecord {
            account_id: "aaaabbbb",
            user_id: Some("u1"),
            plan_id: "plan-1",
            plan_name: "活动一",
            starts_at: None,
            ends_at: None,
            effective_at: Some(0),
        });
        assert!(store.claimed_plan_keys().contains("aaaabbbb:plan-1"));

        let mut probe = crate::activity::ProbeState {
            day: "2026-12-05".into(),
            ..Default::default()
        };
        probe.note_probe("aaaabbbb", 1_000);
        probe.quiet_until("aaaabbbb", 9_000);
        store.write_probe_state(&probe);
        assert_eq!(store.read_probe_state(), probe);

        // 坏文件按「从没探过」处理
        std::fs::write(
            store.paths().store_dir().join("probe-state.json"),
            "not json",
        )
        .unwrap();
        assert_eq!(
            store.read_probe_state(),
            crate::activity::ProbeState::default()
        );
    }

    /// ZCode 运行时刷新的 token 必须回写进它自己的快照，否则"切走再切回"带回的是过期登录态。
    #[test]
    fn sync_live_back_refreshes_matching_snapshot() {
        let (store, _dir) = test_store();
        let account = capture_fixture(&store, &credentials_fixture("2222333344445555"), Some("甲"));
        assert!(
            store.sync_live_back().unwrap().is_none(),
            "内容一致时不该写盘"
        );

        // 模拟 ZCode 刷新 token：同一账号（user_id 不变），token 变了
        let mut refreshed = credentials_fixture("2222333344445555");
        refreshed["zcodejwttoken"] = serde_json::json!(format!(
            "h.{}.s",
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(serde_json::json!({ "user_id": "2222333344445555", "iat": 2 }).to_string())
        ));
        std::fs::write(
            store.paths().credentials_file.clone(),
            serde_json::to_string(&refreshed).unwrap(),
        )
        .unwrap();

        let synced = store.sync_live_back().unwrap();
        assert_eq!(synced.as_deref(), Some(account.id.as_str()));
        let after = store.read_account(&account.id).unwrap();
        assert_eq!(
            after.credentials,
            serde_json::to_string(&refreshed).unwrap()
        );
        // 名称等用户改动不能被冲掉
        assert_eq!(after.name, "甲");
    }
}
