//! 额度查询：直连 ZCode billing 接口 + 客户端日志兑底。
//! 身份头与 token 候选顺序对齐 buddy quota.js（实证见 framework §1.2）。

use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::crypto::CredentialDecryptor;
use crate::error::{Result, ZsError};
use crate::fingerprint::token_candidates;
use crate::paths::read_json_file;

pub const BILLING_ORIGIN: &str = "https://zcode.z.ai";
pub const BILLING_CURRENT_URL: &str = "/api/v1/zcode-plan/billing/current";
pub const BILLING_BALANCE_URL: &str = "/api/v1/zcode-plan/billing/balance";
/// 客户端日志里 balance 负载的标记（兑底解析用）
pub const BALANCE_LOG_MARK: &str = "billing/balance 请求完成 {";
const RETRY_DELAYS_MS: [u64; 3] = [500, 1500, 4000];

// ---------------------------------------------------------------------------
// 数据模型（对外 JSON 与 buddy 快照兼容，camelCase）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct QuotaItem {
    pub name: String,
    pub entitlement_id: Option<String>,
    pub period: Option<String>,
    pub total: Option<f64>,
    pub used: Option<f64>,
    pub remaining: Option<f64>,
    pub percent_used: Option<f64>,
    pub expires_at: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PlanInfo {
    pub tier: Option<String>,
    pub plan_name: Option<String>,
    pub expires_at: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct QuotaInfo {
    pub total: Option<f64>,
    pub used: Option<f64>,
    pub remaining: Option<f64>,
    pub percent_used: Option<f64>,
    pub plan: Option<PlanInfo>,
    pub items: Vec<QuotaItem>,
    pub is_empty: bool,
    pub usage_source: Option<String>,
    pub usage_observed_at: Option<i64>,
}

// ---------------------------------------------------------------------------
// 归一化（纯函数，对齐 buddy normalize / unwrap / toNum / toMs / extractPlan）
// ---------------------------------------------------------------------------

fn unwrap_envelope(data: &Value) -> Value {
    let mut current = data.clone();
    for _ in 0..4 {
        if !current.is_object() {
            return current;
        }
        if let Some(next) = current.get("data") {
            current = next.clone();
            continue;
        }
        if let Some(next) = current.get("result") {
            current = next.clone();
            continue;
        }
        break;
    }
    current
}

fn to_num(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(n) => n.as_f64().filter(|v| v.is_finite()),
        Value::String(s) => {
            let cleaned = s.trim().replace(',', "");
            if cleaned.is_empty() {
                return None;
            }
            cleaned.parse::<f64>().ok().filter(|v| v.is_finite())
        }
        _ => None,
    }
}

fn to_ms(value: Option<&Value>) -> Option<i64> {
    let n = to_num(value)?;
    Some(if n < 1e12 { (n * 1000.0) as i64 } else { n as i64 })
}

fn parse_date_ms(value: Option<&str>) -> Option<i64> {
    let text = value?;
    // period_end 可能是 "YYYY-MM-DD HH:MM:SS" 或 ISO；尽力解析，失败返回 None
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S") {
        use chrono::TimeZone;
        let fixed = chrono::FixedOffset::east_opt(8 * 3600)?;
        return fixed.from_local_datetime(&dt).single().map(|d| d.timestamp_millis());
    }
    chrono::DateTime::parse_from_rfc3339(text).ok().map(|d| d.timestamp_millis())
}

fn extract_plan(current: &Value) -> Option<PlanInfo> {
    let plans = current.get("plans")?.as_array()?;
    let active: Vec<&Value> = plans
        .iter()
        .filter(|p| p.get("status").and_then(Value::as_str).unwrap_or("").eq_ignore_ascii_case("active"))
        .collect();
    if active.is_empty() {
        return None;
    }
    let matches_keyword = |p: &Value, keyword: &str| {
        let plan_id = p.get("plan_id").and_then(Value::as_str).unwrap_or("").to_lowercase();
        let name = p.get("name").and_then(Value::as_str).unwrap_or("").to_lowercase();
        plan_id.contains(keyword) || name.contains(keyword)
    };
    let tier = ["max", "pro", "lite", "start"]
        .iter()
        .find(|keyword| active.iter().any(|p| matches_keyword(p, keyword)))
        .map(|keyword| match *keyword {
            "start" => "Start Plan".to_string(),
            other => {
                let mut chars = other.chars();
                let head = chars.next().unwrap_or_default().to_ascii_uppercase();
                format!("{head}{}", chars.as_str())
            }
        });
    let mut expires: Vec<i64> = active
        .iter()
        .filter_map(|p| {
            to_ms(p.get("ends_at"))
                .or_else(|| to_ms(p.get("expires_at")))
                .or_else(|| parse_date_ms(p.get("period_end").and_then(Value::as_str)))
        })
        .collect();
    expires.sort_unstable();
    let plan_name = active
        .first()
        .and_then(|p| p.get("name").or_else(|| p.get("plan_id")).and_then(Value::as_str))
        .map(str::to_string);
    Some(PlanInfo {
        tier,
        plan_name,
        expires_at: expires.first().copied(),
    })
}

/// 把 current + balances 归一化为 QuotaInfo（逐行对齐 buddy quota.js normalize）。
pub fn normalize(current_raw: &Value, balances: Option<&Value>) -> QuotaInfo {
    let current = unwrap_envelope(current_raw);
    let mut period_map = std::collections::HashMap::new();
    if let Some(plans) = current.get("plans").and_then(Value::as_array) {
        for plan in plans {
            if let Some(entitlements) = plan.get("entitlements").and_then(Value::as_array) {
                for ent in entitlements {
                    if let Some(id) = ent.get("entitlement_id").and_then(Value::as_str) {
                        period_map.insert(id.to_string(), ent.get("period").and_then(Value::as_str).map(str::to_string));
                    }
                }
            }
        }
    }

    let mut items: Vec<QuotaItem> = balances
        .and_then(Value::as_array)
        .map(|balances| {
            balances
                .iter()
                .map(|b| {
                    let total = to_num(b.get("total_units")).or_else(|| to_num(b.get("grant_units")));
                    let used = to_num(b.get("used_units"));
                    let remaining = to_num(b.get("remaining_units")).or_else(|| to_num(b.get("available_units")));
                    let base_name = b
                        .get("show_name")
                        .or_else(|| b.get("name"))
                        .or_else(|| b.get("entitlement_id"))
                        .and_then(Value::as_str)
                        .unwrap_or("模型额度")
                        .to_string();
                    let entitlement_id = b.get("entitlement_id").and_then(Value::as_str).map(str::to_string);
                    QuotaItem {
                        name: base_name,
                        period: entitlement_id.as_deref().and_then(|id| period_map.get(id).cloned().flatten()),
                        entitlement_id,
                        total,
                        used,
                        remaining,
                        percent_used: match (total, used) {
                            (Some(t), Some(u)) if t > 0.0 => Some((u / t * 100.0).min(100.0)),
                            _ => None,
                        },
                        expires_at: to_ms(b.get("period_end"))
                            .or_else(|| to_ms(b.get("expires_at")))
                            .or_else(|| parse_date_ms(b.get("period_end").and_then(Value::as_str))),
                    }
                })
                .collect()
        })
        .unwrap_or_default();

    // 同名模型区分：一次性包 / 每日包重名时附加 entitlement 尾缀
    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for item in &mut items {
        let count = seen.entry(item.name.clone()).or_insert(0);
        *count += 1;
        if *count > 1 {
            if let Some(ent) = &item.entitlement_id {
                let tail: String = ent.chars().rev().take(4).collect::<Vec<_>>().into_iter().rev().collect();
                item.name = format!("{}·{}", item.name, tail);
            }
        }
    }

    // balance 不可用时，用 current 的 entitlements 展示发放量（无已用数据）
    if items.is_empty() {
        if let Some(plans) = current.get("plans").and_then(Value::as_array) {
            for plan in plans {
                if !plan.get("status").and_then(Value::as_str).unwrap_or("").eq_ignore_ascii_case("active") {
                    continue;
                }
                if let Some(entitlements) = plan.get("entitlements").and_then(Value::as_array) {
                    for ent in entitlements {
                        let name = ent
                            .get("show_name")
                            .or_else(|| ent.get("entitlement_id"))
                            .and_then(Value::as_str)
                            .unwrap_or("模型额度")
                            .to_string();
                        let grant = to_num(ent.get("grant_units"));
                        if let Some(existing) = items.iter_mut().find(|it| it.name == name) {
                            existing.total = Some(existing.total.unwrap_or(0.0).max(grant.unwrap_or(0.0)));
                        } else {
                            items.push(QuotaItem {
                                name,
                                total: grant,
                                used: None,
                                remaining: None,
                                percent_used: None,
                                expires_at: to_ms(plan.get("ends_at")),
                                ..Default::default()
                            });
                        }
                    }
                }
            }
        }
    }

    let sum = |pick: fn(&QuotaItem) -> Option<f64>| -> Option<f64> {
        let mut acc: Option<f64> = None;
        for item in &items {
            if let Some(v) = pick(item) {
                acc = Some(acc.unwrap_or(0.0) + v);
            }
        }
        acc
    };
    let total = sum(|it| it.total);
    let used = sum(|it| it.used);
    let remaining = sum(|it| it.remaining);
    let percent_used = match (total, used) {
        (Some(t), Some(u)) if t > 0.0 => Some((u / t * 100.0).min(100.0)),
        _ => None,
    };
    let is_empty = current.get("plans").and_then(Value::as_array).is_none_or(Vec::is_empty) && items.is_empty();
    QuotaInfo {
        total,
        used,
        remaining,
        percent_used,
        plan: extract_plan(&current),
        items,
        is_empty,
        usage_source: None,
        usage_observed_at: None,
    }
}

// ---------------------------------------------------------------------------
// 客户端身份头（服务端据此校验，缺 X-Device-Mid 时 balance 返回 400）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct BillingClient {
    http: reqwest::Client,
    pub app_version: String,
    pub device_mid: Option<String>,
    /// billing origin；测试指向本地 mock server
    origin: String,
}

/// 一次上游 HTTP 的完整结果（非 2xx 也照常返回，由调用方按业务语义处理）。
#[derive(Debug, Clone, Default)]
pub struct HttpOutcome {
    pub status: u16,
    /// JSON 解析成功时的 body；非 JSON 为 None（原文见 `raw`）
    pub body: Option<Value>,
    pub raw: String,
    /// 响应头（小写名）
    pub headers: Vec<(String, String)>,
}

impl HttpOutcome {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// 业务码；响应不是 JSON 或缺字段时为 -1
    pub fn code(&self) -> i64 {
        self.body
            .as_ref()
            .and_then(|body| body.get("code"))
            .and_then(Value::as_i64)
            .unwrap_or(-1)
    }

    /// 上游给的错误文案（msg/message/error），没有则空串
    pub fn message(&self) -> String {
        self.body
            .as_ref()
            .and_then(|body| {
                ["msg", "message", "error"]
                    .iter()
                    .find_map(|key| body.get(*key).and_then(Value::as_str))
            })
            .unwrap_or("")
            .to_string()
    }
}

impl BillingClient {
    pub fn new(app_version: &str, telemetry_state: Option<&Value>) -> Self {
        Self::with_origin(app_version, telemetry_state, BILLING_ORIGIN)
    }

    /// 版本取设置项（默认跟随已安装客户端），deviceMid 取 `~/.zcode/v2/telemetry-state.json`。
    pub fn from_settings(settings: &crate::settings::Settings, paths: &crate::paths::Paths) -> Self {
        Self::new(&settings.client_app_version, read_telemetry_state(paths).as_ref())
    }

    pub fn with_origin(app_version: &str, telemetry_state: Option<&Value>, origin: &str) -> Self {
        let device_mid = telemetry_state
            .and_then(|s| s.get("deviceMid"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        Self {
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(20))
                .build()
                .expect("reqwest client"),
            app_version: app_version.to_string(),
            device_mid,
            origin: origin.trim_end_matches('/').to_string(),
        }
    }

    /// 查询当前登录中的账号（不落库）。
    pub async fn query_current_state(
        &self,
        decryptor: &CredentialDecryptor,
        paths: &crate::paths::Paths,
    ) -> Result<QuotaInfo> {
        let credentials = read_json_file(&paths.credentials_file)
            .ok_or_else(|| ZsError::msg("读取登录态失败：credentials.json 不存在，请先登录 ZCode"))?;
        let config = read_json_file(&paths.config_file);
        self.query_state(decryptor, &credentials, config.as_ref(), Some(&paths.logs_dir))
            .await
    }

    /// 查询一份账号快照。
    pub async fn query_account(
        &self,
        decryptor: &CredentialDecryptor,
        account: &crate::store::Account,
        logs_dir: &Path,
    ) -> Result<QuotaInfo> {
        let credentials: Value = serde_json::from_str(&account.credentials)
            .map_err(|e| ZsError::msg(format!("快照 credentials 不是有效 JSON：{e}")))?;
        let config = account
            .config
            .as_deref()
            .and_then(|text| serde_json::from_str::<Value>(text).ok());
        self.query_state(decryptor, &credentials, config.as_ref(), Some(logs_dir))
            .await
    }

    fn client_headers(&self) -> reqwest::header::HeaderMap {
        self.client_headers_with(None)
    }

    /// 身份头。`mid` 用于覆盖账号级设备标识（活动/领取必须与账号绑定，
    /// 不能用当前登录态的设备号，否则同一设备上多账号会互相污染风控画像）。
    fn client_headers_with(&self, mid: Option<&str>) -> reqwest::header::HeaderMap {
        use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
        let mut headers = HeaderMap::new();
        let mut insert = |name: &'static str, value: String| {
            if let (Ok(name), Ok(value)) = (
                HeaderName::from_bytes(name.as_bytes()),
                HeaderValue::from_str(&value),
            ) {
                headers.insert(name, value);
            }
        };
        let arch = if cfg!(target_arch = "x86_64") { "x64" } else { "arm64" };
        let os_version = sysinfo::System::os_version().unwrap_or_else(|| "10.0.19045".into());
        insert("accept", "application/json, text/plain, */*".into());
        insert("http-referer", self.origin.clone());
        insert("user-agent", format!("ZCode/{}", self.app_version));
        insert("x-zcode-app-version", self.app_version.clone());
        insert("x-title", "Z Code@electron".into());
        insert("x-platform", format!("win32-{arch}"));
        insert("x-client-language", "zh-CN".into());
        // buddy 用 Intl 时区名；Rust 侧不引 chrono-tz，用常见值（服务端未严格校验）
        insert("x-client-timezone", "Asia/Shanghai".into());
        insert("x-os-category", "windows".into());
        insert("x-os-version", os_version);
        insert("x-request-id", uuid::Uuid::new_v4().to_string());
        let mid = mid.map(str::trim).filter(|m| !m.is_empty()).map(str::to_string);
        if let Some(mid) = mid.or_else(|| self.device_mid.clone()) {
            insert("x-device-mid", mid);
        }
        headers
    }

    /// 用指定的设备标识发请求（账号级 deviceMid）。
    pub fn with_device_mid(mut self, mid: Option<String>) -> Self {
        if let Some(mid) = mid.map(|m| m.trim().to_string()).filter(|m| !m.is_empty()) {
            self.device_mid = Some(mid);
        }
        self
    }

    /// 通用请求：任意方法 + 额外头 + 可选 body，返回完整结果（含响应头）。
    ///
    /// 领取链路需要读 `X-Aliyun-Captcha-Verify-Param` 响应头来判断
    /// 「401/403 是人机校验还是凭证失效」——这是 `fetch_json` 丢失信息的地方。
    pub async fn request_json(
        &self,
        method: &str,
        url: &str,
        token: Option<&str>,
        mid: Option<&str>,
        extra_headers: &[(&str, &str)],
        body: Option<&Value>,
    ) -> Result<HttpOutcome> {
        let mut request = match method.to_ascii_uppercase().as_str() {
            "GET" => self.http.get(url),
            "POST" => self.http.post(url),
            other => return Err(ZsError::msg(format!("不支持的请求方法：{other}"))),
        };
        let mut headers = self.client_headers_with(mid);
        for (name, value) in extra_headers {
            if let (Ok(name), Ok(value)) = (
                reqwest::header::HeaderName::from_bytes(name.as_bytes()),
                reqwest::header::HeaderValue::from_str(value),
            ) {
                headers.insert(name, value);
            }
        }
        request = request.headers(headers);
        if let Some(token) = token.map(str::trim).filter(|t| !t.is_empty()) {
            request = request.bearer_auth(token);
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request
            .send()
            .await
            .map_err(|e| ZsError::Network(e.to_string()))?;
        let status = response.status().as_u16();
        let headers = response
            .headers()
            .iter()
            .map(|(name, value)| {
                (
                    name.as_str().to_ascii_lowercase(),
                    value.to_str().unwrap_or_default().to_string(),
                )
            })
            .collect();
        let raw = response.text().await.unwrap_or_default();
        let body = serde_json::from_str::<Value>(&raw).ok();
        Ok(HttpOutcome { status, body, raw, headers })
    }

    async fn fetch_json(&self, url: &str, token: &str) -> Result<Value> {
        let mut last_error: Option<ZsError> = None;
        for (attempt, delay) in RETRY_DELAYS_MS
            .iter()
            .copied()
            .chain(std::iter::once(0))
            .enumerate()
        {
            let response = self
                .http
                .get(url)
                .headers(self.client_headers())
                .bearer_auth(token)
                .send()
                .await;
            let response = match response {
                Ok(r) => r,
                Err(e) => {
                    last_error = Some(ZsError::Network(e.to_string()));
                    if attempt < RETRY_DELAYS_MS.len() {
                        tokio::time::sleep(Duration::from_millis(delay)).await;
                        continue;
                    }
                    return Err(last_error.unwrap());
                }
            };
            let status = response.status().as_u16();
            let text = response.text().await.unwrap_or_default();
            let data: Value = serde_json::from_str(&text).unwrap_or(Value::String(text.clone()));

            if (200..300).contains(&status) {
                return Ok(data);
            }
            if status == 429 && attempt < RETRY_DELAYS_MS.len() {
                last_error = Some(ZsError::RateLimited);
                tokio::time::sleep(Duration::from_millis(delay)).await;
                continue;
            }
            if status == 401 || status == 403 {
                return Err(ZsError::TokenInvalid(status));
            }
            let message = data
                .as_object()
                .and_then(|o| {
                    o.get("message")
                        .or_else(|| o.get("msg"))
                        .or_else(|| o.get("error"))
                        .and_then(|m| m.as_str().map(str::to_string))
                })
                .unwrap_or_else(|| format!("HTTP {status}"));
            return Err(ZsError::Message(message));
        }
        Err(last_error.unwrap_or_else(|| ZsError::msg("请求失败")))
    }

    fn billing_url(&self, path: &str) -> String {
        format!("{}{path}?app_version={}", self.origin, self.app_version)
    }

    /// 拼绝对 URL（path 自带 query 时调用方自行拼接）。
    pub fn url_for(&self, path: &str) -> String {
        format!("{}{path}", self.origin)
    }

    /// 当前使用的客户端版本（活动接口要带 app_version）。
    pub fn app_version(&self) -> &str {
        &self.app_version
    }

    /// 只读 GET，返回 `(HTTP 状态码, JSON)`。
    ///
    /// 与 `fetch_json` 的区别：**非 2xx 不当错误**，交给调用方按语义处理——
    /// 活动未上线时 preview 返回 404 属正常空态，不应渲染成「刷新失败」。
    pub async fn get_json_allow_status(
        &self,
        url: &str,
        token: &str,
        mid: Option<&str>,
    ) -> Result<(u16, Option<Value>)> {
        let outcome = self.request_json("GET", url, Some(token), mid, &[], None).await?;
        Ok((outcome.status, outcome.body))
    }

    /// 查询一份登录态的额度：token 候选轮询 current，再取 balance；balance 失败走日志兑底。
    pub async fn query_state(
        &self,
        decryptor: &CredentialDecryptor,
        credentials: &Value,
        config: Option<&Value>,
        logs_dir: Option<&Path>,
    ) -> Result<QuotaInfo> {
        let tokens = token_candidates(decryptor, credentials, config);
        if tokens.is_empty() {
            return Err(ZsError::msg("该账号快照里没有可用的 token"));
        }

        let mut current_raw: Option<Value> = None;
        let mut working_token: Option<String> = None;
        let mut last_error: Option<ZsError> = None;
        let mut auth_fail = 0usize;
        for token in &tokens {
            match self.fetch_json(&self.billing_url(BILLING_CURRENT_URL), token).await {
                Ok(raw) => {
                    current_raw = Some(raw);
                    working_token = Some(token.clone());
                    break;
                }
                Err(e) => {
                    if matches!(e, ZsError::TokenInvalid(_)) {
                        auth_fail += 1;
                    }
                    last_error = Some(e);
                }
            }
        }
        if current_raw.is_none() && auth_fail == tokens.len() {
            // 服务端对新 token 有缓存延迟：等 1.5s 用首个 token 重试一次
            tokio::time::sleep(Duration::from_millis(1500)).await;
            match self.fetch_json(&self.billing_url(BILLING_CURRENT_URL), &tokens[0]).await {
                Ok(raw) => {
                    current_raw = Some(raw);
                    working_token = Some(tokens[0].clone());
                }
                Err(e) => {
                    last_error = Some(e);
                    if matches!(last_error, Some(ZsError::TokenInvalid(_))) {
                        return Err(ZsError::msg("该账号 Token 已过期，请重新登录后再抓取"));
                    }
                }
            }
        }
        let current_raw = current_raw.ok_or_else(|| {
            last_error.unwrap_or_else(|| ZsError::msg("额度查询失败"))
        })?;
        let token = working_token.expect("working token");

        // 已用量：balance 直连 → 客户端日志兑底
        let mut balances: Option<Value> = None;
        let mut usage_source: Option<String> = None;
        let mut usage_observed_at: Option<i64> = None;
        match self.fetch_json(&self.billing_url(BILLING_BALANCE_URL), &token).await {
            Ok(raw) => {
                balances = unwrap_envelope(&raw).get("balances").cloned();
                usage_source = Some("api".into());
            }
            Err(_) => {
                if let Some(dir) = logs_dir {
                    if let Some(found) = match_usage_from_logs(&unwrap_envelope(&current_raw), dir) {
                        balances = Some(found.balances);
                        usage_source = Some("client-log".into());
                        usage_observed_at = Some(found.observed_at);
                    }
                }
            }
        }

        let mut info = normalize(&current_raw, balances.as_ref());
        info.usage_source = usage_source;
        info.usage_observed_at = usage_observed_at;
        Ok(info)
    }
}

// ---------------------------------------------------------------------------
// 客户端日志兑底：解析最近日志里的 balance 负载（纯函数可测）
// ---------------------------------------------------------------------------

/// 从 text[start]（应为 '{'）按括号配对取出完整 JSON（字符串内的引号已考虑）。
pub fn extract_balanced_json(text: &str, start: usize) -> Option<&str> {
    let bytes = text.as_bytes();
    if bytes.get(start) != Some(&b'{') {
        return None;
    }
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let mut index = start;
    while index < bytes.len() {
        let ch = bytes[index];
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == b'\\' {
                escaped = true;
            } else if ch == b'"' {
                in_string = false;
            }
        } else {
            match ch {
                b'"' => in_string = true,
                b'{' => depth += 1,
                b'}' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Some(&text[start..=index]);
                    }
                }
                _ => {}
            }
        }
        index += 1;
    }
    None
}

/// 解析一份日志文本里的 balance 负载，返回 (时间戳毫秒, payload)（时间倒序）。
pub fn parse_log_balance_payloads(text: &str) -> Vec<(i64, Value)> {
    let mut entries = Vec::new();
    let mut search_from = text.len();
    while entries.len() < 10 {
        let idx = match text[..search_from].rfind(BALANCE_LOG_MARK) {
            Some(idx) => idx,
            None => break,
        };
        let payload_start = idx + BALANCE_LOG_MARK.len() - 1;
        if let Some(json) = extract_balanced_json(text, payload_start) {
            if let Ok(payload) = serde_json::from_str::<Value>(json) {
                if payload.get("balances").and_then(Value::as_array).is_some() {
                    // 行首时间戳 [YYYY-MM-DD HH:MM:SS（固定取前 19 个字符，兼容 .毫秒 后缀）
                    let line_start = text[..idx].rfind('\n').map(|p| p + 1).unwrap_or(0);
                    let time = text[line_start..idx]
                        .split_once('[')
                        .and_then(|(_, rest)| rest.get(..19))
                        .and_then(|ts| chrono::NaiveDateTime::parse_from_str(ts, "%Y-%m-%d %H:%M:%S").ok())
                        .and_then(|dt| {
                            use chrono::TimeZone;
                            let fixed = chrono::FixedOffset::east_opt(8 * 3600)?;
                            fixed.from_local_datetime(&dt).single().map(|d| d.timestamp_millis())
                        })
                        .unwrap_or(0);
                    entries.push((time, payload));
                }
            }
        }
        search_from = idx;
    }
    entries.sort_by_key(|a| std::cmp::Reverse(a.0));
    entries
}

/// 客户端日志文件名：YYYY-MM-DD.log
fn is_log_date_file(name: &str) -> bool {
    let bytes = name.as_bytes();
    let digits = |slice: &[u8]| slice.iter().all(u8::is_ascii_digit);
    bytes.len() == 14
        && name.ends_with(".log")
        && digits(&bytes[..4])
        && bytes[4] == b'-'
        && digits(&bytes[5..7])
        && bytes[7] == b'-'
        && digits(&bytes[8..10])
}

/// 读取日志目录最近两天日志的 balance 负载（mtime 倒序，取最新有数据的文件）。
pub fn read_log_balance_entries(logs_dir: &Path) -> Vec<(i64, Value)> {
    let mut files: Vec<(std::time::SystemTime, std::path::PathBuf)> = match std::fs::read_dir(logs_dir) {
        Ok(entries) => entries
            .flatten()
            .filter(|e| is_log_date_file(&e.file_name().to_string_lossy()))
            .filter_map(|e| {
                let meta = e.metadata().ok()?;
                Some((meta.modified().ok()?, e.path()))
            })
            .collect(),
        Err(_) => return Vec::new(),
    };
    files.sort_by_key(|a| std::cmp::Reverse(a.0));
    for (_, path) in files.iter().take(2) {
        if let Ok(text) = std::fs::read_to_string(path) {
            let entries = parse_log_balance_payloads(&text);
            if !entries.is_empty() {
                return entries;
            }
        }
    }
    Vec::new()
}

/// `~/.zcode/v2/telemetry-state.json`（deviceMid 来源）。
pub fn read_telemetry_state(paths: &crate::paths::Paths) -> Option<Value> {
    crate::paths::read_json_file(&paths.telemetry_state_file)
}

struct LogUsageMatch {
    balances: Value,
    #[allow(dead_code)]
    plans: Value,
    observed_at: i64,
}

/// 找出与 current 的 plans 匹配（user_plan_id 有交集）且最新的一份 balances。
fn match_usage_from_logs(current: &Value, logs_dir: &Path) -> Option<LogUsageMatch> {
    let plans = current.get("plans").and_then(Value::as_array)?;
    let my_plan_ids: std::collections::HashSet<&str> = plans
        .iter()
        .filter_map(|p| p.get("user_plan_id").and_then(Value::as_str))
        .collect();
    if my_plan_ids.is_empty() {
        return None;
    }
    for (time, payload) in read_log_balance_entries(logs_dir) {
        // 客户端日志顶层的 plans 被裁剪过，原始数据在 payload.payload.data.plans
        let nested = payload
            .get("payload")
            .and_then(|p| p.get("data"))
            .and_then(|d| d.get("plans"))
            .cloned()
            .unwrap_or(Value::Null);
        let payload_plan_ids: Vec<&str> = nested
            .as_array()
            .map(|arr| arr.iter().filter_map(|p| p.get("user_plan_id").and_then(Value::as_str)).collect())
            .unwrap_or_default();
        if payload_plan_ids.iter().any(|id| my_plan_ids.contains(*id)) {
            return Some(LogUsageMatch {
                balances: payload.get("balances").cloned().unwrap_or(Value::Null),
                plans: nested,
                observed_at: time,
            });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_full_payload() {
        let balance = serde_json::json!({
            "balances": [
                { "entitlement_id": "ent-a-1", "show_name": "GLM-5.4", "total_units": 3000000,
                  "used_units": 2700244, "remaining_units": 299756, "available_units": 299756,
                  "period_end": 1796399999 },
                { "entitlement_id": "ent-a-1", "show_name": "GLM-5.4", "total_units": 100,
                  "used_units": 10, "remaining_units": 90 },
            ],
            "payload": { "data": { "plans": [] } }
        });
        let current = serde_json::json!({
            "data": { "plans": [ { "status": "active", "plan_id": "zcode-v3-start-plan", "name": "ZCODE WEEKEND BUILD",
                "ends_at": 1796605200,
                "entitlements": [ { "entitlement_id": "ent-a-1", "period": "daily" } ] } ] }
        });
        let info = normalize(&current, Some(&balance["balances"]));
        assert_eq!(info.items.len(), 2);
        assert_eq!(info.items[0].name, "GLM-5.4");
        // 与 buddy 一致：同名第二项追加 entitlement_id 的末 4 个字符（"ent-a-1" → "-a-1"）
        assert_eq!(info.items[1].name, "GLM-5.4·-a-1");
        assert!(info.items[1].period.as_deref() == Some("daily"));
        assert_eq!(info.total, Some(3000100.0));
        assert_eq!(info.used, Some(2700254.0));
        assert!(info.percent_used.unwrap() > 89.0);
        assert_eq!(info.plan.as_ref().unwrap().tier.as_deref(), Some("Start Plan"));
        assert_eq!(info.plan.as_ref().unwrap().plan_name.as_deref(), Some("ZCODE WEEKEND BUILD"));
        assert!(!info.is_empty);
    }

    #[test]
    fn normalize_empty_state() {
        let info = normalize(&serde_json::json!({}), None);
        assert!(info.is_empty);
        assert!(info.items.is_empty());
    }

    #[test]
    fn normalize_falls_back_to_entitlement_grants() {
        let current = serde_json::json!({ "plans": [ { "status": "active", "ends_at": 1796605200,
            "entitlements": [ { "entitlement_id": "ent-x", "show_name": "GLM-5.4", "grant_units": 3000000 } ] } ] });
        let info = normalize(&current, None);
        assert_eq!(info.items.len(), 1);
        assert_eq!(info.items[0].total, Some(3000000.0));
        assert_eq!(info.items[0].used, None);
        assert!(info.used.is_none());
    }

    #[test]
    fn balanced_json_extract() {
        let text = r#"prefix {"balances":[1,2],"nested":{"a":"}x"}} suffix"#;
        let json = extract_balanced_json(text, text.find('{').unwrap()).unwrap();
        let parsed: Value = serde_json::from_str(json).unwrap();
        assert_eq!(parsed["nested"]["a"], "}x");
        assert!(extract_balanced_json(text, 0).is_none());
    }

    #[test]
    fn log_payload_parse() {
        let line = "[2026-12-04 19:42:10.123][INFO] zcode: billing/balance 请求完成 {\"balances\":[{\"show_name\":\"GLM-5.4\"}],\"payload\":{\"data\":{\"plans\":[{\"user_plan_id\":\"upl_1\"}]}}}\n";
        let entries = parse_log_balance_payloads(line);
        assert_eq!(entries.len(), 1);
        let (time, payload) = &entries[0];
        assert!(*time > 0);
        assert_eq!(payload["payload"]["data"]["plans"][0]["user_plan_id"], "upl_1");
    }
}
