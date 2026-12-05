//! 活动探测 / 自动领取 / 到点领取的后台循环。
//! 节奏、准入、冷却的判定全在 `zs_core::activity`；这里只做定时、发请求、落盘和广播事件。

use std::time::Duration;

use rand::seq::SliceRandom;
use rand::Rng;
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager};
use zs_core::activity::{
    activity_tip, classify_failure, hold_until, mask_id, next_probe_delay_ms, quiet_until_for,
    ClaimOutcome, FoundActivity, CLAIM_RETRY_MS, PROBE_JITTER_MS, PROBE_MAX_ACCOUNTS_PER_ROUND,
};
use zs_core::claim::ClaimablePlan;
use zs_core::store::{local_date_key, local_hour, now_ms};

use crate::commands::{begin_claim, claim_client, claim_context, BeginClaimError};
use crate::state::AppState;

/// 三个开关全关时也要定时回头看一眼设置：用户随时可能打开（毫秒）
const SETTINGS_POLL_MS: i64 = 30_000;
/// 启动后先让首屏的额度刷新走完，再开始第一轮探测
const PROBE_START_DELAY_MS: u64 = 30_000;
/// 自动领取 / 到点领取的检查间隔
const CLAIM_TICK_MS: u64 = 60_000;
/// 同一轮里两次请求之间隔多久（毫秒，含两端）：避免「同一轮两个请求几乎同时发出」的脚本特征
const REQUEST_GAP_MS: (i64, i64) = (20_000, 90_000);

pub fn spawn(app: AppHandle) {
    tauri::async_runtime::spawn(probe_loop(app.clone()));
    tauri::async_runtime::spawn(claim_loop(app));
}

async fn probe_loop(app: AppHandle) {
    tokio::time::sleep(Duration::from_millis(PROBE_START_DELAY_MS)).await;
    loop {
        let settings = app.state::<AppState>().settings();
        // 自动领取 / 到点领取的候选全部来自探测结果：开关开着就得探
        let delay = if settings.activity_probe || settings.auto_claim || settings.claim_at_effective {
            probe_round(&app).await
        } else {
            SETTINGS_POLL_MS
        };
        tokio::time::sleep(Duration::from_millis(delay as u64)).await;
    }
}

/// 一轮探测的安排：这轮探哪些账号、请求之间隔多久、这一轮之后等多久
struct ProbeRoundPlan {
    account_ids: Vec<String>,
    gaps: Vec<i64>,
    next_delay_ms: i64,
}

fn plan_probe_round(state: &AppState) -> ProbeRoundPlan {
    let now = now_ms();
    let hour = local_hour(now);
    // 线程本地随机数不能跨 await 持有：抽样与抖动都在这里一次算完
    let mut rng = rand::thread_rng();

    let account_ids: Vec<String> = state
        .store
        .list_accounts(false)
        .map(|accounts| accounts.into_iter().map(|account| account.id).collect())
        .unwrap_or_default();
    let mut eligible: Vec<String> = state.with_probe(|probe| {
        probe.roll_day(&local_date_key(now));
        probe
            .eligible(account_ids.iter().map(String::as_str), now)
            .into_iter()
            .map(str::to_string)
            .collect()
    });
    eligible.shuffle(&mut rng);
    eligible.truncate(PROBE_MAX_ACCOUNTS_PER_ROUND);
    let had_targets = !eligible.is_empty();
    let jitter = rng.gen_range(0..=PROBE_JITTER_MS);
    let gaps: Vec<i64> = (1..eligible.len())
        .map(|_| rng.gen_range(REQUEST_GAP_MS.0..=REQUEST_GAP_MS.1))
        .collect();

    ProbeRoundPlan {
        next_delay_ms: next_probe_delay_ms(had_targets, hour, jitter),
        account_ids: eligible,
        gaps,
    }
}

/// 探一轮：挑最多 2 个可探账号各请求一次，返回下一轮要等多久（毫秒）
async fn probe_round(app: &AppHandle) -> i64 {
    refresh_version_cache(app);
    let plan = plan_probe_round(&app.state::<AppState>());
    for (index, account_id) in plan.account_ids.iter().enumerate() {
        if index > 0 {
            tokio::time::sleep(Duration::from_millis(plan.gaps[index - 1] as u64)).await;
        }
        probe_account(app, account_id).await;
    }
    if !plan.account_ids.is_empty() {
        announce(app);
    }
    plan.next_delay_ms
}

/// 官方版本缓存过期就在后台重拉一次：活动按客户端版本下发，「身份头版本落后」是活动刷不出来的
/// 常见原因，诊断页得随时有数。失败一小时内不重试，不影响探测本身。
fn refresh_version_cache(app: &AppHandle) {
    let paths = app.state::<AppState>().paths.clone();
    if !zs_core::diag::version_cache_due(&paths) {
        return;
    }
    tauri::async_runtime::spawn(async move {
        if let Err(error) = zs_core::diag::refresh_latest_version(&paths).await {
            tracing::warn!("官方版本缓存刷新失败：{error}");
        }
    });
}

/// 探一个账号：只读 `marketing/touch`，不领取。成败都记一笔「探过」，失败的账号不至于每轮重来。
async fn probe_account(app: &AppHandle, account_id: &str) {
    let state = app.state::<AppState>();
    let now = now_ms();
    let mut items: Vec<FoundActivity> = Vec::new();

    let result = if zs_core::risk::is_cooling(&state.paths, account_id) {
        Err("风控冷却中，跳过".to_string())
    } else {
        match claim_context(&state, Some(account_id)) {
            Err(error) => Err(error),
            Ok(context) => {
                let client = claim_client(&state, &context);
                let (plans, diag) = zs_core::claim::marketing_probe(
                    &client,
                    state.store.decryptor(),
                    &context.credentials,
                    context.config.as_ref(),
                    context.device_mid.as_deref(),
                )
                .await;
                tracing::info!(
                    target: "activity",
                    "探测 account={} plans={} status={:?} code={:?} transport={:?} elapsed={}ms",
                    mask_id(account_id),
                    plans.len(),
                    diag.status,
                    diag.code,
                    diag.transport.as_deref().map(|text| truncate(text, 160)),
                    diag.elapsed_ms
                );
                items = found_activities(account_id, &context.account_name, plans, now);
                Ok(())
            }
        }
    };
    if let Err(error) = &result {
        tracing::warn!(target: "activity", "探测失败 account={} error={}", mask_id(account_id), truncate(error, 160));
    }

    let quiet_until = if result.is_ok() { quiet_until_for(&items, now) } else { None };
    state.with_probe(|probe| {
        probe.note_probe(account_id, now);
        if let Some(until) = quiet_until {
            // 探到有效期内活动：到活动结束前不再打扰这个账号
            probe.quiet_until(account_id, until);
        }
    });
    // 没拿到响应时保留上一轮的结果：网络抖动不该把已知的活动清空
    if result.is_ok() {
        state.with_activity(|board| board.replace_account(account_id, items));
    }
}

fn found_activities(account_id: &str, account_name: &str, plans: Vec<ClaimablePlan>, now: i64) -> Vec<FoundActivity> {
    plans
        .into_iter()
        .map(|plan| FoundActivity {
            account_id: account_id.to_string(),
            account_name: account_name.to_string(),
            plan,
            found_at: now,
        })
        .collect()
}

/// 手动刷新查到的可领活动也进看板，并记为「已提醒」：用户正看着列表，不必再闪托盘。
pub(crate) fn note_refreshed(
    state: &AppState,
    account_id: &str,
    account_name: &str,
    plans: &[ClaimablePlan],
) {
    let items = found_activities(account_id, account_name, plans.to_vec(), now_ms());
    state.with_activity(|board| {
        board.replace_account(account_id, items);
        board.mark_notified(account_id);
    });
}

/// 把看板的变化反映到托盘：有本会话没提醒过的新活动就挂提示并闪烁；
/// 一个待领活动都不剩了就撤掉提示。
pub(crate) fn announce(app: &AppHandle) {
    let state = app.state::<AppState>();
    let now = now_ms();
    let claimed = state.store.claimed_plan_keys();
    let (fresh, tip, open_count) = state.with_activity(|board| {
        let fresh = board.take_new(&claimed, now).len();
        let open = board.open(&claimed, now);
        (fresh, activity_tip(open.iter().copied()), open.len())
    });
    if fresh > 0 {
        if let Some(tip) = tip {
            tracing::info!(target: "activity", "发现新活动：{tip}");
            crate::set_activity_tip(app, Some(&tip));
            let _ = app.emit("activity:new", json!({ "tip": tip, "count": fresh }));
        }
    } else if open_count == 0 {
        crate::set_activity_tip(app, None);
    }
}

async fn claim_loop(app: AppHandle) {
    loop {
        tokio::time::sleep(Duration::from_millis(CLAIM_TICK_MS)).await;
        let settings = app.state::<AppState>().settings();
        if !settings.auto_claim && !settings.claim_at_effective {
            continue;
        }
        // 到点领取只在权益生效后才领；两个开关都开时按宽松的来
        let only_when_effective = !settings.auto_claim;
        if let Err(error) = claim_tick(&app, only_when_effective).await {
            tracing::warn!(target: "activity", "自动领取未发起：{}", truncate(&error, 200));
        }
    }
}

/// 挑一个可自动领取的活动并发起（与手动领取同一套校验，之后同样弹验证浮层）。
async fn claim_tick(app: &AppHandle, only_when_effective: bool) -> Result<(), String> {
    let state = app.state::<AppState>();
    // 已经有一笔等验证码的领取：不跟用户抢，也不叠第二个验证浮层
    if state.has_pending_claim() {
        return Ok(());
    }
    let now = now_ms();
    let claimed = state.store.claimed_plan_keys();
    let target = state.with_activity(|board| {
        board
            .auto_claim_targets(&claimed, now, only_when_effective)
            .first()
            .map(|item| (item.account_id.clone(), item.plan.plan_id.clone()))
    });
    let Some((account_id, plan_id)) = target else {
        return Ok(());
    };

    // 先压上冷却：发起后要等人过验证码，这段时间里不能每分钟重复发起。结果出来后再按结局改写
    state.with_activity(|board| board.hold(&account_id, &plan_id, now + CLAIM_RETRY_MS));
    match begin_claim(&state, Some(&account_id), &plan_id).await {
        Ok(payload) => {
            tracing::info!(
                target: "activity",
                "自动领取已发起 account={} plan={}",
                mask_id(&account_id),
                truncate(&plan_id, 40)
            );
            // 验证浮层在主窗口里：窗口收在托盘或被最小化时先叫回来
            crate::show_main(app);
            let _ = app.emit("claim:auto", payload);
            Ok(())
        }
        Err(BeginClaimError::PlanGone) => {
            // 套餐领完 / 下线了：从看板摘掉，别再当候选
            state.with_activity(|board| board.remove(&account_id, &plan_id));
            announce(app);
            Err(format!("account={} 的套餐已不可领取", mask_id(&account_id)))
        }
        Err(BeginClaimError::Failed(error)) => Err(error),
    }
}

/// 一次领取有了结果（成功或结构化失败）：按结局记冷却；领到手的 / 下线的从看板摘掉。
pub(crate) fn on_claim_finished(app: &AppHandle, account_id: &str, plan_id: &str, payload: &Value) {
    let flag = |key: &str| payload.get(key).and_then(Value::as_bool).unwrap_or(false);
    let number = |key: &str| payload.get(key).and_then(Value::as_i64);
    let outcome = if flag("ok") {
        ClaimOutcome::Success
    } else {
        classify_failure(number("code").unwrap_or(-1), number("nextAt"), flag("terminal"), flag("challenge"))
    };
    let finished = matches!(outcome, ClaimOutcome::Success | ClaimOutcome::TerminalFailure);
    let until = hold_until(outcome, now_ms());
    tracing::info!(
        target: "activity",
        "领取结束 account={} plan={} outcome={:?}",
        mask_id(account_id),
        truncate(plan_id, 40),
        outcome
    );
    app.state::<AppState>().with_activity(|board| {
        board.hold(account_id, plan_id, until);
        if finished {
            board.remove(account_id, plan_id);
        }
    });
    if finished {
        announce(app);
    }
}

/// 验证浮层被关掉（没领成）：按「需要人工」记一段冷却，避免刚关上又被自动弹出来。
pub(crate) fn on_claim_abandoned(app: &AppHandle, account_id: &str, plan_id: &str) {
    let until = hold_until(ClaimOutcome::Challenge, now_ms());
    app.state::<AppState>()
        .with_activity(|board| board.hold(account_id, plan_id, until));
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        text.chars().take(max).collect()
    }
}
