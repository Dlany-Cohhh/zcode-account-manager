//! 活动领取：可领套餐发现 → 阿里云人机验证 → `billing/claim` → 领取历史。
//!
//! 语义与 wjsqqj/zcode-switch 的 `claim-plans` 契约对齐（见 PROGRESS 第十四章）：
//!
//! - 可领套餐有**两条通道**：`billing/preview`（常规）与 `marketing/touch`（活动弹窗）。
//!   只查 preview 会让营销活动永远不可见，必须合并；marketing 失败静默降级。
//! - `starts_at` 只是**活动开始**，永远不能当「生效时间」；真实生效时刻取
//!   `entitlements[].effective_at` 的最小值（秒 → 毫秒），`0` = 立即生效。
//! - preview 404 = 活动今天没上线，属正常空态，不是错误。
//! - 领取必须带 `X-Aliyun-Captcha-Verify-Param`，否则上游返回 3007；
//!   3007 **不自动换码重试**（换码连打只会加剧风控），由用户重新发起。
//! - HTTP 401/403 带验证码挑战特征时是「人机校验」而非凭证失效，不能按登录过期处理。

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::crypto::CredentialDecryptor;
use crate::error::{Result, ZsError};
use crate::fingerprint::token_candidates;
use crate::quota::{BillingClient, HttpOutcome};

pub const PREVIEW_PATH: &str = "/api/v1/zcode-plan/billing/preview";
pub const CURRENT_PATH: &str = "/api/v1/zcode-plan/billing/current";
pub const SUBMIT_PATH: &str = "/api/v1/zcode-plan/billing/claim";
pub const MARKETING_PATH: &str = "/api/v1/marketing/touch?seq=0";
pub const CLIENT_CONFIGS_PATH: &str = "/api/v1/client/configs";

/// 非 claim 业务码的保留语义码：HTTP 401/403 携带验证码挑战特征。
pub const CLAIM_ERR_CHALLENGE: i64 = -2;
const CAPTCHA_CONFIG_TTL: Duration = Duration::from_secs(600);

// ---------------------------------------------------------------------------
// 数据模型
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaimGrant {
    pub name: String,
    pub units: f64,
    /// one_time | daily | weekly | monthly
    pub period: String,
}

/// marketing/touch 上的活动元数据（preview 通道没有，只有 plan 本身）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaimCampaign {
    pub campaign_id: String,
    /// banner | popup | 空
    pub position: String,
    pub title: String,
    pub body: String,
    pub starts_at: Option<i64>,
    pub ends_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaimablePlan {
    pub plan_id: String,
    pub name: String,
    pub description: String,
    pub priority: i64,
    pub grants: Vec<ClaimGrant>,
    /// 权益真实生效时间（毫秒）；`0` = 立即生效；`None` = 上游没下发（显示「领取后确认」）
    pub effective_at: Option<i64>,
    /// 活动元数据（仅 marketing 通道携带）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub campaign: Option<ClaimCampaign>,
}

impl ClaimablePlan {
    /// 给人看的额度摘要，如「GLM-5.4 · 300万 Token（每日）」。
    pub fn grant_lines(&self) -> Vec<String> {
        self.grants
            .iter()
            .map(|grant| {
                let period = match grant.period.as_str() {
                    "daily" => "每日",
                    "weekly" => "每周",
                    "monthly" => "每月",
                    _ => "一次性",
                };
                format!(
                    "{} · {} Token（{period}）",
                    grant.name,
                    fmt_units(grant.units)
                )
            })
            .collect()
    }
}

/// 已生效/待生效套餐（billing/current）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivePlan {
    pub user_plan_id: String,
    pub plan_id: String,
    pub name: String,
    pub status: String,
    pub starts_at: Option<i64>,
    pub ends_at: Option<i64>,
    pub effective_at: Option<i64>,
    pub grants: Vec<ClaimGrant>,
}

/// 一次刷新的通道诊断：区分「服务端明确返回空」与「我们没拿到」。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaimDiag {
    pub preview_empty: bool,
    pub marketing_empty: bool,
    /// preview 通道本身的错误（marketing 兜底成功时仍然记录）
    pub preview_error: Option<String>,
    pub preview_status: Option<u16>,
    pub marketing_status: Option<u16>,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone)]
pub struct ClaimError {
    pub code: i64,
    pub message: String,
    /// 1005（名额用完/已结束）时上游给出结束时间（毫秒），前端可用于「X 后可再试」
    pub next_at: Option<i64>,
}

impl ClaimError {
    /// 3007：验证码校验失败（参数缺失/过期/已用）。
    pub fn is_captcha_rejected(&self) -> bool {
        self.code == 3007
    }

    /// 1001~1005：终态失败（套餐不存在/活动结束/已领取/不符条件/名额用完），不应重试。
    pub fn is_terminal(&self) -> bool {
        (1001..=1005).contains(&self.code)
    }

    /// HTTP 401/403 但携带验证码挑战特征：风控人机校验，不是凭证失效。
    pub fn is_challenge(&self) -> bool {
        self.code == CLAIM_ERR_CHALLENGE
    }
}

impl From<String> for ClaimError {
    fn from(message: String) -> Self {
        Self {
            code: -1,
            message,
            next_at: None,
        }
    }
}

impl From<ZsError> for ClaimError {
    fn from(error: ZsError) -> Self {
        Self {
            code: -1,
            message: error.to_string(),
            next_at: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptchaConfig {
    pub enabled: bool,
    pub region: String,
    pub prefix: String,
    pub scene_id: String,
}

impl Default for CaptchaConfig {
    fn default() -> Self {
        // 来源：client/configs 长期观测值（zcode2api 与 plan-claim 一致）
        Self {
            enabled: true,
            region: "cn".into(),
            prefix: "no8xfe".into(),
            scene_id: "11xygtvd".into(),
        }
    }
}

// ---------------------------------------------------------------------------
// token / 平台
// ---------------------------------------------------------------------------

fn platform() -> String {
    let arch = if cfg!(target_arch = "x86_64") {
        "x64"
    } else {
        "arm64"
    };
    format!("win32-{arch}")
}

fn first_token(
    decryptor: &CredentialDecryptor,
    credentials: &Value,
    config: Option<&Value>,
) -> Result<String> {
    token_candidates(decryptor, credentials, config)
        .into_iter()
        .next()
        .ok_or_else(|| ZsError::msg("该账号没有可用于查询活动的 token，请重新登录"))
}

fn with_query(path: &str, client: &BillingClient) -> String {
    format!(
        "{}?app_version={}&platform={}",
        path,
        client.app_version(),
        platform()
    )
}

// ---------------------------------------------------------------------------
// 可领套餐：preview + marketing/touch
// ---------------------------------------------------------------------------

/// 查询指定登录态的可领套餐（仅 preview 通道）。404 视为「今天没上线」返回空。
pub async fn preview_plans(
    client: &BillingClient,
    decryptor: &CredentialDecryptor,
    credentials: &Value,
    config: Option<&Value>,
    mid: Option<&str>,
) -> Result<Vec<ClaimablePlan>> {
    let tokens = token_candidates(decryptor, credentials, config);
    if tokens.is_empty() {
        return Err(ZsError::msg("该账号没有可用于查询活动的 token，请重新登录"));
    }
    let url = client.url_for(&with_query(PREVIEW_PATH, client));
    let mut last_error: Option<ZsError> = None;
    for token in &tokens {
        match client.get_json_allow_status(&url, token, mid).await {
            Ok((404, _)) => return Ok(Vec::new()),
            Ok((status, Some(body))) if (200..300).contains(&status) => {
                let code = body.get("code").and_then(Value::as_i64).unwrap_or(-1);
                if code != 0 {
                    last_error = Some(ZsError::msg(format!("活动接口返回业务码 {code}")));
                    continue;
                }
                return Ok(parse_plans(&body));
            }
            Ok((status, _)) => {
                last_error = Some(ZsError::msg(format!("活动查询失败：HTTP {status}")));
            }
            Err(e) => last_error = Some(e),
        }
    }
    Err(last_error.unwrap_or_else(|| ZsError::msg("活动查询失败")))
}

/// 诊断探针：返回首个可用 token 的 `(HTTP 状态, 原始 JSON)`，**不含 token**。
///
/// 用来区分三种「没有活动」：真的没上线（404）、鉴权失效（401/403）、
/// 路径或参数不对（4xx/5xx 且非 404）。`preview_plans` 把 404 当空态，
/// 只有探针能看清到底是哪一种。
pub async fn preview_probe(
    client: &BillingClient,
    decryptor: &CredentialDecryptor,
    credentials: &Value,
    config: Option<&Value>,
    mid: Option<&str>,
) -> Result<(u16, Option<Value>)> {
    let token = first_token(decryptor, credentials, config)?;
    let url = client.url_for(&with_query(PREVIEW_PATH, client));
    client.get_json_allow_status(&url, &token, mid).await
}

/// 统一入口：preview（错误上抛，marketing 兜底成功时降级为成功）+ marketing（静默）。
pub async fn collect_claimable(
    client: &BillingClient,
    decryptor: &CredentialDecryptor,
    credentials: &Value,
    config: Option<&Value>,
    mid: Option<&str>,
) -> Result<(Vec<ClaimablePlan>, ClaimDiag)> {
    let started = Instant::now();
    let mut diag = ClaimDiag::default();

    let (mut plans, preview_meta) =
        match preview_plans_meta(client, decryptor, credentials, config, mid).await {
            Ok((plans, status)) => (plans, Some(status)),
            Err(e) => {
                diag.preview_error = Some(e.to_string());
                (Vec::new(), None)
            }
        };
    diag.preview_status = preview_meta;

    let (extra, marketing_status) =
        marketing_plans(client, decryptor, credentials, config, mid).await;
    diag.marketing_status = marketing_status;

    // 两通道都没货且 preview 有错 → 保留真实报错（不把故障吞成「没有活动」）
    if plans.is_empty() && extra.is_empty() {
        if let Some(error) = &diag.preview_error {
            return Err(ZsError::msg(error.clone()));
        }
    }
    diag.preview_empty = plans.is_empty();
    diag.marketing_empty = extra.is_empty();
    diag.elapsed_ms = started.elapsed().as_millis() as u64;

    plans = merge_campaign_plans(plans, extra);
    Ok((plans, diag))
}

async fn preview_plans_meta(
    client: &BillingClient,
    decryptor: &CredentialDecryptor,
    credentials: &Value,
    config: Option<&Value>,
    mid: Option<&str>,
) -> Result<(Vec<ClaimablePlan>, u16)> {
    let token = first_token(decryptor, credentials, config)?;
    let url = client.url_for(&with_query(PREVIEW_PATH, client));
    let (status, body) = client.get_json_allow_status(&url, &token, mid).await?;
    if status == 404 {
        return Ok((Vec::new(), status));
    }
    if !(200..300).contains(&status) {
        return Err(ZsError::msg(format!("活动查询失败：HTTP {status}")));
    }
    let body = body.ok_or_else(|| ZsError::msg("活动查询失败：响应不是 JSON"))?;
    let code = body.get("code").and_then(Value::as_i64).unwrap_or(-1);
    if code != 0 {
        return Err(ZsError::msg(failure_message(code, &body)));
    }
    Ok((parse_plans(&body), status))
}

/// 营销通道：任何失败都静默为空（返回 `(plans, 状态码)`），不影响 preview 结果。
pub async fn marketing_plans(
    client: &BillingClient,
    decryptor: &CredentialDecryptor,
    credentials: &Value,
    config: Option<&Value>,
    mid: Option<&str>,
) -> (Vec<ClaimablePlan>, Option<u16>) {
    let (plans, diag) = marketing_probe(client, decryptor, credentials, config, mid).await;
    (plans, diag.status)
}

/// marketing/touch 单次请求的通道诊断（不含任何凭据）：区分「服务端没下发」和「我们没拿到」。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelDiag {
    pub status: Option<u16>,
    /// 响应里的业务码；HTTP 层就没成功时为 None
    pub code: Option<i64>,
    /// 没拿到响应的原因（没有可用 token、超时、连接被重置…）；HTTP 有响应时为 None
    pub transport: Option<String>,
    pub elapsed_ms: u64,
}

/// 营销通道 + 通道诊断。后台探测直接用它，把「没拿到」的原因写进日志。
pub async fn marketing_probe(
    client: &BillingClient,
    decryptor: &CredentialDecryptor,
    credentials: &Value,
    config: Option<&Value>,
    mid: Option<&str>,
) -> (Vec<ClaimablePlan>, ChannelDiag) {
    let started = Instant::now();
    let (plans, diag) = marketing_probe_inner(client, decryptor, credentials, config, mid).await;
    let diag = ChannelDiag {
        elapsed_ms: started.elapsed().as_millis() as u64,
        ..diag
    };
    (plans, diag)
}

async fn marketing_probe_inner(
    client: &BillingClient,
    decryptor: &CredentialDecryptor,
    credentials: &Value,
    config: Option<&Value>,
    mid: Option<&str>,
) -> (Vec<ClaimablePlan>, ChannelDiag) {
    let mut diag = ChannelDiag::default();
    let token = match first_token(decryptor, credentials, config) {
        Ok(token) => token,
        Err(error) => {
            diag.transport = Some(error.to_string());
            return (Vec::new(), diag);
        }
    };
    let url = client.url_for(MARKETING_PATH);
    let outcome = match client
        .request_json("GET", &url, Some(&token), mid, &[], None)
        .await
    {
        Ok(outcome) => outcome,
        Err(error) => {
            diag.transport = Some(error.to_string());
            return (Vec::new(), diag);
        }
    };
    diag.status = Some(outcome.status);
    if !outcome.ok() || outcome.code() != 0 {
        diag.code = Some(outcome.code());
        return (Vec::new(), diag);
    }
    let Some(body) = outcome.body.as_ref() else {
        return (Vec::new(), diag);
    };
    (parse_marketing(body), diag)
}

/// 宽松扫描 marketing deliveries：任意层级「有非空 plan_id 且带 entitlements/name」即视为套餐；
/// 按钮 `action.type ∈ {claim_zcode_plan, claim_plan}` 提供 plan_id 兜底。
pub fn parse_marketing(body: &Value) -> Vec<ClaimablePlan> {
    let mut plans: Vec<ClaimablePlan> = Vec::new();
    let mut button_ids: Vec<String> = Vec::new();
    let deliveries = body
        .pointer("/data/deliveries")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    for delivery in &deliveries {
        let before = plans.len();
        walk_delivery(delivery, &mut plans, &mut button_ids);
        let campaign = campaign_of(delivery);
        for plan in plans.iter_mut().skip(before) {
            if plan.campaign.is_none() {
                plan.campaign = Some(campaign.clone());
            }
        }
    }

    for plan_id in button_ids {
        if !plans.iter().any(|plan| plan.plan_id == plan_id) {
            plans.push(ClaimablePlan {
                plan_id: plan_id.clone(),
                name: plan_id,
                description: String::new(),
                priority: 0,
                grants: Vec::new(),
                effective_at: None,
                campaign: None,
            });
        }
    }

    plans.sort_by(|a, b| b.priority.cmp(&a.priority).then(a.plan_id.cmp(&b.plan_id)));
    plans.dedup_by(|a, b| a.plan_id == b.plan_id);
    plans
}

fn walk_delivery(value: &Value, plans: &mut Vec<ClaimablePlan>, button_ids: &mut Vec<String>) {
    match value {
        Value::Array(items) => {
            for item in items {
                walk_delivery(item, plans, button_ids);
            }
        }
        Value::Object(map) => {
            if let Some(action) = map.get("action").and_then(Value::as_object) {
                let kind = action.get("type").and_then(Value::as_str).unwrap_or("");
                if kind == "claim_zcode_plan" || kind == "claim_plan" {
                    let plan_id = action
                        .get("args")
                        .and_then(|args| args.get("plan_id"))
                        .and_then(Value::as_str)
                        .or_else(|| action.get("planId").and_then(Value::as_str))
                        .map(str::trim)
                        .filter(|id| !id.is_empty());
                    if let Some(plan_id) = plan_id {
                        button_ids.push(plan_id.to_string());
                    }
                }
            }
            let looks_like_plan = map
                .get("plan_id")
                .and_then(Value::as_str)
                .is_some_and(|id| !id.trim().is_empty())
                && (map.get("entitlements").is_some_and(|e| e.is_array())
                    || map.get("name").is_some_and(|n| n.is_string()));
            if looks_like_plan {
                if let Some(plan) = parse_plan(value) {
                    plans.push(plan);
                }
            }
            for child in map.values() {
                walk_delivery(child, plans, button_ids);
            }
        }
        _ => {}
    }
}

fn collect_strings(value: &Value, keys: &[&str], out: &mut Vec<String>) {
    match value {
        Value::Array(items) => items
            .iter()
            .for_each(|item| collect_strings(item, keys, out)),
        Value::Object(map) => {
            for (key, child) in map {
                if keys.contains(&key.as_str()) {
                    if let Some(text) = text_of(child) {
                        if text.len() < 400 && !out.iter().any(|existing| existing == &text) {
                            out.push(text);
                        }
                    }
                }
                collect_strings(child, keys, out);
            }
        }
        _ => {}
    }
}

fn campaign_of(delivery: &Value) -> ClaimCampaign {
    let mut titles = Vec::new();
    collect_strings(delivery, &["title", "heading", "headline"], &mut titles);
    let mut bodies = Vec::new();
    collect_strings(delivery, &["text", "subtitle", "description"], &mut bodies);

    let seconds = |key: &str| -> Option<i64> {
        let paths = [
            format!("/{key}"),
            format!("/banner/background/args/zcode_plan/{key}"),
            format!("/popup/hero/args/zcode_plan/{key}"),
            format!("/background/args/zcode_plan/{key}"),
        ];
        paths
            .iter()
            .find_map(|path| delivery.pointer(path).and_then(Value::as_i64))
            .map(|seconds| seconds.saturating_mul(1000))
    };

    ClaimCampaign {
        campaign_id: str_field(delivery, "campaign_id", "campaignId")
            .unwrap_or("")
            .trim()
            .to_string(),
        position: str_field(delivery, "resource_position", "resourcePosition")
            .unwrap_or("")
            .trim()
            .to_string(),
        title: strip_html(&titles.into_iter().next().unwrap_or_default()),
        body: strip_html(&bodies.into_iter().next().unwrap_or_default()),
        starts_at: seconds("starts_at"),
        ends_at: seconds("ends_at"),
    }
}

fn text_of(value: &Value) -> Option<String> {
    if let Some(text) = value.as_str() {
        let text = text.trim();
        return (!text.is_empty()).then(|| text.to_string());
    }
    value
        .get("content")
        .and_then(Value::as_str)
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
}

fn strip_html(text: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for ch in text.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                out.push(' ');
            }
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 合并 marketing 到 preview：按 plan_id 去重（preview 优先），但把活动元数据补到 preview 那份上，
/// 否则同一活动在 preview 通道里永远显示「没有活动信息」。
pub fn merge_campaign_plans(
    mut base: Vec<ClaimablePlan>,
    extra: Vec<ClaimablePlan>,
) -> Vec<ClaimablePlan> {
    for plan in extra {
        if let Some(existing) = base.iter_mut().find(|item| item.plan_id == plan.plan_id) {
            if existing.campaign.is_none() {
                existing.campaign = plan.campaign;
            }
            if existing.description.is_empty() {
                existing.description = plan.description;
            }
        } else {
            base.push(plan);
        }
    }
    base.sort_by(|a, b| b.priority.cmp(&a.priority).then(a.plan_id.cmp(&b.plan_id)));
    base
}

// ---------------------------------------------------------------------------
// 已生效套餐
// ---------------------------------------------------------------------------

pub async fn active_plans(
    client: &BillingClient,
    decryptor: &CredentialDecryptor,
    credentials: &Value,
    config: Option<&Value>,
    mid: Option<&str>,
) -> Result<Vec<ActivePlan>> {
    let token = first_token(decryptor, credentials, config)?;
    let url = client.url_for(&with_query(CURRENT_PATH, client));
    let outcome = client
        .request_json("GET", &url, Some(&token), mid, &[], None)
        .await?;
    if !outcome.ok() {
        return Err(ZsError::msg(format!(
            "已领取套餐查询失败：HTTP {}",
            outcome.status
        )));
    }
    let Some(body) = outcome.body else {
        return Err(ZsError::msg("已领取套餐查询失败：响应不是 JSON"));
    };
    let code = body.get("code").and_then(Value::as_i64).unwrap_or(-1);
    if code != 0 {
        return Err(ZsError::msg(failure_message(code, &body)));
    }
    let mut plans: Vec<ActivePlan> = body
        .pointer("/data/plans")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(parse_active_plan).collect())
        .unwrap_or_default();
    plans.sort_by(|a, b| b.ends_at.cmp(&a.ends_at).then(a.plan_id.cmp(&b.plan_id)));
    Ok(plans)
}

fn parse_active_plan(plan: &Value) -> Option<ActivePlan> {
    let plan_id = str_field(plan, "plan_id", "planId")?.trim().to_string();
    if plan_id.is_empty() {
        return None;
    }
    Some(ActivePlan {
        user_plan_id: str_field(plan, "user_plan_id", "userPlanId")
            .unwrap_or("")
            .to_string(),
        plan_id,
        name: plan
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string(),
        status: str_field(plan, "status", "status")
            .unwrap_or("")
            .to_string(),
        starts_at: plan
            .get("starts_at")
            .and_then(Value::as_i64)
            .map(|s| s.saturating_mul(1000)),
        ends_at: plan
            .get("ends_at")
            .and_then(Value::as_i64)
            .map(|s| s.saturating_mul(1000)),
        effective_at: entitlements_effective_at(plan),
        grants: parse_entitlements(plan),
    })
}

// ---------------------------------------------------------------------------
// 领取
// ---------------------------------------------------------------------------

/// 领取所需的一份登录态上下文（凭据 + 可选旧版 config + 账号设备标识）。
pub struct ClaimSession<'a> {
    pub credentials: &'a Value,
    pub config: Option<&'a Value>,
    pub mid: Option<&'a str>,
}

pub async fn submit_claim(
    client: &BillingClient,
    decryptor: &CredentialDecryptor,
    session: ClaimSession<'_>,
    plan_id: &str,
    captcha_param: &str,
    captcha_region: Option<&str>,
) -> std::result::Result<Value, ClaimError> {
    if captcha_param.trim().is_empty() {
        return Err(ClaimError::from(
            "缺少人机验证参数，请重新发起领取".to_string(),
        ));
    }
    let token = first_token(decryptor, session.credentials, session.config)?;
    let mut headers: Vec<(&str, &str)> =
        vec![("X-Aliyun-Captcha-Verify-Param", captcha_param.trim())];
    if let Some(region) = captcha_region
        .map(str::trim)
        .filter(|region| !region.is_empty())
    {
        headers.push(("X-Aliyun-Captcha-Verify-Region", region));
    }
    let body = serde_json::json!({ "plan_id": plan_id });
    let url = client.url_for(SUBMIT_PATH);
    let outcome = client
        .request_json(
            "POST",
            &url,
            Some(&token),
            session.mid,
            &headers,
            Some(&body),
        )
        .await
        .map_err(ClaimError::from)?;

    if !outcome.ok() {
        return Err(claim_error_from_outcome(&outcome));
    }
    let Some(response) = outcome.body else {
        return Err(ClaimError::from("领取失败：响应不是 JSON".to_string()));
    };
    let code = response.get("code").and_then(Value::as_i64).unwrap_or(-1);
    if code != 0 {
        return Err(claim_error(code, &response));
    }
    Ok(response)
}

/// HTTP 非 2xx 的领取错误分类。
fn claim_error_from_outcome(outcome: &HttpOutcome) -> ClaimError {
    if outcome.status == 401 || outcome.status == 403 {
        let challenged = outcome.header("x-aliyun-captcha-verify-param").is_some()
            || outcome.raw.to_lowercase().contains("captcha");
        if challenged {
            return ClaimError {
                code: CLAIM_ERR_CHALLENGE,
                message: "上游触发了人机校验，请重新领取并完成验证".into(),
                next_at: None,
            };
        }
        if let Some(body) = &outcome.body {
            let code = body.get("code").and_then(Value::as_i64).unwrap_or(-1);
            if code > 0 {
                return claim_error(code, body);
            }
        }
    }
    let message = outcome.message();
    ClaimError {
        code: -1,
        message: if message.is_empty() {
            format!("领取失败：HTTP {}", outcome.status)
        } else {
            format!("领取失败：HTTP {}：{message}", outcome.status)
        },
        next_at: None,
    }
}

fn claim_error(code: i64, body: &Value) -> ClaimError {
    let next_at = if code == 1005 {
        body.pointer("/data/plan/ends_at")
            .and_then(Value::as_i64)
            .map(|seconds| seconds.saturating_mul(1000))
    } else {
        None
    };
    ClaimError {
        code,
        message: failure_message(code, body),
        next_at,
    }
}

/// 领取失败的结构化载荷（前端不得用 code 区间反推语义）。
pub fn failure_payload(
    account_id: &str,
    account_name: &str,
    plan_name: &str,
    error: &ClaimError,
) -> Value {
    serde_json::json!({
        "ok": false,
        "accountId": account_id,
        "accountName": account_name,
        "planName": plan_name,
        "code": error.code,
        "nextAt": error.next_at,
        "terminal": error.is_terminal(),
        "challenge": error.is_challenge(),
        "message": error.message,
    })
}

pub fn failure_message(code: i64, body: &Value) -> String {
    let server_message = ["msg", "message"]
        .iter()
        .find_map(|key| body.get(*key).and_then(Value::as_str))
        .unwrap_or("");
    let base = match code {
        1001 => "该套餐不存在或已下线",
        1002 => "活动已结束",
        1003 => "该账号已领取过此套餐",
        1004 => "账号不满足领取条件",
        1005 => "名额已用完",
        3001 => "领取参数错误",
        3007 => "人机验证未通过或已过期，请重新领取",
        401 => "登录已失效，请重新登录 ZCode",
        _ => "领取失败",
    };
    if server_message.is_empty() {
        base.to_string()
    } else {
        format!("{base}（{server_message}）")
    }
}

// ---------------------------------------------------------------------------
// 人机验证配置
// ---------------------------------------------------------------------------

static CAPTCHA_CACHE: OnceLock<Mutex<Option<(Instant, CaptchaConfig)>>> = OnceLock::new();

fn captcha_cache() -> &'static Mutex<Option<(Instant, CaptchaConfig)>> {
    CAPTCHA_CACHE.get_or_init(|| Mutex::new(None))
}

/// 取阿里云验证码配置：进程内缓存 600s；请求失败回退上次成功值，再无则内置默认。
/// 配置接口抖动不应阻断领取流程。
pub async fn captcha_config(client: &BillingClient) -> CaptchaConfig {
    {
        let cache = captcha_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((at, config)) = cache.as_ref() {
            if at.elapsed() < CAPTCHA_CONFIG_TTL {
                return config.clone();
            }
        }
    }
    match fetch_captcha_config_remote(client).await {
        Ok(config) => {
            *captcha_cache()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                Some((Instant::now(), config.clone()));
            config
        }
        Err(_) => {
            let fallback = captcha_cache()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .as_ref()
                .map(|(_, config)| config.clone())
                .unwrap_or_default();
            *captcha_cache()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                Some((Instant::now(), fallback.clone()));
            fallback
        }
    }
}

async fn fetch_captcha_config_remote(client: &BillingClient) -> Result<CaptchaConfig> {
    let url = client.url_for(CLIENT_CONFIGS_PATH);
    let outcome = client
        .request_json("GET", &url, None, None, &[], None)
        .await?;
    if !outcome.ok() {
        return Err(ZsError::msg(format!(
            "验证码配置查询失败：HTTP {}",
            outcome.status
        )));
    }
    let body = outcome
        .body
        .ok_or_else(|| ZsError::msg("验证码配置查询失败：响应不是 JSON"))?;
    if body.get("code").and_then(Value::as_i64) != Some(0) {
        return Err(ZsError::msg("验证码配置查询失败"));
    }
    let captcha = body
        .pointer("/data/configs/captcha")
        .cloned()
        .unwrap_or(Value::Null);
    let text = |key: &str| {
        captcha
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    let config = CaptchaConfig {
        enabled: captcha
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        region: text("region"),
        prefix: text("prefix"),
        scene_id: text("sceneId"),
    };
    Ok(if config.scene_id.is_empty() {
        CaptchaConfig::default()
    } else {
        config
    })
}

/// 仅供测试：清空验证码配置缓存（600s TTL 会污染相邻用例）。
#[doc(hidden)]
pub fn reset_captcha_cache_for_tests() {
    *captcha_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

// ---------------------------------------------------------------------------
// 解析
// ---------------------------------------------------------------------------

/// 从 `{ data: { plans: [...] } }` 里解析套餐，priority 降序（同分按 plan_id）。
pub fn parse_plans(envelope: &Value) -> Vec<ClaimablePlan> {
    let plans = envelope
        .pointer("/data/plans")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut out: Vec<ClaimablePlan> = plans.iter().filter_map(parse_plan).collect();
    out.sort_by(|a, b| b.priority.cmp(&a.priority).then(a.plan_id.cmp(&b.plan_id)));
    out
}

fn parse_plan(plan: &Value) -> Option<ClaimablePlan> {
    let plan_id = str_field(plan, "plan_id", "planId")?.trim().to_string();
    if plan_id.is_empty() {
        return None;
    }
    Some(ClaimablePlan {
        name: plan
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string(),
        description: plan
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string(),
        priority: plan.get("priority").and_then(Value::as_i64).unwrap_or(0),
        grants: parse_entitlements(plan),
        effective_at: entitlements_effective_at(plan),
        plan_id,
        campaign: None,
    })
}

fn str_field<'a>(value: &'a Value, snake: &str, camel: &str) -> Option<&'a str> {
    value
        .get(snake)
        .and_then(Value::as_str)
        .or_else(|| value.get(camel).and_then(Value::as_str))
}

/// 只挑「模型用量 / token / 有展示名」的权益，与额度展示口径一致。
fn parse_entitlements(plan: &Value) -> Vec<ClaimGrant> {
    plan.get("entitlements")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|item| {
                    str_field(item, "meter", "meter") == Some("model_usage")
                        && str_field(item, "unit_type", "unitType") == Some("token")
                        && str_field(item, "show_name", "showName")
                            .map(|name| !name.trim().is_empty())
                            .unwrap_or(false)
                })
                .map(|item| ClaimGrant {
                    name: str_field(item, "show_name", "showName")
                        .unwrap_or("")
                        .to_string(),
                    units: item
                        .get("grant_units")
                        .or_else(|| item.get("grantUnits"))
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0),
                    period: str_field(item, "period", "period")
                        .unwrap_or("one_time")
                        .to_string(),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// 权益真实生效时间（毫秒）：`entitlements[].effective_at` 的最小值，`0` = 立即生效。
///
/// 必须独立于 `parse_entitlements`：后者按 meter/unit_type/show_name 过滤，只服务于额度展示；
/// 生效时间要扫全部权益。`starts_at`（活动开始）**不参与**这里的取值。
pub fn entitlements_effective_at(plan: &Value) -> Option<i64> {
    plan.get("entitlements")
        .and_then(Value::as_array)
        .and_then(|items| {
            items
                .iter()
                .filter_map(|item| {
                    item.get("effective_at")
                        .and_then(Value::as_i64)
                        .or_else(|| item.get("effectiveAt").and_then(Value::as_i64))
                })
                .min()
        })
        // 上游是秒，统一成毫秒；0 保持 0（立即生效）
        .map(|seconds| seconds.saturating_mul(1000))
}

/// 1.2万 / 3亿 这类口语化读数；不带单位后缀的数字保留整数。
pub fn fmt_units(n: f64) -> String {
    let trim = |x: f64| {
        let rounded = (x * 10.0).round() / 10.0;
        if (rounded - rounded.trunc()).abs() < f64::EPSILON {
            format!("{}", rounded.trunc() as i64)
        } else {
            format!("{rounded:.1}")
        }
    };
    if n >= 1e8 {
        format!("{}亿", trim(n / 1e8))
    } else if n >= 1e4 {
        format!("{}万", trim(n / 1e4))
    } else {
        format!("{}", n.round() as i64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{MockServer, Response};
    use base64::Engine as _;
    use serde_json::json;

    fn envelope() -> Value {
        json!({
            "code": 0,
            "data": { "plans": [
                {
                    "plan_id": "plan_low",
                    "name": "体验包",
                    "priority": 1,
                    "entitlements": [
                        { "meter": "model_usage", "unit_type": "token", "show_name": "GLM-5.4",
                          "grant_units": 1000000, "period": "daily", "effective_at": 1790000000 }
                    ]
                },
                {
                    "plan_id": "plan_high",
                    "name": "福利包",
                    "description": "限时",
                    "priority": 9,
                    "entitlements": [
                        { "meter": "model_usage", "unit_type": "token", "show_name": "GLM-5.4",
                          "grant_units": 3000000, "period": "one_time", "effective_at": 0 },
                        { "meter": "model_usage", "unit_type": "token", "show_name": "GLM-5.3-Flash",
                          "grant_units": 5000000, "period": "one_time", "effective_at": 1790000500 },
                        { "meter": "other", "unit_type": "token", "show_name": "忽略我", "grant_units": 1 }
                    ]
                }
            ] }
        })
    }

    fn dec() -> CredentialDecryptor {
        CredentialDecryptor::new(std::env::temp_dir().join("zs-claim-test-credentials.json"))
    }

    fn credentials() -> Value {
        let payload = json!({ "user_id": "claim-user-1" });
        let body = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.to_string());
        json!({
            "zcodejwttoken": format!("h.{body}.sig"),
            "oauth:active_provider": "zai",
        })
    }

    #[test]
    fn parses_plans_sorted_by_priority() {
        let plans = parse_plans(&envelope());
        assert_eq!(plans.len(), 2);
        assert_eq!(plans[0].plan_id, "plan_high", "高优先级排前面");
        assert_eq!(plans[1].plan_id, "plan_low");
    }

    #[test]
    fn effective_at_is_min_entitlement_never_starts_at() {
        let plans = parse_plans(&envelope());
        assert_eq!(plans[0].effective_at, Some(0));
        let plan = json!({ "plan_id": "x", "entitlements": [{ "meter": "model_usage" }] });
        assert_eq!(entitlements_effective_at(&plan), None);
        // starts_at 存在但 effective_at 缺失时，仍然只能是 None（禁止猜测）
        let plan = json!({ "plan_id": "y", "starts_at": 1790000000, "entitlements": [] });
        assert_eq!(entitlements_effective_at(&plan), None);
    }

    #[test]
    fn grants_filter_non_model_usage() {
        let plans = parse_plans(&envelope());
        assert_eq!(plans[0].grants.len(), 2, "meter=other 的权益应被过滤");
        assert_eq!(plans[0].grants[0].name, "GLM-5.4");
        assert!(plans[0].grant_lines()[0].contains("300万"));
    }

    #[test]
    fn formats_units_in_chinese_scale() {
        assert_eq!(fmt_units(3_000_000.0), "300万");
        assert_eq!(fmt_units(12_500.0), "1.3万");
        assert_eq!(fmt_units(980.0), "980");
        assert_eq!(fmt_units(250_000_000.0), "2.5亿");
    }

    #[test]
    fn marketing_payload_is_scanned_recursively() {
        let body = json!({
            "code": 0,
            "data": { "deliveries": [{
                "campaign_id": "cmp-1",
                "resource_position": "popup",
                "priority": 50,
                "popup": {
                    "title": { "content": "<p>1024 开发者日</p>" },
                    "description": "限时福利",
                    "hero": { "args": { "zcode_plan": {
                        "plan_id": "zcode-1024",
                        "name": "1024 活动包",
                        "priority": 50,
                        "entitlements": [
                            { "meter": "model_usage", "unit_type": "token", "show_name": "GLM-5.3-Flash",
                              "grant_units": 300000000, "period": "one_time", "effective_at": 1790000000 }
                        ]
                    } } },
                    "buttons": [{ "action": { "type": "claim_zcode_plan", "args": { "plan_id": "zcode-1024" } } }]
                }
            }] }
        });
        let plans = parse_marketing(&body);
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].plan_id, "zcode-1024");
        assert_eq!(plans[0].effective_at, Some(1_790_000_000_000));
        let campaign = plans[0].campaign.as_ref().unwrap();
        assert_eq!(campaign.title, "1024 开发者日");
        assert_eq!(campaign.campaign_id, "cmp-1");
        assert_eq!(campaign.position, "popup");
    }

    #[test]
    fn marketing_button_without_payload_still_claimable() {
        let body = json!({ "code": 0, "data": { "deliveries": [{
            "buttons": [{ "action": { "type": "claim_plan", "planId": "plan-only-button" } }]
        }] } });
        let plans = parse_marketing(&body);
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].plan_id, "plan-only-button");
    }

    #[test]
    fn merge_keeps_preview_and_backfills_campaign() {
        let preview = parse_plans(&envelope());
        let campaign = ClaimCampaign {
            campaign_id: "c1".into(),
            ..Default::default()
        };
        let marketing = vec![ClaimablePlan {
            plan_id: "plan_high".into(),
            name: "福利包".into(),
            description: "来自活动".into(),
            priority: 9,
            grants: Vec::new(),
            effective_at: None,
            campaign: Some(campaign),
        }];
        let merged = merge_campaign_plans(preview, marketing);
        assert_eq!(merged.len(), 2);
        let high = merged
            .iter()
            .find(|plan| plan.plan_id == "plan_high")
            .unwrap();
        assert_eq!(high.campaign.as_ref().unwrap().campaign_id, "c1");
        assert_eq!(high.description, "限时", "preview 的描述优先");
    }

    #[tokio::test]
    async fn preview_404_is_normal_empty_state() {
        let server = MockServer::start(vec![Response::json(404, "{}")]).await;
        let client = BillingClient::with_origin("4.1.2", None, &server.origin);
        let plans = preview_plans(&client, &dec(), &credentials(), None, None)
            .await
            .unwrap();
        assert!(plans.is_empty());
    }

    #[tokio::test]
    async fn collect_falls_back_to_marketing_when_preview_fails() {
        let marketing = json!({ "code": 0, "data": { "deliveries": [{
            "popup": { "hero": { "args": { "zcode_plan": {
                "plan_id": "p-mkt", "name": "活动包", "entitlements": [
                    { "meter": "model_usage", "unit_type": "token", "show_name": "GLM-5.4", "grant_units": 100 }
                ]
            } } } }
        }] } });
        let server = MockServer::start(vec![
            Response::json(500, r#"{"code":500,"msg":"boom"}"#),
            Response::json(200, marketing.to_string()),
        ])
        .await;
        let client = BillingClient::with_origin("4.1.2", None, &server.origin);
        let (plans, diag) = collect_claimable(&client, &dec(), &credentials(), None, None)
            .await
            .unwrap();
        assert_eq!(plans.len(), 1, "preview 挂了但 marketing 有货 → 降级成功");
        assert!(diag.preview_error.is_some());
        assert_eq!(diag.preview_status, None);
    }

    #[tokio::test]
    async fn collect_surfaces_preview_error_when_both_empty() {
        let server = MockServer::start(vec![
            Response::json(500, r#"{"code":500,"msg":"boom"}"#),
            Response::json(200, r#"{"code":0,"data":{"deliveries":[]}}"#),
        ])
        .await;
        let client = BillingClient::with_origin("4.1.2", None, &server.origin);
        let error = collect_claimable(&client, &dec(), &credentials(), None, None)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("活动查询失败"));
    }

    #[tokio::test]
    async fn submit_claim_sends_captcha_headers_and_reports_3007() {
        let server = MockServer::start(vec![Response::json(
            200,
            r#"{"code":3007,"msg":"captcha verify failed"}"#,
        )])
        .await;
        let client = BillingClient::with_origin("4.1.2", None, &server.origin);
        let error = submit_claim(
            &client,
            &dec(),
            ClaimSession {
                credentials: &credentials(),
                config: None,
                mid: None,
            },
            "plan-1",
            "verify-param-abc",
            Some("cn"),
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, 3007);
        assert!(error.is_captcha_rejected());
        assert!(error.message.contains("人机验证"));

        let requests = server.requests();
        assert_eq!(requests[0].method, "POST");
        assert_eq!(
            requests[0].header("x-aliyun-captcha-verify-param"),
            Some("verify-param-abc")
        );
        assert_eq!(
            requests[0].header("x-aliyun-captcha-verify-region"),
            Some("cn")
        );
        assert!(requests[0].body.contains("plan-1"));
    }

    #[tokio::test]
    async fn submit_claim_marks_challenge_not_expired_token() {
        let server = MockServer::start(vec![Response::json(
            403,
            r#"{"code":403,"msg":"captcha required"}"#,
        )])
        .await;
        let client = BillingClient::with_origin("4.1.2", None, &server.origin);
        let error = submit_claim(
            &client,
            &dec(),
            ClaimSession {
                credentials: &credentials(),
                config: None,
                mid: None,
            },
            "plan-1",
            "p",
            None,
        )
        .await
        .unwrap_err();
        assert!(
            error.is_challenge(),
            "403+captcha 必须是人机校验而非登录过期"
        );
        assert_eq!(error.code, CLAIM_ERR_CHALLENGE);
    }

    #[tokio::test]
    async fn captcha_config_falls_back_to_defaults() {
        reset_captcha_cache_for_tests();
        let server = MockServer::start(vec![Response::json(500, "{}")]).await;
        let client = BillingClient::with_origin("4.1.2", None, &server.origin);
        let config = captcha_config(&client).await;
        assert_eq!(config.prefix, "no8xfe");
        assert_eq!(config.scene_id, "11xygtvd");
        assert_eq!(config.region, "cn");
        reset_captcha_cache_for_tests();
    }
}
