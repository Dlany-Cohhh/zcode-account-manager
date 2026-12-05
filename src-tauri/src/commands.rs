//! Tauri 命令层：校验参数 → 调 zs-core → 结构化结果/事件。
//! 本层不放业务逻辑；错误统一转成中文消息字符串（前端 toast 直接展示）。

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_dialog::DialogExt;
use zs_core::backup;
use zs_core::gateway::{GatewayClient, GatewayStatus, GatewaySupervisor};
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
        "gatewayRoot": GatewaySupervisor::discover(state.settings().gateway.root_dir.as_deref())
            .map(|s| s.root_dir().display().to_string()),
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
        // 已是当前账号也要对齐网关池：应用重启或首次使用后网关可能还没这个账号
        spawn_gateway_sync(&app);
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
        let mut lost = false;
        for _ in 0..7 {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            if state.switcher.live_short_id().as_deref() != Some(account.id.as_str()) {
                lost = true;
                break;
            }
        }
        if lost {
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
    // 网关池跟随当前账号：登录态已落盘，导入由后台任务执行，失败只提示不打断
    spawn_gateway_sync(&app);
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
    // 回滚也换了登录态，网关池同样要跟上
    spawn_gateway_sync(&app);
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
    let accounts = state.store.list_accounts(false).map_err(err)?;
    let fingerprint = state.store.current_fingerprint().map_err(err)?;
    let current_id = fingerprint.as_ref().map(|fp| fp.short_id.clone());
    let current = current_id.as_deref().and_then(|id| state.store.read_account(id));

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
    json!({
        "todayKey": today_key,
        "today": today,
        "allRemaining": remaining,
        "lowCount": low_count,
    })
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
pub fn settings_update(state: State<'_, AppState>, patch: Value) -> CmdResult<Settings> {
    state.update_settings(&patch).map_err(err)
}

/// 语言变更后重建托盘菜单（托盘是原生 UI，拿不到前端的响应式语言状态）。
/// 返回 true 表示托盘存在且菜单已重建。
#[tauri::command]
pub fn tray_refresh_language(app: AppHandle, state: State<'_, AppState>) -> bool {
    crate::set_tray_language(&app, &state.settings().language)
}

/// 从网关库导入**可切换**账号：解密网关 enc:v1 令牌 → 用本机 ZCode 主密钥重加密 → 写快照。
///
/// 与 `gateway_db_snapshot` 的区别：那条命令只读元数据（不碰凭据），这条会读取
/// `data/secret.key` 与 `accounts.enc_tokens`，因此只在用户显式点击时调用；
/// **不改写网关库，也不写 ZCode 的 credentials.json**（真正写入发生在「切换」时）。
#[tauri::command]
pub fn gateway_import_accounts(state: State<'_, AppState>, root_dir: Option<String>) -> CmdResult<Value> {
    let override_dir = root_dir.or_else(|| state.settings().gateway.root_dir.clone());
    let supervisor = GatewaySupervisor::discover(override_dir.as_deref())
        .ok_or_else(|| "未找到本机网关安装，请在设置里指定网关根目录".to_string())?;
    let data_dir = supervisor.data_dir().to_path_buf();
    let report = zs_core::gatewayimport::import_from_gateway(&state.paths, &data_dir).map_err(err)?;
    Ok(json!({
        "dataDir": data_dir.display().to_string(),
        "imported": report.imported.iter().map(|a| json!({
            "id": a.id, "name": a.name, "provider": a.provider, "created": a.created,
        })).collect::<Vec<_>>(),
        "skipped": report.skipped.iter().map(|s| json!({
            "label": s.label, "reason": s.reason,
        })).collect::<Vec<_>>(),
    }))
}

/// 只读读取网关 SQLite：账号池元数据、余额、领卡记录。
///
/// **不碰凭据**（enc_tokens / device_mid / secret.key / cookies 都不读）；网关没装、
/// 库不存在、结构不符时一律返回 `available: false` + 原因，不抛错——这是展示性信息，
/// 不该让整页报错。`rootDir` 为空时按设置 → 自动探测。
#[tauri::command]
pub fn gateway_db_snapshot(state: State<'_, AppState>, root_dir: Option<String>) -> Value {
    let override_dir = root_dir
        .or_else(|| state.settings().gateway.root_dir.clone());
    let Some(supervisor) = GatewaySupervisor::discover(override_dir.as_deref()) else {
        return json!({ "available": false, "reason": "gateway-missing" });
    };
    let data_dir = supervisor.data_dir().to_path_buf();
    match zs_core::gatewaydb::read_snapshot(&data_dir) {
        Ok(Some(snapshot)) => match serde_json::to_value(snapshot) {
            Ok(mut value) => {
                value["available"] = json!(true);
                value
            }
            Err(e) => json!({ "available": false, "reason": err(e) }),
        },
        Ok(None) => json!({
            "available": false,
            "reason": "db-missing",
            "dataDir": data_dir.display().to_string(),
        }),
        Err(e) => json!({ "available": false, "reason": err(e) }),
    }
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
// 网关
// ---------------------------------------------------------------------------

fn supervisor_or_err(state: &AppState) -> CmdResult<GatewaySupervisor> {
    GatewaySupervisor::discover(state.settings().gateway.root_dir.as_deref())
        .ok_or_else(|| "未找到本机网关安装（可在设置里指定根目录）".into())
}

/// 网关进程不在时直接说「未运行」。ports.json 在网关退出后仍会留着，
/// 不先判进程就去读它，报出来的会是「连接失败」这种看不出原因的底层错误。
async fn ensure_gateway_running(supervisor: &GatewaySupervisor) -> CmdResult<()> {
    let status = supervisor.status().await;
    if status.running {
        return Ok(());
    }
    // 通用原因（「网关未运行」）下面本来就要说，只复述更具体的那些
    let reason = status
        .error
        .as_deref()
        .filter(|reason| *reason != zs_core::gateway::GATEWAY_NOT_RUNNING)
        .map(|reason| format!("（{reason}）"))
        .unwrap_or_default();
    Err(format!("网关未运行{reason}，请先在「API 网关」页启动"))
}

/// 本进程亲手拉起的网关 pid。supervisor 每条命令临时创建、不保存子进程句柄，
/// 「本应用托管」还是「接管外部实例」只能记在这里，由 gateway_status 回填进状态。
static APP_STARTED_GATEWAY: std::sync::Mutex<Option<u32>> = std::sync::Mutex::new(None);

fn started_gateway_pid() -> Option<u32> {
    *APP_STARTED_GATEWAY
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn remember_started_gateway(pid: Option<u32>) {
    *APP_STARTED_GATEWAY
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = pid;
}

/// 只有「进程在运行，且 pid 正是本进程拉起的那个」才算本应用托管。
fn with_app_managed(mut status: GatewayStatus) -> GatewayStatus {
    status.managed = status.running && status.pid == started_gateway_pid();
    status
}

async fn gateway_password(state: &AppState, supervisor: &GatewaySupervisor) -> CmdResult<String> {
    let configured = state.settings().gateway.admin_password;
    if !configured.is_empty() {
        return Ok(configured);
    }
    supervisor
        .read_admin_password_file()
        .ok_or_else(|| "管理密码未配置（设置或 data/admin-password.txt 均为空）".into())
}

/// 控制台登录：校验管理密码并持久化，供后续命令复用会话。
#[tauri::command]
pub async fn gateway_login(state: State<'_, AppState>, password: String) -> CmdResult<Value> {
    let password = password.trim().to_string();
    if password.is_empty() {
        return Err("管理密码不能为空".into());
    }
    let supervisor = supervisor_or_err(&state)?;
    ensure_gateway_running(&supervisor).await?;
    let ports = supervisor
        .read_ports()
        .ok_or_else(|| "网关未启动（无 ports.json）".to_string())?;
    let mut client = GatewayClient::new(ports.web_port, ports.gateway_port);
    client.login(&password).await.map_err(err)?;
    state
        .update_settings(&json!({ "gateway": { "adminPassword": password } }))
        .map_err(err)?;
    Ok(json!({ "ok": true }))
}

async fn gateway_client(state: &AppState) -> CmdResult<GatewayClient> {
    let supervisor = supervisor_or_err(state)?;
    ensure_gateway_running(&supervisor).await?;
    let ports = supervisor
        .read_ports()
        .ok_or_else(|| "网关未启动（无 ports.json）".to_string())?;
    let mut client = GatewayClient::new(ports.web_port, ports.gateway_port);
    let password = gateway_password(state, &supervisor).await?;
    client.login(&password).await.map_err(err)?;
    Ok(client)
}

/// 登录 → 执行 op → 401 时重登录重试一次。
async fn with_gateway<T, F>(state: &AppState, op: impl Fn(GatewayClient) -> F) -> CmdResult<T>
where
    T: Send + 'static,
    F: Future<Output = Result<T, ZsError>>,
{
    let client = gateway_client(state).await?;
    let mut result = op(client).await;
    if matches!(&result, Err(ZsError::GatewayUnauthorized)) {
        let client = gateway_client(state).await?;
        result = op(client).await;
    }
    result.map_err(err)
}

fn boxed<T: Send + 'static>(
    fut: impl Future<Output = Result<T, ZsError>> + Send + 'static,
) -> Pin<Box<dyn Future<Output = Result<T, ZsError>> + Send>> {
    Box::pin(fut)
}

/// 切换/回滚完成后把当前登录态同步进网关账号池（后台执行，不阻塞切换返回）。
///
/// 同步是「跟随」而不是「必须」：设置关了、网关没在运行，都静默跳过（这不是错误，不该弹提示）；
/// 网关在运行但导入失败（如管理密码失效）才发 `gateway:sync-failed`，成功发 `gateway:synced`。
/// 前端用 `gateway:synced` 在账号卡片标「网关已同步」，`gateway:accounts-changed` 刷新网关池表格。
fn spawn_gateway_sync(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let state = app.state::<AppState>();
        if !state.settings().gateway.sync_on_switch {
            return;
        }
        let Some(supervisor) = GatewaySupervisor::discover(state.settings().gateway.root_dir.as_deref()) else {
            return;
        };
        if !supervisor.status().await.running {
            return;
        }
        let account_id = state.switcher.live_short_id();
        let result = with_gateway(&state, |client| boxed(async move { client.import_local().await })).await;
        match result {
            Ok(value) => {
                let _ = app.emit("gateway:accounts-changed", json!({}));
                let _ = app.emit("gateway:synced", json!({
                    "accountId": account_id,
                    "imported": value.get("imported").cloned().unwrap_or(Value::Null),
                }));
            }
            Err(error) => {
                tracing::warn!("切换后同步网关失败：{error}");
                let _ = app.emit("gateway:sync-failed", json!({ "message": error.to_string() }));
            }
        }
    });
}

#[tauri::command]
pub async fn gateway_status(state: State<'_, AppState>) -> CmdResult<GatewayStatus> {
    let supervisor = supervisor_or_err(&state)?;
    let mut status = supervisor.status().await;
    // 「未运行」本身界面已经写了；通用原因不重复展示，只留更具体的那些（如 pid 被其他程序占用）
    if status.error.as_deref() == Some(zs_core::gateway::GATEWAY_NOT_RUNNING) {
        status.error = None;
    }
    Ok(with_app_managed(status))
}

#[tauri::command]
pub async fn gateway_start(app: AppHandle, state: State<'_, AppState>) -> CmdResult<GatewayStatus> {
    let supervisor = supervisor_or_err(&state)?;
    let mut supervisor = supervisor;
    let was_running = supervisor.status().await.running;
    let status = supervisor.start().await.map_err(err)?;
    // 只有这次确实是本应用 spawn 的才算「托管」；接管一个已在运行的外部实例不算
    if !was_running {
        remember_started_gateway(status.pid.filter(|_| status.running));
    }
    let _ = app.emit("gateway:status", json!({ "running": status.running, "version": status.version }));
    Ok(status)
}

/// 重启网关：先停后起。已在运行时 `gateway_start` 只会原样返回，所以「重启」必须是单独的命令。
#[tauri::command]
pub async fn gateway_restart(app: AppHandle, state: State<'_, AppState>) -> CmdResult<GatewayStatus> {
    let supervisor = supervisor_or_err(&state)?;
    let mut supervisor = supervisor;
    let status = supervisor.restart().await.map_err(err)?;
    remember_started_gateway(status.pid.filter(|_| status.running));
    let _ = app.emit("gateway:status", json!({ "running": status.running, "version": status.version }));
    Ok(status)
}

#[tauri::command]
pub async fn gateway_stop(app: AppHandle, state: State<'_, AppState>) -> CmdResult<()> {
    let supervisor = supervisor_or_err(&state)?;
    let mut supervisor = supervisor;
    supervisor.stop().await.map_err(err)?;
    remember_started_gateway(None);
    let _ = app.emit("gateway:status", json!({ "running": false }));
    Ok(())
}

/// 网关运行日志的最近若干行（已脱敏）。日志是落盘的，网关没在运行也能看。
#[tauri::command]
pub fn gateway_log_tail(state: State<'_, AppState>, lines: Option<u32>) -> CmdResult<Vec<String>> {
    let supervisor = supervisor_or_err(&state)?;
    let lines = lines.unwrap_or(120).clamp(1, 500) as usize;
    zs_core::gateway::log_tail(supervisor.data_dir(), lines).map_err(err)
}

#[tauri::command]
pub async fn gateway_accounts(state: State<'_, AppState>) -> CmdResult<Vec<zs_core::gateway::GatewayAccount>> {
    with_gateway(&state, |client| boxed(async move { client.accounts().await })).await
}

#[tauri::command]
pub async fn gateway_import_local(app: AppHandle, state: State<'_, AppState>) -> CmdResult<Value> {
    let result = with_gateway(&state, |client| boxed(async move { client.import_local().await })).await?;
    // 手动导入与切换后的自动同步发同一组事件，账号卡片的「网关已同步」状态两边一致
    let account_id = state.switcher.live_short_id();
    let _ = app.emit("gateway:accounts-changed", json!({}));
    let _ = app.emit("gateway:synced", json!({
        "accountId": account_id,
        "imported": result.get("imported").cloned().unwrap_or(Value::Null),
    }));
    Ok(result)
}

#[tauri::command]
pub async fn gateway_keys(state: State<'_, AppState>) -> CmdResult<Vec<zs_core::gateway::GatewayKey>> {
    with_gateway(&state, |client| boxed(async move { client.keys().await })).await
}

#[tauri::command]
pub async fn gateway_key_create(state: State<'_, AppState>, name: String) -> CmdResult<Value> {
    let name = name.trim().to_string();
    if name.is_empty() {
        return Err("密钥名称不能为空".into());
    }
    let key_name = name.clone();
    with_gateway(&state, |client| {
        let key_name = key_name.clone();
        boxed(async move { client.create_key(&key_name).await })
    })
    .await
}

#[tauri::command]
pub async fn gateway_key_delete(state: State<'_, AppState>, id: String) -> CmdResult<()> {
    let key_id = id.clone();
    with_gateway(&state, |client| {
        let key_id = key_id.clone();
        boxed(async move { client.delete_key(&key_id).await })
    })
    .await
}

#[tauri::command]
pub async fn gateway_usage(state: State<'_, AppState>, hours: Option<u32>) -> CmdResult<Value> {
    let hours = hours.unwrap_or(24).clamp(1, 720);
    with_gateway(&state, |client| boxed(async move { client.usage_stats(hours).await })).await
}

/// /v1/models（Bearer 用网关密钥，不用管理密码）。
#[tauri::command]
pub async fn gateway_models(state: State<'_, AppState>) -> CmdResult<Vec<String>> {
    let api_key = state.settings().gateway.gateway_key;
    if api_key.trim().is_empty() {
        return Err("网关密钥未配置（设置 → API 网关）".into());
    }
    let supervisor = supervisor_or_err(&state)?;
    ensure_gateway_running(&supervisor).await?;
    let ports = supervisor.read_ports().ok_or("网关未启动（无 ports.json）")?;
    let client = GatewayClient::new(ports.web_port, ports.gateway_port);
    client.models(&api_key).await.map_err(err)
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
    let gateway = match GatewaySupervisor::discover(state.settings().gateway.root_dir.as_deref()) {
        Some(supervisor) => Some(supervisor.status().await),
        None => None,
    };
    let text = serde_json::to_string_pretty(&diag_snapshot(&state, gateway.as_ref())).map_err(err)?;
    zs_core::paths::atomic_write(&path, &text).map_err(err)?;
    tracing::info!("诊断日志已导出：{}", path.display());
    Ok(json!({ "picked": true, "path": path.to_string_lossy() }))
}

/// 诊断快照的组装：环境、设置、账号状态、活动看板、探测节奏、领取历史、日志片段。
/// 只收排查要用的字段；账号名、套餐名这类上游文本过一遍 `scrub`，凭据只数个数、不取值。
fn diag_snapshot(state: &AppState, gateway: Option<&GatewayStatus>) -> Value {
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
            "gateway": {
                "autoStart": settings.gateway.auto_start,
                "rootDir": settings.gateway.root_dir,
                "hasAdminPassword": !settings.gateway.admin_password.is_empty(),
                "hasGatewayKey": !settings.gateway.gateway_key.is_empty(),
            },
        },
        "version": zs_core::diag::read_version_status(paths, &settings.client_app_version),
        "accounts": accounts,
        "activities": activities,
        "probe": probe,
        "claimHistory": claim_history,
        "gateway": gateway.map(|status| json!(status)),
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

/// 通过网关的 OAuth 授权流程添加账号。
///
/// 登录在**浏览器**里完成，回调由网关自己接（`zcode://oauth/callback`），本应用不碰 code/token：
/// 只发起流程、打开授权页、轮询状态；成功后只把本次授权新增 / 刷新的网关账号落成快照，
/// 不会把用户已在应用里删掉、但网关里还留着的账号重新同步回来。
#[tauri::command]
pub async fn gateway_oauth_login(
    app: AppHandle,
    state: State<'_, AppState>,
    provider: Option<String>,
) -> CmdResult<Value> {
    let mut supervisor = supervisor_or_err(&state)?;
    if !supervisor.status().await.running {
        let status = supervisor.start().await.map_err(err)?;
        remember_started_gateway(status.pid.filter(|_| status.running));
    }
    let data_dir = supervisor.data_dir().to_path_buf();
    // 授权前记下网关账号池的令牌指纹；成功后只导入本次新增 / 刷新的账号，
    // 避免把用户在应用里删掉、但网关里还留着的账号又全量同步回来。
    let before = zs_core::gatewayimport::gateway_token_snapshot(&data_dir).ok();
    let provider = provider.unwrap_or_else(|| "zai".into());
    let flow = with_gateway(&state, |client| {
        let provider = provider.clone();
        boxed(async move { client.oauth_start(&provider).await })
    })
    .await?;
    let flow_id = flow
        .get("flow_id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or("网关未返回 flow_id（网关版本可能不兼容）")?;
    let url = flow
        .get("authorize_url")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or("网关未返回授权链接（网关版本可能不兼容）")?;
    zs_core::shellopen::open_url(&url).map_err(err)?;
    let _ = app.emit(
        "login:progress",
        json!({ "message": "已在浏览器打开授权页，请完成登录（完成后本窗口会自动继续）" }),
    );

    let deadline = std::time::Instant::now() + Duration::from_secs(300);
    let mut last = String::new();
    loop {
        if std::time::Instant::now() > deadline {
            let _ = with_gateway(&state, |client| {
                let id = flow_id.clone();
                boxed(async move { client.oauth_cancel(&id).await })
            })
            .await;
            return Err("等待授权超时（5 分钟），已取消本次登录".into());
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        let status = with_gateway(&state, |client| {
            let id = flow_id.clone();
            boxed(async move { client.oauth_status(&id).await })
        })
        .await?;
        let now = status.get("status").and_then(Value::as_str).unwrap_or("pending").to_string();
        if now != last {
            last = now.clone();
            let _ = app.emit("login:progress", json!({ "message": oauth_progress_text(&now) }));
        }
        match now.as_str() {
            "done" => break,
            "cancelled" => return Err("授权已取消，未添加账号".to_string()),
            "failed" | "expired" => {
                let reason = status
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                return Err(if reason.is_empty() {
                    format!("授权未完成（{}）", oauth_progress_text(&now))
                } else {
                    format!("授权失败：{reason}")
                });
            }
            _ => {}
        }
    }

    let report = zs_core::gatewayimport::import_changed_since(&state.paths, &data_dir, before.as_ref()).map_err(err)?;
    Ok(json!({
        "provider": provider,
        "imported": report.imported.iter().map(|a| json!({
            "id": a.id, "name": a.name, "provider": a.provider, "created": a.created,
        })).collect::<Vec<_>>(),
        "skipped": report.skipped.iter().map(|s| json!({
            "label": s.label, "reason": s.reason,
        })).collect::<Vec<_>>(),
    }))
}

fn oauth_progress_text(status: &str) -> &'static str {
    match status {
        "pending" => "等待在浏览器中完成授权…",
        "done" => "授权完成，正在导入账号…",
        "expired" => "授权已过期，请重新发起",
        "cancelled" => "授权已取消",
        "failed" => "授权失败",
        _ => "授权进行中…",
    }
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

#[tauri::command]
pub fn open_data_dir(state: State<'_, AppState>) -> CmdResult<()> {
    zs_core::shellopen::open_path(&state.paths.data_dir).map_err(err)
}

#[tauri::command]
pub fn open_external(url: String) -> CmdResult<()> {
    zs_core::shellopen::open_url(&url).map_err(err)
}
