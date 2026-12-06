//! Tauri 命令层：校验参数 → 调 zs-core → 结构化结果/事件。
//! 本层不放业务逻辑；错误统一转成中文消息字符串（前端 toast 直接展示）。

use std::time::Duration;

use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, State};
use tauri_plugin_dialog::DialogExt;
use zs_core::backup;
use zs_core::predict::predict_days;
use zs_core::settings::Settings;
use zs_core::store::{local_date_key, now_ms};
use zs_core::switcher::SnapshotState;
use zs_core::{autologin, BillingClient, Store, ZsError};

use crate::scheduler;
use crate::state::AppState;

type CmdResult<T> = Result<T, String>;

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

// ---------------------------------------------------------------------------
// 应用 / 账号
// ---------------------------------------------------------------------------

#[tauri::command]
pub fn app_info(state: State<'_, AppState>) -> Value {
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "dataDir": state.paths.data_dir.display().to_string(),
        "storeDir": state.paths.store_dir().display().to_string(),
        "credentialsFile": state.paths.credentials_file.display().to_string(),
        "zcodeExe": zs_core::paths::resolve_zcode_exe(&state.paths).map(|p| p.display().to_string()),
        "zcodeRunning": zs_core::switcher::default_backend().is_zcode_running(),
    })
}

#[tauri::command]
pub fn accounts_list(state: State<'_, AppState>) -> CmdResult<Vec<zs_core::Account>> {
    state.store.list_accounts(false).map_err(err)
}

/// 首次使用（快照库为空）时把当前登录态存成第一个账号。
/// 受设置 `autoCaptureLoginState` 控制（默认开）；任何失败都只返回原因，绝不抛错。
/// 只读 ZCode 的 credentials 再写应用自己的目录，不改动 ZCode 任何文件。
#[tauri::command]
pub fn account_adopt_current(state: State<'_, AppState>) -> CmdResult<Value> {
    if !state.settings().auto_capture_login_state {
        return Ok(json!({ "adopted": false, "reason": "disabled" }));
    }
    let existing = state.store.list_accounts(false).map_err(err)?;
    if !existing.is_empty() {
        return Ok(json!({ "adopted": false, "reason": "not-empty" }));
    }
    if !state.paths.credentials_file.exists() {
        return Ok(json!({ "adopted": false, "reason": "no-login" }));
    }
    match state.store.capture_current(None, false, Some("auto")) {
        Ok((account, _)) => Ok(json!({ "adopted": true, "account": account })),
        Err(e) => Ok(json!({ "adopted": false, "reason": e.to_string() })),
    }
}

#[tauri::command]
pub fn account_capture(state: State<'_, AppState>, name: Option<String>) -> CmdResult<zs_core::Account> {
    let (account, updated) = state
        .store
        .capture_current(name.as_deref(), true, None)
        .map_err(err)?;
    let _ = updated;
    Ok(account)
}

#[tauri::command]
pub fn account_rename(state: State<'_, AppState>, id: String, name: String) -> CmdResult<zs_core::Account> {
    state.store.rename_account(&id, &name).map_err(err)
}

#[tauri::command]
pub fn account_remove(state: State<'_, AppState>, id: String) -> CmdResult<()> {
    state.store.delete_account(&id).map_err(err)
}

/// 切换账号。mode: "hot"（默认，失败自动回退完整切换）| "full"。
///
/// 切换前先把「当前已登录但还没入库」的登录态存成快照——绝不丢号；
/// 保存失败直接中止切换（宁可切不了，也不能把当前号弄丢）。
#[tauri::command]
pub async fn account_switch(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
    mode: Option<String>,
) -> CmdResult<Value> {
    let mut account = state.store.read_account(&id).ok_or("账号不存在")?;
    // 1) ZCode 运行期间会刷新 token：先把 live 回写进它自己的快照，
    //    否则切走再切回来带的是一份过期登录态（表现为切完立刻掉登录）。
    let synced = state.store.sync_live_back().unwrap_or(None);
    if synced.as_deref() == Some(id.as_str()) {
        if let Some(fresh) = state.store.read_account(&id) {
            account = fresh;
        }
    }
    // 2) 当前登录但还没入库的账号先存快照——绝不丢号
    let preserved = state
        .store
        .preserve_live_login()
        .map_err(|e| format!("保存当前登录态失败，已中止切换：{e}"))?;

    let device_mid = state.store.ensure_device_mid(&id).ok();
    let mut target = SnapshotState::new(account.credentials.clone(), account.config.clone());
    target.device_mid = device_mid;

    let preserved_as = json!(preserved.as_ref().map(|account| account.name.clone()));
    // 3) 已经就是这个账号：不杀进程、不写文件，只补设备标识
    if state.switcher.is_same_login(&target) {
        state.switcher.apply_device_mid(target.device_mid.as_deref());
        state.store.touch(&id).map_err(err)?;
        let _ = app.emit("account:switched", json!({ "id": id, "name": account.name }));
        return Ok(json!({
            "switched": false,
            "alreadyActive": true,
            "preservedAs": preserved_as,
            "syncedSnapshot": synced,
        }));
    }

    let prefer_hot = mode.as_deref().unwrap_or("hot") == "hot" && state.settings().hot_switch;
    // 完整切换后是否自动拉起 ZCode，由设置决定（热切换不动主窗口，与该项无关）
    let launch_after = state.settings().launch_after_switch;

    // 4) 预检：先确认目标账号的登录态上游还认不认。不认就别动文件——
    //    写进去再被 ZCode 清空，等于把这个账号在客户端里登出。
    let probe = switch_probe(&state, &account).await;
    if probe.get("kind").and_then(Value::as_str) == Some("authFailed") {
        return Err(
            "目标账号的登录态已过期（上游拒绝），未做任何改动。请先切到该账号、在 ZCode 里重新登录一次，再点保存。"
                .into(),
        );
    }

    let outcome = if prefer_hot {
        let hot = state.switcher.hot_switch_state(&target, 8000).await.map_err(err)?;
        if hot.hot {
            serde_json::to_value(&hot).map_err(err)?
        } else {
            // 热切换不可用（如无 agent 子进程）→ 自动回退完整切换
            let full = state.switcher.apply_state(&target, launch_after).await.map_err(err)?;
            json!({ "hot": false, "fallbackReason": hot.reason, "full": full })
        }
    } else {
        let full = state.switcher.apply_state(&target, launch_after).await.map_err(err)?;
        json!({ "hot": false, "full": full })
    };

    state.store.touch(&id).map_err(err)?;
    // 把实际写入的登录态回写进快照：切换前修复过的凭据格式、换新的会话代号都落进快照，
    // 下次切换直接用修好的那份（回写失败不影响本次切换结果）
    let _ = state.store.sync_live_back();

    // 5) 重启过 ZCode 的话，盯住登录态别被它清掉。
    //    ZCode 冷启动后会与上游核对会话，被拒绝的那份会在几秒内被裁剪成
    //    只剩 `oauth:session_revision` + project-key —— 这是「登出」而不是报错，
    //    所以必须在整个窗口内都保持目标身份，才算真的切成功。
    let restarted = outcome
        .pointer("/full/restarted")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if restarted {
        use zs_core::switcher::LiveSessionState;
        let mut consecutive_lost = 0u8;
        let mut last_state = LiveSessionState::Transient;
        for _ in 0..7 {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            let state_now = state.switcher.inspect_live_session();
            match &state_now {
                LiveSessionState::Active(short) if short == &account.id => {
                    consecutive_lost = 0;
                }
                LiveSessionState::Transient => {
                    // ZCode 正在刷新资料写回 credentials.json 时可能短暂读到半写/锁文件，绝不误判为清空
                }
                LiveSessionState::Cleared | LiveSessionState::Active(_) => {
                    consecutive_lost += 1;
                    last_state = state_now;
                    if consecutive_lost >= 2 {
                        break;
                    }
                }
            }
        }
        if consecutive_lost >= 2 {
            tracing::warn!(
                target: "zcode-switch",
                target_id = %account.id,
                observed = ?last_state,
                "重启后连续两次观测到目标登录态丢失，执行自动回滚"
            );
            let _ = state.switcher.rollback(true).await;
            return Err(
                "ZCode 启动后拒绝了这个登录态（凭据在几秒内被清空），已自动回滚到切换前的账号"
                    .into(),
            );
        }
    }

    let mut outcome = outcome;
    if let Some(object) = outcome.as_object_mut() {
        object.insert("preservedAs".into(), preserved_as);
        object.insert("switched".into(), json!(true));
        object.insert("syncedSnapshot".into(), json!(synced));
        object.insert("probe".into(), probe);
        // 没重启就没做「冷启动是否接受这份登录态」的确认，前端据此提示
        object.insert("verified".into(), json!(restarted));
    }
    let _ = app.emit("account:switched", json!({ "id": id, "name": account.name }));
    Ok(outcome)
}

/// 切换后的自证：用目标账号的登录态请求一次额度接口。
///
/// 为什么要这一步：写入成功 ≠ 能用。快照可能已过期（token 废了但文件结构完好），
/// 只有上游认了才算真的切成功。失败不阻断切换，但要把原因带回前端。
async fn switch_probe(state: &AppState, account: &zs_core::store::Account) -> Value {
    let client = BillingClient::from_settings(&state.settings(), &state.paths);
    match client
        .query_account(state.store.decryptor(), account, &state.paths.logs_dir)
        .await
    {
        Ok(quota) => {
            let _ = state.store.save_quota(&account.id, quota, Some("ok"));
            json!({ "kind": "ok" })
        }
        Err(ZsError::TokenInvalid(code)) => {
            let _ = state.store.mark_token_expired(&account.id);
            json!({ "kind": "authFailed", "code": code })
        }
        Err(e) => json!({ "kind": "unknown", "message": e.to_string() }),
    }
}

#[tauri::command]
pub async fn account_rollback(app: AppHandle, state: State<'_, AppState>) -> CmdResult<Value> {
    let outcome = state.switcher.rollback(true).await.map_err(err)?;
    let _ = app.emit("account:switched", json!({ "rolledBack": true }));
    serde_json::to_value(&outcome).map_err(err)
}

/// 当前登录态指纹（解密失败给出可读错误）。
#[tauri::command]
pub fn login_state_fingerprint(state: State<'_, AppState>) -> CmdResult<Value> {
    match state.store.current_fingerprint() {
        Ok(Some(fp)) => Ok(serde_json::to_value(&fp).map_err(err)?),
        Ok(None) => Ok(Value::Null),
        Err(e) => Err(err(e)),
    }
}

// ---------------------------------------------------------------------------
// 额度
// ---------------------------------------------------------------------------

/// 触发一轮额度刷新（后台顺序执行，账号间 800ms 间隔），逐账号 emit quota:updated / quota:error。
/// `auto` = 由自动轮询触发：事件原样带回，前端据此对失败提示做冷却去重。
#[tauri::command]
pub async fn quota_refresh(
    app: AppHandle,
    state: State<'_, AppState>,
    ids: Option<Vec<String>>,
    auto: Option<bool>,
) -> CmdResult<usize> {
    let settings = state.settings();
    let client = BillingClient::from_settings(&settings, &state.paths);
    let accounts: Vec<zs_core::Account> = match ids {
        Some(ids) if !ids.is_empty() => ids
            .iter()
            .filter_map(|id| state.store.read_account(id))
            .collect(),
        _ => state.store.list_accounts(true).map_err(err)?,
    };
    let count = accounts.len();
    let auto = auto.unwrap_or(false);
    let app_handle = app.clone();
    let paths = state.paths.clone();
    tauri::async_runtime::spawn(async move {
        let store = Store::new(paths.clone());
        for account in accounts {
            if account.credentials.trim().is_empty() {
                continue;
            }
            let account_id = account.id.clone();
            // 额度请求也带账号自己的设备标识：多账号共用一台设备时，
            // 画像与领取链路保持一致（否则同一设备号会被上游关联）。
            let device_mid = account
                .virtual_device_mid
                .clone()
                .or_else(|| store.ensure_device_mid(&account_id).ok());
            let account_client = client.clone().with_device_mid(device_mid);
            match account_client
                .query_account(store.decryptor(), &account, &paths.logs_dir)
                .await
            {
                Ok(info) => {
                    // 落盘失败就不能发 quota:updated：前端会按磁盘上的旧数据重取，等于骗人说刷新成功
                    if let Err(e) = store.save_quota(&account_id, info.clone(), None) {
                        let _ = app_handle.emit(
                            "quota:error",
                            json!({ "accountId": account_id, "message": format!("额度已取到，但写入快照失败：{e}"), "auto": auto }),
                        );
                    } else {
                        let _ = app_handle.emit("quota:updated", json!({ "accountId": account_id, "quota": info, "auto": auto }));
                    }
                }
                Err(ZsError::TokenInvalid(_)) => {
                    // 状态写不进去就不带 code：前端会原样展示后端消息，把「过期」和「写入失败」一起说清楚
                    let (code, message) = match store.mark_token_expired(&account_id) {
                        // code 给前端按语言渲染；message 兜底
                        Ok(()) => ("tokenExpired", "Token 已过期，请重新登录后再抓取".to_string()),
                        Err(e) => ("", format!("Token 已过期，且账号状态写入失败：{e}")),
                    };
                    let _ = app_handle.emit(
                        "quota:error",
                        json!({
                            "accountId": account_id,
                            "code": code,
                            "message": message,
                            "auto": auto,
                        }),
                    );
                }
                Err(e) => {
                    let _ = app_handle.emit(
                        "quota:error",
                        json!({ "accountId": account_id, "message": e.to_string(), "auto": auto }),
                    );
                }
            }
            tokio::time::sleep(Duration::from_millis(800)).await;
        }
    });
    Ok(count)
}

/// 仪表盘汇总：当前账号 + 全部账号（含额度缓存）+ 统计 + 预测。
#[tauri::command]
pub fn quota_overview(state: State<'_, AppState>) -> CmdResult<Value> {
    let accounts = state.store.list_accounts_with_health(now_ms()).map_err(err)?;
    let fingerprint = state.store.current_fingerprint().map_err(err)?;
    let current_id = fingerprint.as_ref().map(|fp| fp.short_id.clone());
    let current = current_id
        .as_deref()
        .and_then(|id| accounts.iter().find(|account| account.id == id).cloned());

    // 「低额度账号」按设置里的阈值统计，不能写死一个数
    let summary = build_summary(&accounts, state.settings().low_quota_threshold_pct);
    let prediction = current
        .as_ref()
        .and_then(|account| account.quota.as_ref().and_then(|q| q.remaining).map(|remaining| (account, remaining)))
        .and_then(|(account, remaining)| {
            // 多取一天：当天还没过完，用量只是零头，由 predict_days 把今天剔掉
            let summary = state.store.read_daily_summary(8).ok()?;
            predict_days(&summary, &account.id, Some(remaining), &local_date_key(now_ms()))
        });

    Ok(json!({
        "fingerprint": fingerprint,
        "current": current,
        "accounts": accounts,
        "summary": summary,
        "prediction": prediction,
        "lastBackupFingerprint": state
            .switcher
            .read_last_backup_fingerprint(state.store.decryptor()),
    }))
}

fn build_summary(accounts: &[zs_core::Account], low_threshold_pct: f64) -> Value {
    let today_key = local_date_key(now_ms());
    let today: Option<f64> = accounts
        .iter()
        .filter_map(|a| a.today_used)
        .reduce(|a, b| a + b);
    let remaining: Option<f64> = accounts
        .iter()
        .filter_map(|a| a.quota.as_ref().and_then(|q| q.remaining))
        .reduce(|a, b| a + b);
    let low_count = accounts
        .iter()
        .filter(|a| {
            a.quota
                .as_ref()
                .and_then(|q| q.percent_used)
                .is_some_and(|used| 100.0 - used < low_threshold_pct)
        })
        .count();
    let expired_count = accounts
        .iter()
        .filter(|a| {
            matches!(
                a.session_health.as_ref().map(|h| h.status.as_str()),
                Some("expired" | "invalid")
            )
        })
        .count();
    let expiring_count = accounts
        .iter()
        .filter(|a| a.session_health.as_ref().map(|h| h.status.as_str()) == Some("expiring"))
        .count();
    json!({
        "todayKey": today_key,
        "today": today,
        "allRemaining": remaining,
        "lowCount": low_count,
        "expiredCount": expired_count,
        "expiringCount": expiring_count,
    })
}

/// 本地只读检测全部已存账号的登录态（解密 + ZCode 验收规则 + JWT 过期时间，零网络流量）。
#[tauri::command]
pub fn account_check_sessions(state: State<'_, AppState>) -> CmdResult<Value> {
    let accounts = state.store.list_accounts_with_health(now_ms()).map_err(err)?;
    let mut expired = 0usize;
    let mut expiring = 0usize;
    let mut invalid = 0usize;
    let mut items = Vec::with_capacity(accounts.len());
    for account in &accounts {
        match account.session_health.as_ref().map(|h| h.status.as_str()) {
            Some("expired") => expired += 1,
            Some("expiring") => expiring += 1,
            Some("invalid") => invalid += 1,
            _ => {}
        }
        items.push(json!({
            "id": account.id,
            "name": account.name,
            "sessionHealth": account.session_health,
        }));
    }
    Ok(json!({
        "checked": accounts.len(),
        "expired": expired,
        "expiring": expiring,
        "invalid": invalid,
        "accounts": items,
    }))
}

#[tauri::command]
pub fn usage_daily(state: State<'_, AppState>, days: Option<u32>) -> CmdResult<Value> {
    let days = days.unwrap_or(30).clamp(1, 120) as usize;
    let summary = state.store.read_daily_summary(days).map_err(err)?;
    let today_key = local_date_key(now_ms());
    let yesterday_key = local_date_key(now_ms() - 86_400_000);
    let today = state.store.read_daily_used(&today_key, None);
    let yesterday = state.store.read_daily_used(&yesterday_key, None);
    let week: Option<f64> = summary
        .iter()
        .rev()
        .take(7)
        .filter_map(|day| day.total)
        .reduce(|a, b| a + b);
    Ok(json!({
        "days": summary,
        "todayKey": today_key,
        "today": today,
        "yesterday": yesterday,
        "week": week,
    }))
}

// ---------------------------------------------------------------------------
// 设置
// ---------------------------------------------------------------------------

#[tauri::command]
pub fn settings_get(state: State<'_, AppState>) -> Settings {
    state.settings()
}

#[tauri::command]
pub fn settings_update(
    window: tauri::WebviewWindow,
    state: State<'_, AppState>,
    patch: Value,
) -> CmdResult<Settings> {
    let updated = state.update_settings(&patch).map_err(err)?;
    apply_window_transparency(&window, updated.transparency);
    Ok(updated)
}

/// 语言变更后重建托盘菜单（托盘是原生 UI，拿不到前端的响应式语言状态）。
/// 返回 true 表示托盘存在且菜单已重建。
#[tauri::command]
pub fn tray_refresh_language(app: AppHandle, state: State<'_, AppState>) -> bool {
    crate::set_tray_language(&app, &state.settings().language)
}

/// 查询可领活动（**只读**，不执行领取）。
///
/// 语义与参考实现一致：preview（常规）+ marketing/touch（活动弹窗）双通道合并；
/// 冷却期内不发上游请求（自动路径零流量），手动用 `force` 放行。
#[tauri::command]
pub async fn claim_refresh(
    state: State<'_, AppState>,
    id: Option<String>,
    force: Option<bool>,
) -> CmdResult<Value> {
    let context = claim_context(&state, id.as_deref())?;
    let account_id = context.account_id.clone();
    let cooling = zs_core::risk::is_cooling(&state.paths, &account_id);
    if cooling && !force.unwrap_or(false) {
        // 冷却是正常状态而不是故障：结构化返回剩余时间，界面按当前语言渲染
        return Ok(json!({
            "plans": [],
            "accountId": context.account_id,
            "accountName": context.account_name,
            "cooling": {
                "active": true,
                "remainingSecs": zs_core::risk::cooling_remaining_secs(&state.paths, &account_id),
            },
        }));
    }
    let client = claim_client(&state, &context);
    let (plans, diag) = zs_core::claim::collect_claimable(
        &client,
        state.store.decryptor(),
        &context.credentials,
        context.config.as_ref(),
        context.device_mid.as_deref(),
    )
    .await
    .map_err(|error| {
        zs_core::risk::observe_upstream_failure(&state.paths, &account_id, &error.to_string());
        err(error)
    })?;
    // 手动刷新的结果也进活动看板：自动领取据此立刻有候选，不必等下一轮探测
    scheduler::note_refreshed(&state, &account_id, &context.account_name, &plans);
    Ok(json!({
        "plans": plans,
        "diag": diag,
        "accountId": context.account_id,
        "accountName": context.account_name,
        "cooling": { "active": cooling, "remainingSecs": zs_core::risk::cooling_remaining_secs(&state.paths, &account_id) },
        "note": "effectiveAt=0 表示立即生效；null 表示上游未下发，需领取后确认",
    }))
}

/// 扫描全部已存账号的可领活动（只读），结果写进活动看板并返回待领清单，供「一键领取全部账号」依次发起。
#[tauri::command]
pub async fn claim_refresh_all(
    state: State<'_, AppState>,
    force: Option<bool>,
) -> CmdResult<Value> {
    let force = force.unwrap_or(false);
    let accounts = state.store.list_accounts_with_health(now_ms()).map_err(err)?;
    let claimed = state.store.claimed_plan_keys();
    let mut scanned = 0usize;
    let mut skipped = 0usize;
    let mut failed = 0usize;
    let mut items: Vec<Value> = Vec::new();

    for (idx, account) in accounts.iter().enumerate() {
        let unhealthy = matches!(
            account.session_health.as_ref().map(|h| h.status.as_str()),
            Some("expired" | "invalid")
        );
        if unhealthy || (!force && zs_core::risk::is_cooling(&state.paths, &account.id)) {
            skipped += 1;
            continue;
        }
        if idx > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
        let Ok(context) = claim_context(&state, Some(&account.id)) else {
            failed += 1;
            continue;
        };
        let client = claim_client(&state, &context);
        match zs_core::claim::collect_claimable(
            &client,
            state.store.decryptor(),
            &context.credentials,
            context.config.as_ref(),
            context.device_mid.as_deref(),
        )
        .await
        {
            Ok((plans, _)) => {
                scanned += 1;
                scheduler::note_refreshed(&state, &account.id, &account.name, &plans);
                for plan in plans {
                    let key = format!("{}:{}", account.id, plan.plan_id);
                    if claimed.contains(&key) {
                        continue;
                    }
                    items.push(json!({
                        "accountId": account.id,
                        "accountName": account.name,
                        "plan": plan,
                    }));
                }
            }
            Err(error) => {
                failed += 1;
                zs_core::risk::observe_upstream_failure(&state.paths, &account.id, &error.to_string());
                tracing::warn!(target: "activity", "批量扫描活动失败 account={} error={}", zs_core::activity::mask_id(&account.id), error);
            }
        }
    }

    Ok(json!({
        "scanned": scanned,
        "skipped": skipped,
        "failed": failed,
        "totalPlans": items.len(),
        "items": items,
    }))
}

/// 兼容旧前端：只返回套餐列表。
#[tauri::command]
pub async fn claim_preview(state: State<'_, AppState>, id: Option<String>) -> CmdResult<Value> {
    claim_refresh(state, id, Some(true)).await
}

/// 已生效/待生效套餐 + 本地领取历史（用于区分「没活动」与「已领取」）。
#[tauri::command]
pub async fn claim_current(state: State<'_, AppState>, id: Option<String>) -> CmdResult<Value> {
    let context = claim_context(&state, id.as_deref())?;
    let history = state
        .store
        .claim_history_for(&context.account_id, context.user_id.as_deref());
    // 冷却期只回本地历史，不再打上游（避免反复刷新击穿冷却）
    if zs_core::risk::is_cooling(&state.paths, &context.account_id) {
        return Ok(json!({ "plans": [], "history": history, "cooling": true }));
    }
    let client = claim_client(&state, &context);
    match zs_core::claim::active_plans(
        &client,
        state.store.decryptor(),
        &context.credentials,
        context.config.as_ref(),
        context.device_mid.as_deref(),
    )
    .await
    {
        Ok(plans) => Ok(json!({ "plans": plans, "history": history, "cooling": false })),
        Err(error) => {
            zs_core::risk::observe_upstream_failure(&state.paths, &context.account_id, &error.to_string());
            Ok(json!({ "plans": [], "history": history, "error": error.to_string() }))
        }
    }
}

/// 发起领取：校验套餐仍在可领列表 → 暂存上下文 → 前端就地弹出人机验证。
///
/// 验证界面在主窗口内以浮层呈现（不另开 WebView）。

#[tauri::command]
pub async fn claim_start(
    state: State<'_, AppState>,
    id: Option<String>,
    plan_id: String,
) -> CmdResult<Value> {
    begin_claim(&state, id.as_deref(), &plan_id)
        .await
        .map_err(|error| match error {
            BeginClaimError::PlanGone => {
                "该套餐当前不可领取（可能已领完或活动已下线），请刷新后重试".to_string()
            }
            BeginClaimError::Failed(message) => message,
        })
}

/// 发起领取失败的两种情况：套餐没了（调用方应把它从候选里摘掉），还是查询本身出问题。
pub(crate) enum BeginClaimError {
    PlanGone,
    Failed(String),
}

/// 发起领取的公共部分（手动与自动领取共用）：向上游确认套餐仍在可领列表，再暂存上下文。
pub(crate) async fn begin_claim(
    state: &AppState,
    id: Option<&str>,
    plan_id: &str,
) -> Result<Value, BeginClaimError> {
    let context = claim_context(state, id).map_err(BeginClaimError::Failed)?;
    let client = claim_client(state, &context);
    let (plans, _) = zs_core::claim::collect_claimable(
        &client,
        state.store.decryptor(),
        &context.credentials,
        context.config.as_ref(),
        context.device_mid.as_deref(),
    )
    .await
    .map_err(|error| BeginClaimError::Failed(error.to_string()))?;
    let plan = plans
        .iter()
        .find(|plan| plan.plan_id == plan_id)
        .ok_or(BeginClaimError::PlanGone)?;
    let plan_name = if plan.name.trim().is_empty() {
        plan.plan_id.clone()
    } else {
        plan.name.clone()
    };
    state.set_pending_claim(Some(crate::state::PendingClaim {
        account_id: context.account_id.clone(),
        account_name: context.account_name.clone(),
        plan_id: plan.plan_id.clone(),
        plan_name: plan_name.clone(),
        user_id: context.user_id,
        credentials: context.credentials,
        config: context.config,
        device_mid: context.device_mid,
    }));
    Ok(json!({
        "account": context.account_name,
        "plan": plan_name,
        "planId": plan.plan_id,
        "accountId": context.account_id,
    }))
}

/// 阿里云验证码配置（region / prefix / sceneId），用于加载官方 SDK。
#[tauri::command]
pub async fn claim_captcha_config(state: State<'_, AppState>) -> CmdResult<zs_core::claim::CaptchaConfig> {
    let client = zs_core::quota::BillingClient::from_settings(&state.settings(), &state.paths);
    Ok(zs_core::claim::captcha_config(&client).await)
}

/// 提交人机验证参数并领取。成功/失败都返回结构化载荷（失败不抛错，便于 UI 统一渲染）。
#[tauri::command]
pub async fn claim_captcha_submit(
    app: AppHandle,
    state: State<'_, AppState>,
    param: String,
    region: Option<String>,
) -> CmdResult<Value> {
    let pending = state
        .take_pending_claim()
        .ok_or_else(|| "没有待领取的套餐，请重新发起领取".to_string())?;
    let client = zs_core::quota::BillingClient::from_settings(&state.settings(), &state.paths)
        .with_device_mid(pending.device_mid.clone());
    let outcome = zs_core::claim::submit_claim(
        &client,
        state.store.decryptor(),
        zs_core::claim::ClaimSession {
            credentials: &pending.credentials,
            config: pending.config.as_ref(),
            mid: pending.device_mid.as_deref(),
        },
        &pending.plan_id,
        &param,
        region.as_deref(),
    )
    .await;

    let payload = match outcome {
        Ok(response) => {
            let ms = |key: &str| {
                response
                    .pointer(&format!("/data/plan/{key}"))
                    .and_then(Value::as_i64)
                    .map(|seconds| seconds.saturating_mul(1000))
            };
            let starts_at = ms("starts_at");
            let ends_at = ms("ends_at");
            let effective_at = response
                .pointer("/data/plan")
                .and_then(zs_core::claim::entitlements_effective_at);
            state.store.record_claim_history(zs_core::store::ClaimRecord {
                account_id: &pending.account_id,
                user_id: pending.user_id.as_deref(),
                plan_id: &pending.plan_id,
                plan_name: &pending.plan_name,
                starts_at,
                ends_at,
                effective_at,
            });
            json!({
                "ok": true,
                "accountId": pending.account_id,
                "accountName": pending.account_name,
                "planId": pending.plan_id,
                "planName": pending.plan_name,
                "startsAt": starts_at,
                "endsAt": ends_at,
                "effectiveAt": effective_at,
                "serverTime": response.pointer("/data/server_time").and_then(Value::as_i64)
                    .map(|seconds| seconds.saturating_mul(1000)),
            })
        }
        Err(error) => {
            zs_core::risk::observe_upstream_failure(&state.paths, &pending.account_id, &error.message);
            zs_core::claim::failure_payload(
                &pending.account_id,
                &pending.account_name,
                &pending.plan_name,
                &error,
            )
        }
    };
    scheduler::on_claim_finished(&app, &pending.account_id, &pending.plan_id, &payload);
    let _ = app.emit("claim://result", &payload);
    Ok(payload)
}

/// 取消领取（关闭验证浮层时调用）：丢弃暂存上下文，不留半截状态。
#[tauri::command]
pub fn claim_cancel(app: AppHandle, state: State<'_, AppState>) -> CmdResult<()> {
    // 取消的可能是自动发起的那一笔：按「需要人工」记一段冷却，
    // 否则浮层刚关上、下一分钟的检查又把它弹出来
    if let Some(pending) = state.take_pending_claim() {
        scheduler::on_claim_abandoned(&app, &pending.account_id, &pending.plan_id);
    }
    Ok(())
}

/// 探测 / 刷新发现的待领活动（已开始、未过期、本账号没领过），按账号列出。
/// 仪表盘的活动区只展示当前登录账号；其它账号上发现的活动靠这里给出，用户可以直接点「领取」。
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivityView {
    account_id: String,
    account_name: String,
    plan: zs_core::claim::ClaimablePlan,
    found_at: i64,
}

#[tauri::command]
pub fn activity_list(state: State<'_, AppState>) -> Vec<ActivityView> {
    let now = now_ms();
    let claimed = state.store.claimed_plan_keys();
    state.with_activity(|board| {
        board
            .open(&claimed, now)
            .into_iter()
            .map(|item| ActivityView {
                account_id: item.account_id.clone(),
                account_name: item.account_name.clone(),
                plan: item.plan.clone(),
                found_at: item.found_at,
            })
            .collect()
    })
}

/// 用户已经看过活动提醒（点开活动面板、手动点了领取）：撤掉托盘提示、停止闪烁。
#[tauri::command]
pub fn activity_tip_clear(app: AppHandle) -> bool {
    crate::set_activity_tip(&app, None);
    true
}

/// 领取上下文：指定账号用快照；不指定用当前登录态。
pub(crate) struct ClaimContext {
    pub(crate) account_id: String,
    pub(crate) account_name: String,
    pub(crate) user_id: Option<String>,
    pub(crate) credentials: Value,
    pub(crate) config: Option<Value>,
    pub(crate) device_mid: Option<String>,
}

pub(crate) fn claim_context(state: &AppState, id: Option<&str>) -> CmdResult<ClaimContext> {
    match id {
        Some(id) => {
            let account = state.store.read_account(id).ok_or("账号不存在")?;
            let credentials = serde_json::from_str::<Value>(&account.credentials)
                .map_err(|e| format!("快照 credentials 不是有效 JSON：{e}"))?;
            let config = account
                .config
                .as_deref()
                .and_then(|text| serde_json::from_str::<Value>(text).ok());
            let device_mid = state.store.ensure_device_mid(&account.id).ok();
            Ok(ClaimContext {
                account_id: account.id,
                account_name: account.name,
                user_id: Some(account.user_id),
                credentials,
                config,
                device_mid,
            })
        }
        None => {
            let credentials = zs_core::paths::read_json_file(&state.paths.credentials_file)
                .ok_or("读取登录态失败：请先登录 ZCode")?;
            let config = zs_core::paths::read_json_file(&state.paths.config_file);
            let fingerprint = state.store.current_fingerprint().map_err(err)?;
            Ok(ClaimContext {
                account_id: fingerprint
                    .as_ref()
                    .map(|fp| fp.short_id.clone())
                    .unwrap_or_else(|| "current".into()),
                account_name: fingerprint
                    .as_ref()
                    .map(|fp| {
                        fp.name
                            .clone()
                            .filter(|name| !name.trim().is_empty())
                            .or_else(|| fp.email.clone())
                            .unwrap_or_else(|| fp.label.clone())
                    })
                    .unwrap_or_else(|| "当前登录".into()),
                user_id: fingerprint.map(|fp| fp.user_id),
                credentials,
                config,
                device_mid: None,
            })
        }
    }
}

pub(crate) fn claim_client(state: &AppState, context: &ClaimContext) -> zs_core::quota::BillingClient {
    zs_core::quota::BillingClient::from_settings(&state.settings(), &state.paths)
        .with_device_mid(context.device_mid.clone())
}

/// 开机自启当前状态（读注册表 Run 键，不信任设置里的缓存值）。
#[tauri::command]
pub fn autostart_status() -> bool {
    zs_core::autostart::is_enabled()
}

/// 开关开机自启；返回写入后的真实状态，前端据此回显（避免「点了但没生效」的假象）。
#[tauri::command]
pub fn autostart_set(enable: bool) -> CmdResult<bool> {
    zs_core::autostart::set_enabled(enable).map_err(err)?;
    Ok(zs_core::autostart::is_enabled())
}

// ---------------------------------------------------------------------------
// 诊断
// ---------------------------------------------------------------------------

/// 版本诊断：我们上报的客户端版本是否落后于官方最新（落后时服务端可能不下发新活动）。
/// 缓存在保质期内就直接用；`force` 或缓存过期时重拉官方更新日志。
#[tauri::command]
pub async fn diag_version_check(state: State<'_, AppState>, force: Option<bool>) -> CmdResult<Value> {
    let reported = state.settings().client_app_version;
    let mut error = None;
    if force.unwrap_or(false) || zs_core::diag::version_cache_due(&state.paths) {
        if let Err(e) = zs_core::diag::refresh_latest_version(&state.paths).await {
            tracing::warn!("版本诊断：更新日志拉取失败：{e}");
            error = Some(e.to_string());
        }
    }
    let status = zs_core::diag::read_version_status(&state.paths, &reported);
    Ok(json!({ "status": status, "error": error }))
}

/// 导出诊断日志（脱敏后的 JSON）：活动刷不出来时用它自查或求助。用户取消返回 `{picked:false}`。
#[tauri::command]
pub async fn diag_export(app: AppHandle, state: State<'_, AppState>) -> CmdResult<Value> {
    let file_name = zs_core::diag::export_file_name(now_ms());
    let picked = app
        .dialog()
        .file()
        .add_filter("JSON", &["json"])
        .set_file_name(&file_name)
        .blocking_save_file();
    let Some(file) = picked else {
        return Ok(json!({ "picked": false }));
    };
    let path = file.into_path().map_err(err)?;
    let text = serde_json::to_string_pretty(&diag_snapshot(&state)).map_err(err)?;
    zs_core::paths::atomic_write(&path, &text).map_err(err)?;
    tracing::info!("诊断日志已导出：{}", path.display());
    Ok(json!({ "picked": true, "path": path.to_string_lossy() }))
}

/// 诊断快照的组装：环境、设置、账号状态、活动看板、探测节奏、领取历史、日志片段。
/// 只收排查要用的字段；账号名、套餐名这类上游文本过一遍 `scrub`，凭据只数个数、不取值。
fn diag_snapshot(state: &AppState) -> Value {
    let settings = state.settings();
    let paths = &state.paths;
    let scrub = zs_core::diag::scrub;

    let accounts: Vec<Value> = state
        .store
        .list_accounts(false)
        .unwrap_or_default()
        .iter()
        .map(|account| {
            let full = state.store.read_account(&account.id);
            let credentials = full
                .as_ref()
                .and_then(|full| serde_json::from_str::<Value>(&full.credentials).ok());
            let config = full
                .as_ref()
                .and_then(|full| full.config.as_deref())
                .and_then(|text| serde_json::from_str::<Value>(text).ok());
            let mut credential_kinds: Vec<String> = credentials
                .as_ref()
                .and_then(|value| value.as_object())
                .map(|object| object.keys().map(|key| zs_core::diag::credential_kind(key)).collect())
                .unwrap_or_default();
            credential_kinds.sort_unstable();
            credential_kinds.dedup();
            // 只数可用 token 的个数：值不离开内存，更不落进诊断文件
            let usable_tokens = credentials
                .as_ref()
                .map(|credentials| {
                    zs_core::fingerprint::token_candidates(state.store.decryptor(), credentials, config.as_ref()).len()
                })
                .unwrap_or(0);
            let cooling = zs_core::risk::is_cooling(paths, &account.id);
            json!({
                "id": zs_core::activity::mask_id(&account.id),
                "name": scrub(&account.name),
                "source": account.source,
                "tokenStatus": account.token_status,
                "quotaRefreshedAt": account.quota_refreshed_at,
                "cooling": cooling,
                "coolingRemainingSecs": if cooling { zs_core::risk::cooling_remaining_secs(paths, &account.id) } else { 0 },
                "credentialKinds": credential_kinds,
                "usableTokens": usable_tokens,
            })
        })
        .collect();

    let activities: Vec<Value> = state.with_activity(|board| {
        board
            .all()
            .iter()
            .map(|item| {
                json!({
                    "accountId": zs_core::activity::mask_id(&item.account_id),
                    "accountName": scrub(&item.account_name),
                    "planId": item.plan.plan_id,
                    "planName": scrub(&item.plan.name),
                    "effectiveAt": item.plan.effective_at,
                    "startsAt": item.plan.campaign.as_ref().and_then(|campaign| campaign.starts_at),
                    "endsAt": item.plan.campaign.as_ref().and_then(|campaign| campaign.ends_at),
                    "foundAt": item.found_at,
                })
            })
            .collect()
    });
    let probe = state.with_probe(|probe| {
        json!({
            "day": probe.day,
            "lastProbeAt": masked_map(&probe.last_at),
            "countsToday": masked_map(&probe.counts),
            "quietUntil": masked_map(&probe.quiet_until),
        })
    });
    let claim_history: Vec<Value> = zs_core::paths::read_json_file(&state.store.claim_history_file())
        .and_then(|value| value.as_array().cloned())
        .unwrap_or_default()
        .iter()
        .rev()
        .take(20)
        .map(|item| {
            let text = |key: &str| item.get(key).and_then(Value::as_str);
            json!({
                "accountId": text("accountId").map(zs_core::activity::mask_id),
                "planId": text("planId"),
                "planName": text("planName").map(scrub),
                "claimedAt": item.get("claimedAt"),
                "effectiveAt": item.get("effectiveAt"),
                "endsAt": item.get("endsAt"),
            })
        })
        .collect();

    json!({
        "generatedAt": now_ms(),
        "note": "已自动脱敏：不含任何凭据；日志片段分享前请再自行检查一遍",
        "app": {
            "version": env!("CARGO_PKG_VERSION"),
            "zcodeRunning": zs_core::switcher::default_backend().is_zcode_running(),
            "zcodeExe": zs_core::paths::resolve_zcode_exe(paths).map(|path| path.display().to_string()),
            "dataDir": paths.data_dir.display().to_string(),
        },
        "settings": {
            "autoPoll": settings.auto_poll,
            "pollIntervalMinutes": settings.poll_interval_minutes,
            "hotSwitch": settings.hot_switch,
            "activityProbe": settings.activity_probe,
            "autoClaim": settings.auto_claim,
            "claimAtEffective": settings.claim_at_effective,
            "clientAppVersion": settings.client_app_version,
            "language": settings.language,
        },
        "version": zs_core::diag::read_version_status(paths, &settings.client_app_version),
        "accounts": accounts,
        "activities": activities,
        "probe": probe,
        "claimHistory": claim_history,
        "logTail": zs_core::diag::log_tail(paths, 200),
    })
}

/// 「账号 → 值」映射输出到诊断文件时，账号只留前 4 个字符
fn masked_map<V: serde::Serialize>(entries: &std::collections::BTreeMap<String, V>) -> Value {
    entries
        .iter()
        .map(|(account_id, value)| (zs_core::activity::mask_id(account_id), json!(value)))
        .collect::<serde_json::Map<String, Value>>()
        .into()
}

// ---------------------------------------------------------------------------
// 备份 / 登录 / 窗口
// ---------------------------------------------------------------------------

#[tauri::command]
pub fn backup_export(
    state: State<'_, AppState>,
    path: String,
    passphrase: String,
    ids: Option<Vec<String>>,
) -> CmdResult<Value> {
    // 另存为对话框里用户可能把扩展名删掉：补回来，免得落盘一个没有后缀的文件
    let mut path = std::path::PathBuf::from(path);
    if path.extension().is_none() {
        path.set_extension("zbak");
    }
    let count = backup::export_backup(&state.store, &path, &passphrase, ids.as_deref()).map_err(err)?;
    Ok(json!({ "count": count, "path": path.to_string_lossy() }))
}

/// 弹系统「另存为」选备份文件存到哪里；用户取消返回 `{picked:false}`。
/// 应用只导出不导入，所以这里只有保存对话框、没有打开文件对话框。
#[tauri::command]
pub async fn backup_pick_path(app: AppHandle, default_name: Option<String>) -> CmdResult<Value> {
    let default_name = backup::backup_file_name(default_name.as_deref().unwrap_or(""));
    let picked = app
        .dialog()
        .file()
        .add_filter("zcode-switch backup", &["zbak"])
        .set_file_name(&default_name)
        .blocking_save_file();
    match picked {
        None => Ok(json!({ "picked": false })),
        Some(file) => {
            let path = file.into_path().map_err(err)?;
            Ok(json!({ "picked": true, "path": path.to_string_lossy() }))
        }
    }
}

#[tauri::command]
pub fn buddy_import(state: State<'_, AppState>, dir: Option<String>) -> CmdResult<backup::ImportSummary> {
    let dir = match dir {
        Some(dir) => std::path::PathBuf::from(dir),
        None => dirs_buddy_default()?,
    };
    backup::import_buddy(&state.store, &dir).map_err(err)
}

/// zcode-buddy 的默认数据目录（`%APPDATA%\zcode-buddy`）。APPDATA 缺失时报错，不能 panic。
fn dirs_buddy_default() -> CmdResult<std::path::PathBuf> {
    let base = std::env::var("APPDATA")
        .map_err(|_| "未配置 APPDATA 环境变量，请手动填写 zcode-buddy 数据目录".to_string())?;
    Ok(std::path::PathBuf::from(base).join("zcode-buddy"))
}

/// 弹系统「打开文件」选 ZCode.exe；用户取消返回 `{picked:false}`。选中后由界面调 `zcode_set_path` 保存。
#[tauri::command]
pub async fn zcode_pick_path(app: AppHandle) -> CmdResult<Value> {
    let picked = app.dialog().file().add_filter("ZCode", &["exe"]).blocking_pick_file();
    match picked {
        None => Ok(json!({ "picked": false })),
        Some(file) => {
            let path = file.into_path().map_err(err)?;
            Ok(json!({ "picked": true, "path": path.to_string_lossy() }))
        }
    }
}

/// 记住用户选的 ZCode.exe：文件必须真的存在，否则自动探测会被一个坏路径挡住。返回更新后的设置。
#[tauri::command]
pub fn zcode_set_path(state: State<'_, AppState>, path: String) -> CmdResult<Settings> {
    let path = std::path::PathBuf::from(path.trim());
    if !path.is_file() {
        return Err(format!("所选文件不存在：{}", path.display()));
    }
    state.update_settings(&json!({ "zcodeExe": path })).map_err(err)
}

/// 启动 ZCode：用设置里的路径，没设就自动探测；已在运行会报错。返回实际使用的程序路径。
#[tauri::command]
pub fn launch_zcode(state: State<'_, AppState>) -> CmdResult<String> {
    state.switcher.launch_zcode().map(|exe| exe.display().to_string()).map_err(err)
}

/// 浏览器登录添加：拉起 ZCode CLI login，进度经 login:progress 事件推送。
#[tauri::command]
pub async fn login_browser_add(app: AppHandle, state: State<'_, AppState>) -> CmdResult<Value> {
    let exe = zs_core::paths::resolve_zcode_exe(&state.paths).ok_or(
        "找不到 ZCode.exe：请在设置里填写程序路径，或先启动一次 ZCode 让它被自动识别".to_string(),
    )?;
    let app_handle = app.clone();
    let result = autologin::login_via_cli(&exe, None, autologin::LOGIN_TIMEOUT, move |event| {
        let _ = app_handle.emit("login:progress", &event);
    })
    .await
    .map_err(err)?;
    let store = Store::new(state.paths.clone());
    let (account, updated) = store.capture_current(None, true, Some("login")).map_err(err)?;
    Ok(json!({ "account": account, "updated": updated, "provider": result.provider }))
}

#[tauri::command]
pub fn window_minimize(window: tauri::WebviewWindow) -> CmdResult<()> {
    window.minimize().map_err(err)
}

#[tauri::command]
pub fn window_toggle_maximize(window: tauri::WebviewWindow) -> CmdResult<bool> {
    if window.is_maximized().map_err(err)? {
        window.unmaximize().map_err(err)?;
        Ok(false)
    } else {
        window.maximize().map_err(err)?;
        Ok(true)
    }
}

#[tauri::command]
pub fn window_close(window: tauri::WebviewWindow) -> CmdResult<()> {
    window.close().map_err(err)
}

/// 实时应用主窗口透明度（0 = 完全不透明，30 = 30% 透明；仅 Windows 通过 WS_EX_LAYERED 实现）。
#[tauri::command]
pub fn window_set_transparency(window: tauri::WebviewWindow, transparency: f64) -> CmdResult<()> {
    apply_window_transparency(&window, transparency);
    Ok(())
}

pub(crate) fn apply_window_transparency(window: &tauri::WebviewWindow, transparency_pct: f64) {
    let pct = if transparency_pct.is_finite() {
        transparency_pct.clamp(0.0, 45.0)
    } else {
        0.0
    };
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetWindowLongW, SetLayeredWindowAttributes, SetWindowLongW, GWL_EXSTYLE, LWA_ALPHA,
            WS_EX_LAYERED,
        };
        if let Ok(hwnd) = window.hwnd() {
            let hwnd = hwnd.0;
            let alpha = ((1.0 - pct / 100.0) * 255.0).round().clamp(140.0, 255.0) as u8;
            unsafe {
                let style = GetWindowLongW(hwnd, GWL_EXSTYLE);
                if (style & WS_EX_LAYERED as i32) == 0 {
                    SetWindowLongW(hwnd, GWL_EXSTYLE, style | WS_EX_LAYERED as i32);
                }
                SetLayeredWindowAttributes(hwnd, 0, alpha, LWA_ALPHA);
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (window, pct);
    }
}

#[tauri::command]
pub fn open_data_dir(state: State<'_, AppState>) -> CmdResult<()> {
    zs_core::shellopen::open_path(&state.paths.data_dir).map_err(err)
}

#[tauri::command]
pub fn open_external(url: String) -> CmdResult<()> {
    zs_core::shellopen::open_url(&url).map_err(err)
}
