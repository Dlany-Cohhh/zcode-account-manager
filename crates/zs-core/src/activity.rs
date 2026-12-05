//! 活动探测 / 自动领取的排程策略：纯函数 + 可落盘的状态，不带定时器、不发请求。
//! 定时与网络在外壳层（`src-tauri/src/scheduler.rs`）。
//!
//! 节奏照参考项目 wjsqqj/zcode-switch：
//! - 活跃时段（16:00–次日 12:00）每 20–25 分钟探一轮，低活跃时段（12:00–16:00）每小时一轮；
//! - 每轮最多探 2 个账号；同一账号两次探测间隔 ≥ 60 分钟；当日每账号最多 20 次，超限后间隔拉到 3 小时；
//! - 探到有效期内活动的账号静默到活动结束，不再重复请求；没有可探账号时 5 分钟后复查；
//! - 自动领取只认「已开始、未过期、本账号没领过、不在失败冷却里」的活动；
//!   到点领取还要求权益已到生效时间。

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::claim::ClaimablePlan;

/// 活跃时段两轮探测的基础间隔
pub const PROBE_BASE_MS: i64 = 20 * 60_000;
/// 活跃时段间隔之外再随机加 0 到这么长，避免「每 20 分钟整点发包」的规律
pub const PROBE_JITTER_MS: i64 = 5 * 60_000;
/// 低活跃时段（12:00–16:00）两轮探测的间隔
pub const PROBE_LOW_WINDOW_MS: i64 = 60 * 60_000;
/// 同一账号两次探测的最小间隔
pub const PROBE_ACCOUNT_GAP_MS: i64 = 60 * 60_000;
/// 当日次数用完后的最小间隔（不是停探，只是拉长）
pub const PROBE_LOW_GAP_MS: i64 = 3 * 60 * 60_000;
pub const PROBE_PER_ACCOUNT_DAILY: u32 = 20;
pub const PROBE_MAX_ACCOUNTS_PER_ROUND: usize = 2;
/// 这一轮没有可探的账号：隔多久再看一次
pub const PROBE_IDLE_RETRY_MS: i64 = 5 * 60_000;
/// 自动领取失败后，同一活动多久内不再自动发起
pub const CLAIM_RETRY_MS: i64 = 10 * 60_000;
/// 验证码被拒 / 需要人机交互 / 用户关掉了验证浮层：拉长到 1 小时，避免反复弹验证码
pub const CLAIM_CHALLENGE_HOLD_MS: i64 = 60 * 60_000;
/// 1005（名额用完）但上游没给下一期时间：等这么久再看
pub const CLAIM_QUOTA_WAIT_MS: i64 = 60 * 60_000;
/// 终态失败或已领取：不再自动发起
pub const CLAIM_FOREVER_MS: i64 = i64::MAX;

/// 探测节奏状态：每个账号上次探测时间与当日次数（按本地日期清零）
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ProbeState {
    /// `counts` 所属的本地日期（YYYY-MM-DD）
    pub day: String,
    pub last_at: BTreeMap<String, i64>,
    pub counts: BTreeMap<String, u32>,
    /// 账号 → 静默截止时刻：探到有效期内活动的账号，到活动结束前不再探测
    pub quiet_until: BTreeMap<String, i64>,
}

/// 探测 / 手动刷新发现的可领活动，自动领取的候选来源
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FoundActivity {
    pub account_id: String,
    pub account_name: String,
    pub plan: ClaimablePlan,
    pub found_at: i64,
}

/// 一次自动领取的结局，决定这个活动之后多久不再自动发起
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimOutcome {
    Success,
    /// 1001~1004：套餐下线 / 已领 / 不符条件，重试没有意义
    TerminalFailure,
    /// 1005：本期名额用完。上游给了下一期时间就等到那时，没给就等一小时
    QuotaExhausted {
        next_at: Option<i64>,
    },
    /// 风控人机校验、验证码被拒，或用户关掉了验证浮层
    Challenge,
    TransientFailure,
}

/// 结构化失败载荷（`claim::failure_payload` 的字段）→ 结局分类
pub fn classify_failure(
    code: i64,
    next_at: Option<i64>,
    terminal: bool,
    challenge: bool,
) -> ClaimOutcome {
    if terminal {
        if code == 1005 {
            ClaimOutcome::QuotaExhausted { next_at }
        } else {
            ClaimOutcome::TerminalFailure
        }
    } else if challenge || code == 3007 {
        ClaimOutcome::Challenge
    } else {
        ClaimOutcome::TransientFailure
    }
}

/// 本地小时是否落在低活跃时段（12:00–16:00）
pub fn is_low_window(local_hour: u32) -> bool {
    (12..16).contains(&local_hour)
}

/// 两次探测之间的等待：有可探账号时按时段排，没有就 5 分钟后复查。
/// `jitter_ms` 由调用方给随机数；超出范围的值截到 `[0, PROBE_JITTER_MS]`。
pub fn next_probe_delay_ms(had_targets: bool, local_hour: u32, jitter_ms: i64) -> i64 {
    if !had_targets {
        return PROBE_IDLE_RETRY_MS;
    }
    if is_low_window(local_hour) {
        PROBE_LOW_WINDOW_MS
    } else {
        PROBE_BASE_MS + jitter_ms.clamp(0, PROBE_JITTER_MS)
    }
}

impl ProbeState {
    /// 换了日期就清零当日计数
    pub fn roll_day(&mut self, today: &str) {
        if self.day != today {
            self.day = today.to_string();
            self.counts.clear();
        }
    }

    pub fn note_probe(&mut self, account_id: &str, at_ms: i64) {
        *self.last_at.entry(account_id.to_string()).or_insert(0) = at_ms;
        *self.counts.entry(account_id.to_string()).or_insert(0) += 1;
    }

    pub fn quiet_until(&mut self, account_id: &str, until_ms: i64) {
        self.quiet_until.insert(account_id.to_string(), until_ms);
    }

    /// 这一轮允许探测的账号：已过间隔、当日没探得太密、不在静默期。顺序与传入一致，抽样交给调用方。
    pub fn eligible<'a>(
        &self,
        account_ids: impl IntoIterator<Item = &'a str>,
        now_ms: i64,
    ) -> Vec<&'a str> {
        account_ids
            .into_iter()
            .filter(|account_id| {
                let last = self.last_at.get(*account_id).copied().unwrap_or(0);
                let count = self.counts.get(*account_id).copied().unwrap_or(0);
                let gap = if count >= PROBE_PER_ACCOUNT_DAILY {
                    PROBE_LOW_GAP_MS
                } else {
                    PROBE_ACCOUNT_GAP_MS
                };
                now_ms.saturating_sub(last) >= gap
                    && self.quiet_until.get(*account_id).copied().unwrap_or(0) <= now_ms
            })
            .collect()
    }
}

/// 「账号:套餐」键，领取历史与失败冷却共用这个口径
pub fn activity_key(account_id: &str, plan_id: &str) -> String {
    format!("{account_id}:{plan_id}")
}

/// 活动是否「已开始且未过期」。开始时间优先取活动的 starts_at，没有就用权益生效时间；
/// 上游没给时间的一律当作已开始 / 未过期（不替上游做判断）。
pub fn is_open(plan: &ClaimablePlan, now_ms: i64) -> bool {
    let started = plan
        .campaign
        .as_ref()
        .and_then(|campaign| campaign.starts_at)
        .or(plan.effective_at)
        .filter(|at| *at > 0)
        .is_none_or(|at| at <= now_ms);
    let not_expired = plan
        .campaign
        .as_ref()
        .and_then(|campaign| campaign.ends_at)
        .is_none_or(|at| at > now_ms);
    started && not_expired
}

/// 权益是否已到生效时间：`0` = 立即生效。上游没下发生效时间时返回 false（不知道到没到点）。
pub fn is_effective_now(plan: &ClaimablePlan, now_ms: i64) -> bool {
    matches!(plan.effective_at, Some(at) if at == 0 || at <= now_ms)
}

/// 自动领取的准入：已开始、未过期、本账号没领过、不在失败冷却里。
///
/// `only_when_effective`（到点领取）还要求权益已到生效时间。
pub fn auto_claim_targets<'a>(
    found: &'a [FoundActivity],
    claimed: &HashSet<String>,
    holds: &BTreeMap<String, i64>,
    now_ms: i64,
    only_when_effective: bool,
) -> Vec<&'a FoundActivity> {
    found
        .iter()
        .filter(|item| {
            let key = activity_key(&item.account_id, &item.plan.plan_id);
            if claimed.contains(&key) || holds.get(&key).copied().unwrap_or(0) > now_ms {
                return false;
            }
            is_open(&item.plan, now_ms)
                && (!only_when_effective || is_effective_now(&item.plan, now_ms))
        })
        .collect()
}

/// 一次自动领取结束后，这个「账号:套餐」在返回的时刻之前不再自动发起
pub fn hold_until(outcome: ClaimOutcome, now_ms: i64) -> i64 {
    match outcome {
        ClaimOutcome::Success | ClaimOutcome::TerminalFailure => CLAIM_FOREVER_MS,
        // 名额用完：上游给了下一期时间就等到那时；给的时间已经过了 / 没给，就等一小时
        ClaimOutcome::QuotaExhausted { next_at } => match next_at {
            Some(at) if at > now_ms => at,
            _ => now_ms.saturating_add(CLAIM_QUOTA_WAIT_MS),
        },
        ClaimOutcome::Challenge => now_ms.saturating_add(CLAIM_CHALLENGE_HOLD_MS),
        ClaimOutcome::TransientFailure => now_ms.saturating_add(CLAIM_RETRY_MS),
    }
}

fn is_unclaimed_open(item: &FoundActivity, claimed: &HashSet<String>, now_ms: i64) -> bool {
    !claimed.contains(&activity_key(&item.account_id, &item.plan.plan_id))
        && is_open(&item.plan, now_ms)
}

/// 运行期活动看板（内存态，不落盘）：探测到的可领活动、本会话提醒过的、自动领取的冷却。
///
/// 重启后由第一轮探测重建。可领活动的提醒按**会话**去重：没领的活动下次启动还会再提醒一次，
/// 而不是第一次见过之后就永远沉默。
#[derive(Debug, Default)]
pub struct ActivityBoard {
    found: Vec<FoundActivity>,
    notified: HashSet<String>,
    /// 「账号:套餐」→ 不再自动发起的截止时刻
    holds: BTreeMap<String, i64>,
}

impl ActivityBoard {
    /// 用一次探测 / 刷新的结果整组替换该账号的可领活动
    pub fn replace_account(&mut self, account_id: &str, items: Vec<FoundActivity>) {
        self.found.retain(|item| item.account_id != account_id);
        self.found.extend(items);
    }

    /// 某个活动领到了 / 下线了：从看板摘掉
    pub fn remove(&mut self, account_id: &str, plan_id: &str) {
        self.found
            .retain(|item| !(item.account_id == account_id && item.plan.plan_id == plan_id));
    }

    /// 当前「已开始、未过期、本账号没领过」的活动
    pub fn open(&self, claimed: &HashSet<String>, now_ms: i64) -> Vec<&FoundActivity> {
        self.found
            .iter()
            .filter(|item| is_unclaimed_open(item, claimed, now_ms))
            .collect()
    }

    /// 看板上的全部活动（含未开始、已领取、已过期的）：诊断导出用
    pub fn all(&self) -> &[FoundActivity] {
        &self.found
    }

    /// 本会话还没提醒过的新活动；取出即记为已提醒
    pub fn take_new(&mut self, claimed: &HashSet<String>, now_ms: i64) -> Vec<FoundActivity> {
        let fresh: Vec<FoundActivity> = self
            .found
            .iter()
            .filter(|item| {
                is_unclaimed_open(item, claimed, now_ms)
                    && !self
                        .notified
                        .contains(&activity_key(&item.account_id, &item.plan.plan_id))
            })
            .cloned()
            .collect();
        self.notified.extend(
            fresh
                .iter()
                .map(|item| activity_key(&item.account_id, &item.plan.plan_id)),
        );
        fresh
    }

    /// 手动刷新看到的活动直接记为已提醒：用户正看着列表，不必再闪托盘
    pub fn mark_notified(&mut self, account_id: &str) {
        let keys: Vec<String> = self
            .found
            .iter()
            .filter(|item| item.account_id == account_id)
            .map(|item| activity_key(&item.account_id, &item.plan.plan_id))
            .collect();
        self.notified.extend(keys);
    }

    pub fn auto_claim_targets(
        &self,
        claimed: &HashSet<String>,
        now_ms: i64,
        only_when_effective: bool,
    ) -> Vec<&FoundActivity> {
        auto_claim_targets(
            &self.found,
            claimed,
            &self.holds,
            now_ms,
            only_when_effective,
        )
    }

    pub fn hold(&mut self, account_id: &str, plan_id: &str, until_ms: i64) {
        self.holds
            .insert(activity_key(account_id, plan_id), until_ms);
    }
}

/// 探到带结束时间的活动时，该账号静默到什么时候：取最晚的结束时间；没有未结束的活动返回 None。
pub fn quiet_until_for(items: &[FoundActivity], now_ms: i64) -> Option<i64> {
    items
        .iter()
        .filter_map(|item| {
            item.plan
                .campaign
                .as_ref()
                .and_then(|campaign| campaign.ends_at)
        })
        .filter(|ends_at| *ends_at > now_ms)
        .max()
}

/// 托盘菜单与提醒用的摘要：按套餐名归并，语言中立的紧凑写法（托盘菜单分中英两种语言）。
/// 如「GLM 体验礼包 ×2 / 新人礼包」。没有条目返回 None。
pub fn activity_tip<'a>(found: impl IntoIterator<Item = &'a FoundActivity>) -> Option<String> {
    let mut by_plan: BTreeMap<&str, usize> = BTreeMap::new();
    for item in found {
        let raw = if item.plan.name.trim().is_empty() {
            item.plan.plan_id.as_str()
        } else {
            item.plan.name.as_str()
        };
        let name: &str = raw.trim();
        *by_plan.entry(name).or_insert(0) += 1;
    }
    let mut parts: Vec<String> = by_plan
        .into_iter()
        .map(|(name, accounts)| {
            let short: String = name.chars().take(TIP_NAME_CHARS).collect();
            if accounts > 1 {
                format!("{short} ×{accounts}")
            } else {
                short
            }
        })
        .collect();
    parts.truncate(TIP_PLAN_GROUPS);
    (!parts.is_empty()).then(|| parts.join(" / "))
}

/// 摘要里每个套餐名最多保留的字符数
const TIP_NAME_CHARS: usize = 24;
/// 摘要里最多列几个套餐
const TIP_PLAN_GROUPS: usize = 2;

/// 日志 / 诊断文件里的账号标识只留前 4 个字符：排查时够对上号，贴出去也不带完整标识
pub fn mask_id(id: &str) -> String {
    let head: String = id.chars().take(4).collect();
    if id.chars().count() > 4 {
        format!("{head}…")
    } else {
        head
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(
        id: &str,
        effective_at: Option<i64>,
        starts_at: Option<i64>,
        ends_at: Option<i64>,
    ) -> ClaimablePlan {
        ClaimablePlan {
            plan_id: id.into(),
            name: format!("套餐{id}"),
            description: String::new(),
            priority: 0,
            grants: Vec::new(),
            effective_at,
            campaign: Some(crate::claim::ClaimCampaign {
                campaign_id: "c".into(),
                position: String::new(),
                title: String::new(),
                body: String::new(),
                starts_at,
                ends_at,
            }),
        }
    }

    fn found(account: &str, plan: ClaimablePlan) -> FoundActivity {
        FoundActivity {
            account_id: account.into(),
            account_name: account.into(),
            plan,
            found_at: 1,
        }
    }

    const HOUR: i64 = 60 * 60_000;

    #[test]
    fn probe_delay_follows_active_and_low_windows() {
        assert_eq!(
            next_probe_delay_ms(true, 20, 90_000),
            PROBE_BASE_MS + 90_000
        );
        assert_eq!(next_probe_delay_ms(true, 13, 90_000), PROBE_LOW_WINDOW_MS);
        assert!(is_low_window(12) && is_low_window(15) && !is_low_window(16) && !is_low_window(11));
        // 没有可探账号：短间隔复查，不空转也不长睡
        assert_eq!(next_probe_delay_ms(false, 20, 90_000), PROBE_IDLE_RETRY_MS);
        // 随机量越界要截回
        assert_eq!(next_probe_delay_ms(true, 20, -5), PROBE_BASE_MS);
        assert_eq!(
            next_probe_delay_ms(true, 20, 999 * HOUR),
            PROBE_BASE_MS + PROBE_JITTER_MS
        );
    }

    #[test]
    fn eligible_respects_account_gap_daily_quota_and_quiet() {
        let now = 10 * HOUR;
        let mut state = ProbeState {
            day: "2026-12-05".into(),
            ..Default::default()
        };
        let ids = ["a", "b", "c"];
        assert_eq!(
            state.eligible(ids, now),
            vec!["a", "b", "c"],
            "从没探过：都可探"
        );

        state.note_probe("a", now);
        assert_eq!(
            state.eligible(ids, now + PROBE_ACCOUNT_GAP_MS - 1),
            vec!["b", "c"]
        );
        assert_eq!(
            state.eligible(ids, now + PROBE_ACCOUNT_GAP_MS),
            vec!["a", "b", "c"]
        );

        // 当日探满：间隔拉长到 3 小时
        for _ in 0..PROBE_PER_ACCOUNT_DAILY {
            state.note_probe("b", now);
        }
        assert_eq!(state.counts["b"], PROBE_PER_ACCOUNT_DAILY);
        assert_eq!(
            state.eligible(ids, now + PROBE_ACCOUNT_GAP_MS),
            vec!["a", "c"]
        );
        assert_eq!(
            state.eligible(ids, now + PROBE_LOW_GAP_MS),
            vec!["a", "b", "c"],
            "3 小时后又可探"
        );

        // 探到有效期内活动：静默到活动结束
        state.quiet_until("c", now + 4 * HOUR);
        assert_eq!(state.eligible(ids, now + 2 * HOUR), vec!["a"]);
        // b 当日已探满：3 小时过去后间隔已过，重新可探；c 的静默到期后同样可探
        assert_eq!(state.eligible(ids, now + 4 * HOUR), vec!["a", "b", "c"]);
    }

    #[test]
    fn rolling_the_day_resets_counts_but_keeps_last_probe_time() {
        let mut state = ProbeState {
            day: "2026-12-05".into(),
            ..Default::default()
        };
        state.note_probe("a", 1_000);
        state.roll_day("2026-12-05");
        assert_eq!(state.counts["a"], 1, "同一天不清零");
        state.roll_day("2026-12-06");
        assert!(state.counts.is_empty());
        assert_eq!(state.last_at["a"], 1_000);
    }

    #[test]
    fn auto_claim_only_takes_open_unclaimed_activities() {
        let now = 10 * HOUR;
        let found = vec![
            found(
                "a",
                plan("open", Some(0), Some(now - HOUR), Some(now + HOUR)),
            ),
            found("a", plan("claimed", Some(0), None, None)),
            found("b", plan("held", Some(0), None, None)),
            found("b", plan("not-started", Some(0), Some(now + HOUR), None)),
            found(
                "c",
                plan("expired", Some(0), Some(now - 2 * HOUR), Some(now - HOUR)),
            ),
        ];
        let claimed: HashSet<String> = ["a:claimed"].iter().map(|key| key.to_string()).collect();
        let holds: BTreeMap<String, i64> =
            [(activity_key("b", "held"), now + 1)].into_iter().collect();

        let targets = auto_claim_targets(&found, &claimed, &holds, now, false);
        let ids: Vec<&str> = targets
            .iter()
            .map(|item| item.plan.plan_id.as_str())
            .collect();
        assert_eq!(ids, vec!["open"]);
    }

    #[test]
    fn claim_at_effective_waits_for_the_effective_time() {
        let now = 10 * HOUR;
        let found = vec![
            found("a", plan("now", Some(0), None, None)),
            found("b", plan("reached", Some(now - 1), None, None)),
            found("c", plan("later", Some(now + HOUR), None, None)),
            found("d", plan("unknown", None, None, None)),
        ];
        let empty: HashSet<String> = HashSet::new();
        let no_holds: BTreeMap<String, i64> = BTreeMap::new();

        let due: Vec<&str> = auto_claim_targets(&found, &empty, &no_holds, now, true)
            .iter()
            .map(|item| item.plan.plan_id.as_str())
            .collect();
        // 上游没下发生效时间的，到点模式不领：不知道到没到点
        assert_eq!(due, vec!["now", "reached"]);
        // 自动模式不管到没到点，但「还没开始」的同样不领（没有活动开始时间时，生效时间就是开始时间）
        assert_eq!(
            auto_claim_targets(&found, &empty, &no_holds, now, false).len(),
            3
        );
    }

    #[test]
    fn holds_depend_on_the_outcome() {
        let now = 1_000_000;
        assert_eq!(hold_until(ClaimOutcome::Success, now), CLAIM_FOREVER_MS);
        assert_eq!(
            hold_until(ClaimOutcome::TerminalFailure, now),
            CLAIM_FOREVER_MS
        );
        assert_eq!(
            hold_until(ClaimOutcome::Challenge, now),
            now + CLAIM_CHALLENGE_HOLD_MS
        );
        assert_eq!(
            hold_until(ClaimOutcome::TransientFailure, now),
            now + CLAIM_RETRY_MS
        );
        // 名额用完：等到上游给的下一期时间；没给或时间已过就等一小时
        assert_eq!(
            hold_until(
                ClaimOutcome::QuotaExhausted {
                    next_at: Some(now + 5_000)
                },
                now
            ),
            now + 5_000
        );
        assert_eq!(
            hold_until(
                ClaimOutcome::QuotaExhausted {
                    next_at: Some(now - 5_000)
                },
                now
            ),
            now + CLAIM_QUOTA_WAIT_MS
        );
        assert_eq!(
            hold_until(ClaimOutcome::QuotaExhausted { next_at: None }, now),
            now + CLAIM_QUOTA_WAIT_MS
        );
    }

    #[test]
    fn failure_payloads_are_classified_by_code_and_flags() {
        use ClaimOutcome::*;
        assert_eq!(classify_failure(1003, None, true, false), TerminalFailure);
        assert_eq!(
            classify_failure(1005, Some(9), true, false),
            QuotaExhausted { next_at: Some(9) }
        );
        assert_eq!(classify_failure(-2, None, false, true), Challenge);
        assert_eq!(
            classify_failure(3007, None, false, false),
            Challenge,
            "验证码被拒也算需要人工"
        );
        assert_eq!(classify_failure(-1, None, false, false), TransientFailure);
    }

    #[test]
    fn board_replaces_removes_and_takes_new_once_per_session() {
        let now = 10 * HOUR;
        let mut board = ActivityBoard::default();
        let empty: HashSet<String> = HashSet::new();

        board.replace_account("a", vec![found("a", plan("p1", Some(0), None, None))]);
        board.replace_account("b", vec![found("b", plan("p1", Some(0), None, None))]);
        // 同一账号再探一次：整组替换，不会越积越多
        board.replace_account("a", vec![found("a", plan("p2", Some(0), None, None))]);
        let mut open: Vec<String> = board
            .open(&empty, now)
            .iter()
            .map(|item| format!("{}:{}", item.account_id, item.plan.plan_id))
            .collect();
        open.sort_unstable();
        assert_eq!(open, vec!["a:p2", "b:p1"]);

        // 新活动只提醒一次；之后同一批不再算新
        assert_eq!(board.take_new(&empty, now).len(), 2);
        assert!(board.take_new(&empty, now).is_empty());

        // 别的账号上出现同一套餐仍算新；已领取的不算
        board.replace_account("c", vec![found("c", plan("p1", Some(0), None, None))]);
        board.replace_account("d", vec![found("d", plan("p9", Some(0), None, None))]);
        let claimed: HashSet<String> = [activity_key("d", "p9")].into_iter().collect();
        let fresh = board.take_new(&claimed, now);
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0].account_id, "c");

        // 摘掉后不再出现在待领里（剩下 b、c、d 三个；d 已领取不算待领）
        board.remove("a", "p2");
        assert_eq!(board.open(&empty, now).len(), 3);
        assert_eq!(board.open(&claimed, now).len(), 2);
    }

    #[test]
    fn board_holds_block_auto_claim_until_they_expire() {
        let now = 10 * HOUR;
        let mut board = ActivityBoard::default();
        let empty: HashSet<String> = HashSet::new();
        board.replace_account("a", vec![found("a", plan("p1", Some(0), None, None))]);

        board.hold("a", "p1", now + HOUR);
        assert!(board.auto_claim_targets(&empty, now, false).is_empty());
        assert_eq!(
            board.auto_claim_targets(&empty, now + HOUR, false).len(),
            1,
            "冷却到期即可再领"
        );
    }

    #[test]
    fn manual_refresh_is_not_reported_as_new() {
        let now = 10 * HOUR;
        let mut board = ActivityBoard::default();
        let empty: HashSet<String> = HashSet::new();
        board.replace_account("a", vec![found("a", plan("p1", Some(0), None, None))]);
        board.mark_notified("a");
        assert!(board.take_new(&empty, now).is_empty());
    }

    #[test]
    fn quiet_last_until_the_latest_open_activity_ends() {
        let now = 10 * HOUR;
        let items = vec![
            found("a", plan("short", Some(0), None, Some(now + HOUR))),
            found("a", plan("long", Some(0), None, Some(now + 3 * HOUR))),
            found("a", plan("ended", Some(0), None, Some(now - HOUR))),
            found("a", plan("no-end", Some(0), None, None)),
        ];
        assert_eq!(quiet_until_for(&items, now), Some(now + 3 * HOUR));
        assert_eq!(quiet_until_for(&items, now + 4 * HOUR), None);
        assert_eq!(quiet_until_for(&[], now), None);
    }

    #[test]
    fn tip_groups_by_plan_name_without_a_fixed_language() {
        assert_eq!(activity_tip(&[]), None);
        let items = vec![
            found("a", plan("p1", Some(0), None, None)),
            found("b", plan("p1", Some(0), None, None)),
            found("c", plan("p2", Some(0), None, None)),
        ];
        assert_eq!(activity_tip(&items), Some("套餐p1 ×2 / 套餐p2".to_string()));
        // 套餐名为空时用套餐 ID 顶上
        let mut unnamed = plan("", Some(0), None, None);
        unnamed.name = String::new();
        unnamed.plan_id = "plan-7".into();
        assert_eq!(
            activity_tip(&[found("a", unnamed)]),
            Some("plan-7".to_string())
        );
    }

    #[test]
    fn masked_ids_keep_only_the_head() {
        assert_eq!(mask_id("ab12cd34"), "ab12…");
        assert_eq!(mask_id("abc"), "abc");
        assert_eq!(mask_id(""), "");
    }
}
