//! 上游风控（3012 / unusual activity）退避状态机。
//!
//! 参数取自 zcode2api 的实测结论：3012 是频道级瞬时频控，数小时自愈——不能硬禁用，
//! 用指数退避 + 7 天窗口衰减；冷却到期自动恢复，无需人工介入。
//!
//! 纪律：冷却期内**自动路径零上游流量**（额度刷新 / 活动刷新 / 自动领取直接拒绝），
//! 手动操作是用户显式意图，放行。

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde_json::{json, Map, Value};

use crate::paths::{atomic_write, read_json_file, Paths};

const STRIKE_WINDOW_MS: i64 = 7 * 24 * 3600 * 1000;
const COOLING_BASE_MS: i64 = 900 * 1000;
const COOLING_CAP_MS: i64 = 24 * 3600 * 1000;
const STRIKE_ESCALATE: usize = 4;

fn risk_file(paths: &Paths) -> PathBuf {
    paths.store_dir().join("risk-state.json")
}

fn now_ms() -> i64 {
    crate::store::now_ms()
}

fn read_state(paths: &Paths) -> BTreeMap<String, Value> {
    read_json_file(&risk_file(paths))
        .and_then(|value| {
            value.as_object().map(|map| {
                map.iter()
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect()
            })
        })
        .unwrap_or_default()
}

fn write_state(paths: &Paths, state: &BTreeMap<String, Value>) {
    let mut ordered = Map::new();
    for (key, value) in state {
        ordered.insert(key.clone(), value.clone());
    }
    let _ = atomic_write(&risk_file(paths), &Value::Object(ordered).to_string());
}

fn strikes_within_window(entry: &Value, now: i64) -> Vec<i64> {
    entry
        .get("strikes")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_i64)
                .filter(|at| now - *at <= STRIKE_WINDOW_MS)
                .collect()
        })
        .unwrap_or_default()
}

fn cooling_until(entry: &Value) -> i64 {
    entry.get("coolingUntil").and_then(Value::as_i64).unwrap_or(0)
}

/// 账号当前是否处于风控冷却中。
pub fn is_cooling(paths: &Paths, account_id: &str) -> bool {
    read_state(paths)
        .get(account_id)
        .map(|entry| cooling_until(entry) > now_ms())
        .unwrap_or(false)
}

/// 冷却剩余秒数（未冷却为 0），供提示文案使用。
pub fn cooling_remaining_secs(paths: &Paths, account_id: &str) -> i64 {
    read_state(paths)
        .get(account_id)
        .map(|entry| (cooling_until(entry) - now_ms()).max(0) / 1000)
        .unwrap_or(0)
}

/// 记录一次风控命中：7 天窗口内累计，指数退避（900s × 2ⁿ⁻¹，封顶 24h），
/// 窗口内累计 4 次直接升级为 24h 长冷却。
pub fn record_strike(paths: &Paths, account_id: &str) {
    if account_id.trim().is_empty() {
        return;
    }
    let mut state = read_state(paths);
    let now = now_ms();
    let entry = state.get(account_id).cloned().unwrap_or(Value::Null);
    let mut strikes = strikes_within_window(&entry, now);
    strikes.push(now);
    let count = strikes.len();
    let cooling = if count >= STRIKE_ESCALATE {
        COOLING_CAP_MS
    } else {
        (COOLING_BASE_MS << (count - 1).min(16)).min(COOLING_CAP_MS)
    };
    state.insert(
        account_id.to_string(),
        json!({ "strikes": strikes, "coolingUntil": now + cooling }),
    );
    write_state(paths, &state);
    tracing::info!(
        account = account_id,
        count,
        cooling_secs = cooling / 1000,
        "上游风控命中，进入退避"
    );
}

/// 上游错误观测：**只**命中风控特征才记 strike（网络抖动不误伤）。
pub fn observe_upstream_failure(paths: &Paths, account_id: &str, message: &str) {
    let lower = message.to_lowercase();
    let hit = message.contains("3012")
        || lower.contains("unusual activity")
        || message.contains("风控")
        || lower.contains("risk control");
    if hit {
        record_strike(paths, account_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_paths(tag: &str) -> (tempfile::TempDir, Paths) {
        let dir = tempfile::tempdir().unwrap();
        let mut paths = Paths::resolve();
        paths.data_dir = dir.path().join(tag);
        (dir, paths)
    }

    #[test]
    fn strike_backoff_escalates() {
        let (_dir, paths) = temp_paths("escalate");
        let account = "a1";
        assert!(!is_cooling(&paths, account));
        record_strike(&paths, account);
        let first = cooling_remaining_secs(&paths, account);
        assert!(first > 800 && first <= 900, "首次 ~900s，实际 {first}");
        record_strike(&paths, account);
        let second = cooling_remaining_secs(&paths, account);
        assert!(second > 1700 && second <= 1800, "第二次 ~1800s，实际 {second}");
        record_strike(&paths, account);
        record_strike(&paths, account);
        let fourth = cooling_remaining_secs(&paths, account);
        assert!(fourth > 23 * 3600, "第四次升级 24h，实际 {fourth}");
    }

    #[test]
    fn observe_filters_non_risk_messages() {
        let (_dir, paths) = temp_paths("filter");
        observe_upstream_failure(&paths, "a2", "HTTP 500: internal error");
        assert!(!is_cooling(&paths, "a2"), "普通 500 不该记 strike");
        observe_upstream_failure(&paths, "a2", "provider_code=3012 unusual activity");
        assert!(is_cooling(&paths, "a2"));
    }

    #[test]
    fn cooling_expires() {
        let (_dir, paths) = temp_paths("decay");
        record_strike(&paths, "a3");
        // 手工把状态推到 8 天前：窗口外冷却必须自动恢复
        let mut state = read_state(&paths);
        let old = now_ms() - 8 * 24 * 3600 * 1000;
        state.insert("a3".into(), json!({ "strikes": [old], "coolingUntil": old }));
        write_state(&paths, &state);
        assert!(!is_cooling(&paths, "a3"));
        record_strike(&paths, "a3");
        let secs = cooling_remaining_secs(&paths, "a3");
        assert!(secs > 800 && secs <= 900, "旧 strike 已衰减，应重新从 900s 起算，实际 {secs}");
    }
}
