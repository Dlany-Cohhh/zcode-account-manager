//! 「≈可撑 X 天」预测：同一账号最近 7 个有消耗的**完整**天的日均消耗。
//! 当天还没过完，用量只是零头，不计入；一个完整天都没有时返回 None（界面显示「数据积累中」）。

use serde::Serialize;
use serde_json::Value;

use crate::store::DailySummaryDay;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Prediction {
    pub days: f64,
    pub avg_daily_used: f64,
    pub sampled_days: usize,
}

/// `remaining` 是该账号自己的剩余额度，日均也只算该账号，不混入别的账号。
/// `summary` 按日期升序，调用方要取到最近 8 天（含 `today`）：这里先剔掉没过完的 `today`，最多再用 7 天。
/// 返回 None 表示数据不足（没有有消耗的完整天，或剩余额度未知）。
pub fn predict_days(
    summary: &[DailySummaryDay],
    account_id: &str,
    remaining: Option<f64>,
    today: &str,
) -> Option<Prediction> {
    let remaining = remaining?;
    let samples: Vec<f64> = summary
        .iter()
        .rev()
        .filter(|day| day.date != today)
        .take(7)
        .filter_map(|day| {
            day.accounts
                .get(account_id)
                .and_then(|entry| entry.get("total"))
        })
        .filter_map(Value::as_f64)
        .filter(|total| *total > 0.0)
        .collect();
    if samples.is_empty() {
        return None;
    }
    // 每个 sample 都 > 0，均值必然为正
    let avg = samples.iter().sum::<f64>() / samples.len() as f64;
    Some(Prediction {
        days: (remaining / avg * 10.0).round() / 10.0,
        avg_daily_used: (avg * 10.0).round() / 10.0,
        sampled_days: samples.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 一天的聚合：`account` 用了 `used`，另一个账号用了 `other_used`（用来暴露「混入别的账号」）
    fn day(date: &str, used: f64, other_used: f64) -> DailySummaryDay {
        DailySummaryDay {
            date: date.into(),
            total: Some(used + other_used),
            accounts: json!({ "me": { "total": used }, "other": { "total": other_used } }),
            models: json!({}),
        }
    }

    #[test]
    fn predicts_from_the_account_own_daily_usage() {
        // 本账号每天用 10，别的账号每天用 90：剩余 20 只够本账号用 2 天，不能被别人的用量摊薄成 0.2
        let summary = vec![day("2026-12-04", 10.0, 90.0), day("2026-12-05", 10.0, 90.0)];
        let prediction = predict_days(&summary, "me", Some(20.0), "2026-12-06").unwrap();
        assert_eq!(prediction.avg_daily_used, 10.0);
        assert_eq!(prediction.days, 2.0);
        assert_eq!(prediction.sampled_days, 2);
    }

    #[test]
    fn ignores_today_until_the_day_is_over() {
        // 今天才过了一小会儿就用了 100：不能当成一整天的用量去算日均
        let summary = vec![day("2026-12-04", 10.0, 0.0), day("2026-12-05", 100.0, 0.0)];
        let prediction = predict_days(&summary, "me", Some(20.0), "2026-12-05").unwrap();
        assert_eq!(prediction.avg_daily_used, 10.0);
        assert_eq!(prediction.days, 2.0);
        assert_eq!(prediction.sampled_days, 1);
    }

    #[test]
    fn none_without_a_complete_day() {
        let summary = vec![day("2026-12-05", 100.0, 0.0)];
        assert!(predict_days(&summary, "me", Some(20.0), "2026-12-05").is_none());
    }

    #[test]
    fn predicts_from_last_seven_complete_days() {
        let summary: Vec<DailySummaryDay> = (1..=10)
            .map(|offset| day(&format!("2026-11-{:02}", offset), offset as f64, 0.0))
            .collect();
        let prediction = predict_days(&summary, "me", Some(70.0), "2026-12-05").unwrap();
        // 最近 7 个完整天：10,9,8,7,6,5,4 → avg 7
        assert_eq!(prediction.avg_daily_used, 7.0);
        assert_eq!(prediction.days, 10.0);
        assert_eq!(prediction.sampled_days, 7);
    }

    #[test]
    fn none_without_samples_or_remaining() {
        let summary = vec![day("2026-12-04", 10.0, 90.0)];
        // 聚合里没有这个账号
        assert!(predict_days(&summary, "someone-else", Some(20.0), "2026-12-05").is_none());
        assert!(predict_days(&[], "me", Some(20.0), "2026-12-05").is_none());
        assert!(predict_days(&summary, "me", None, "2026-12-05").is_none());
    }

    #[test]
    fn ignores_zero_days() {
        let summary = vec![
            day("2026-12-02", 0.0, 50.0),
            day("2026-12-03", 0.0, 0.0),
            day("2026-12-04", 10.0, 0.0),
        ];
        let prediction = predict_days(&summary, "me", Some(5.0), "2026-12-05").unwrap();
        assert_eq!(prediction.avg_daily_used, 10.0);
        assert_eq!(prediction.days, 0.5);
    }
}
