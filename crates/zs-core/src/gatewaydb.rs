//! 只读网关（zcode2api）的 SQLite 数据库：账号池元数据、余额、领卡记录。
//!
//! 红线（不可协商）：**绝不读取** `enc_tokens` / `device_mid` / `secret.key` / `cookies/`。
//! 这些是网关的凭据材料，本应用只做展示，不代管、不迁移、不推理。SQL 里只列白名单字段，
//! 结构体里也没有它们的落点——即使哪天有人加字段，也得先改这里的白名单。
//!
//! 连接一律 `SQLITE_OPEN_READ_ONLY` + `busy_timeout`：网关正在运行也能安全读（WAL 多读单写），
//! 既不阻塞它，也不会改动它的库。库文件不存在时返回 `Ok(None)`（未安装网关是正常状态，不是错误）。

use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Result, ZsError};

/// 单个模型档位的余额（来自 `accounts.last_balance` 的 `data.balances[]`）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BalanceItem {
    pub name: String,
    pub meter: String,
    pub total: Option<i64>,
    pub used: Option<i64>,
    pub remaining: Option<i64>,
    /// 毫秒时间戳（上游给的是秒，这里统一换算）
    pub expires_at: Option<i64>,
}

/// 某个账号的领卡历史汇总
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaimStat {
    pub account_id: String,
    pub attempts: i64,
    pub succeeded: i64,
    pub last_at: Option<i64>,
    pub last_ok_at: Option<i64>,
    /// 最近一次尝试是否成功
    pub last_ok: bool,
    pub last_code: Option<String>,
    pub last_message: Option<String>,
    pub last_plan_id: Option<String>,
}

/// 网关账号池里的一行（**只含元数据**）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GatewayAccount {
    pub id: String,
    pub label: String,
    pub family: String,
    pub status: String,
    pub customer_id: Option<String>,
    pub created_at: i64,
    pub card_expires_at: Option<i64>,
    pub web_cookie_expires_at: Option<i64>,
    pub last_ok_at: Option<i64>,
    pub last_used_at: Option<i64>,
    pub last_error: Option<String>,
    pub capabilities: Vec<String>,
    pub balances: Vec<BalanceItem>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GatewayDbSnapshot {
    pub db_path: String,
    pub read_at: i64,
    pub accounts: Vec<GatewayAccount>,
    pub claims: Vec<ClaimStat>,
    /// quota_snapshots 里的采样点数与时间跨度（网关侧的额度历史）
    pub quota_points: i64,
    pub quota_first_at: Option<i64>,
    pub quota_last_at: Option<i64>,
    /// 网关实际代理过的请求数（usage_log）
    pub usage_requests: i64,
    pub keys: i64,
    pub claim_events: i64,
}

/// `data/zcode2api.db`
pub fn db_path(data_dir: &Path) -> PathBuf {
    data_dir.join("zcode2api.db")
}

/// 读一份只读快照。库不存在 → `Ok(None)`。
pub fn read_snapshot(data_dir: &Path) -> Result<Option<GatewayDbSnapshot>> {
    let path = db_path(data_dir);
    if !path.is_file() {
        return Ok(None);
    }
    let conn = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| ZsError::GatewayDb(format!("打开 {} 失败：{e}", path.display())))?;
    conn.busy_timeout(Duration::from_secs(3))
        .map_err(|e| ZsError::GatewayDb(format!("设置忙等超时失败：{e}")))?;

    let accounts = if table_exists(&conn, "accounts")? {
        read_accounts(&conn)?
    } else {
        Vec::new()
    };
    let claims = if table_exists(&conn, "claim_log")? {
        read_claims(&conn)?
    } else {
        Vec::new()
    };
    let (quota_points, quota_first_at, quota_last_at) = if table_exists(&conn, "quota_snapshots")? {
        // 采样点可能上万条，只取计数与首末时间，不把明细搬进内存
        conn.query_row(
            "select count(*), min(ts), max(ts) from quota_snapshots",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<i64>>(1)?, row.get::<_, Option<i64>>(2)?)),
        )
        .map_err(|e| ZsError::GatewayDb(e.to_string()))?
    } else {
        (0, None, None)
    };
    let usage_requests = count_rows(&conn, "usage_log")?;
    let keys = count_rows(&conn, "keys")?;
    let claim_events = count_rows(&conn, "claim_log")?;

    Ok(Some(GatewayDbSnapshot {
        db_path: path.display().to_string(),
        read_at: crate::store::now_ms(),
        accounts,
        claims,
        quota_points,
        quota_first_at,
        quota_last_at,
        usage_requests,
        keys,
        claim_events,
    }))
}

fn table_exists(conn: &Connection, name: &str) -> Result<bool> {
    let found: Option<String> = conn
        .query_row(
            "select name from sqlite_master where type = 'table' and name = ?1",
            [name],
            |row| row.get(0),
        )
        .ok();
    Ok(found.is_some())
}

fn count_rows(conn: &Connection, table: &str) -> Result<i64> {
    if !table_exists(conn, table)? {
        return Ok(0);
    }
    // 表名来自内部常量白名单，不接受外部输入
    conn.query_row(&format!("select count(*) from {table}"), [], |row| row.get(0))
        .map_err(|e| ZsError::GatewayDb(e.to_string()))
}

fn read_accounts(conn: &Connection) -> Result<Vec<GatewayAccount>> {
    // 列白名单：这里**只有**元数据，enc_tokens / device_mid 一律不出现
    let mut stmt = match conn.prepare(
        "select id, label, family, status, customer_id, created_at, card_expires_at,
                web_cookie_expires_at, last_ok_at, last_used_at, last_error,
                capabilities, last_balance
         from accounts
         order by created_at desc",
    ) {
        Ok(stmt) => stmt,
        // 网关换版本后列可能变。展示功能不该因此让整页报错：留痕后当作空池。
        Err(e) => {
            tracing::warn!("网关库 accounts 结构与预期不符，跳过账号列表：{e}");
            return Ok(Vec::new());
        }
    };
    let rows = stmt
        .query_map([], |row| {
            let capabilities: Option<String> = row.get(11)?;
            let last_balance: Option<String> = row.get(12)?;
            Ok(GatewayAccount {
                id: row.get(0)?,
                label: row.get(1)?,
                family: row.get(2)?,
                status: row.get(3)?,
                customer_id: row.get(4)?,
                created_at: row.get::<_, Option<i64>>(5)?.unwrap_or_default(),
                card_expires_at: row.get(6)?,
                web_cookie_expires_at: row.get(7)?,
                last_ok_at: row.get(8)?,
                last_used_at: row.get(9)?,
                last_error: row.get::<_, Option<String>>(10)?.filter(|s| !s.trim().is_empty()),
                capabilities: parse_string_array(capabilities.as_deref()),
                balances: parse_balances(last_balance.as_deref()),
            })
        })
        .map_err(|e| ZsError::GatewayDb(e.to_string()))?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| ZsError::GatewayDb(e.to_string()))
}

fn read_claims(conn: &Connection) -> Result<Vec<ClaimStat>> {
    // 先聚合，再补最近一次的状态：两条查询都只读 claim_log
    let mut stmt = match conn.prepare(
        "select account_id, count(*), sum(ok), max(ts), max(case when ok = 1 then ts end)
         from claim_log group by account_id",
    ) {
        Ok(stmt) => stmt,
        Err(e) => {
            tracing::warn!("网关库 claim_log 结构与预期不符，跳过领卡统计：{e}");
            return Ok(Vec::new());
        }
    };
    let mut stats: Vec<ClaimStat> = stmt
        .query_map([], |row| {
            Ok(ClaimStat {
                account_id: row.get(0)?,
                attempts: row.get(1)?,
                succeeded: row.get::<_, Option<i64>>(2)?.unwrap_or(0),
                last_at: row.get(3)?,
                last_ok_at: row.get(4)?,
                last_ok: false,
                last_code: None,
                last_message: None,
                last_plan_id: None,
            })
        })
        .map_err(|e| ZsError::GatewayDb(e.to_string()))?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| ZsError::GatewayDb(e.to_string()))?;

    let mut latest = match conn.prepare(
        "select account_id, ok, code, message, plan_id from claim_log
         where id in (select max(id) from claim_log group by account_id)",
    ) {
        Ok(stmt) => stmt,
        Err(e) => {
            tracing::warn!("网关库 claim_log 最近记录查询失败：{e}");
            return Ok(stats);
        }
    };
    let rows = latest
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<i64>>(1)?.unwrap_or(0) != 0,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })
        .map_err(|e| ZsError::GatewayDb(e.to_string()))?;

    for row in rows {
        let (account_id, ok, code, message, plan_id) =
            row.map_err(|e| ZsError::GatewayDb(e.to_string()))?;
        if let Some(stat) = stats.iter_mut().find(|s| s.account_id == account_id) {
            stat.last_ok = ok;
            stat.last_code = code;
            stat.last_message = message;
            stat.last_plan_id = plan_id;
        }
    }
    Ok(stats)
}

fn parse_string_array(raw: Option<&str>) -> Vec<String> {
    raw.and_then(|text| serde_json::from_str::<Value>(text).ok())
        .and_then(|value| value.as_array().cloned())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// `last_balance` 是网关缓存的上游余额原始 JSON；只取 `data.balances[]`，
/// 上游没下发余额时返回空（UI 显示「上游未下发」，不猜数字）。
fn parse_balances(raw: Option<&str>) -> Vec<BalanceItem> {
    let Some(value) = raw.and_then(|text| serde_json::from_str::<Value>(text).ok()) else {
        return Vec::new();
    };
    value
        .get("data")
        .and_then(|data| data.get("balances"))
        .and_then(|items| items.as_array())
        .map(|items| items.iter().map(balance_item).collect())
        .unwrap_or_default()
}

fn balance_item(item: &Value) -> BalanceItem {
    let num = |key: &str| item.get(key).and_then(|v| v.as_i64());
    BalanceItem {
        name: item
            .get("show_name")
            .and_then(|v| v.as_str())
            .unwrap_or("--")
            .to_string(),
        meter: item
            .get("meter")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        total: num("total_units"),
        used: num("used_units"),
        remaining: num("remaining_units"),
        // 上游 expires_at 是秒；0 / 缺失都视为「无到期」
        expires_at: num("expires_at")
            .filter(|v| *v > 0)
            .map(|seconds| seconds * 1000),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 建一份结构最小可用的网关库（含 enc_tokens 列，用来证明我们不读它）
    fn fixture(dir: &Path) -> PathBuf {
        let path = db_path(dir);
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "create table accounts (
                id text primary key, label text, family text, customer_id text, group_id text,
                status text, enc_tokens text not null, device_mid text not null,
                app_version text not null, card_started_at integer, card_expires_at integer,
                web_cookie_expires_at integer, business_token_expires_at integer,
                zcode_jwt_last_ok_at integer, fail_streak integer default 0, cooldown_until integer,
                capabilities text default '[]', last_balance text, last_error text, proxy_url text,
                source text default 'local', created_at integer, last_ok_at integer, last_used_at integer
            );
            create table claim_log (
                id integer primary key autoincrement, account_id text, ts integer, plan_id text,
                ok integer, code text, message text, user_plan_id text, ends_at integer, trigger text
            );
            create table quota_snapshots (
                id integer primary key autoincrement, account_id text, ts integer, bucket_id text,
                entitlement_id text, meter text, total_units integer, used_units integer,
                remaining_units integer, expires_at integer
            );
            create table usage_log (id integer primary key autoincrement, ts integer, status text);
            create table keys (id text primary key);",
        )
        .unwrap();
        conn.execute(
            "insert into accounts (id,label,family,customer_id,status,enc_tokens,device_mid,app_version,
                                   capabilities,last_balance,created_at,card_expires_at)
             values ('acc_1','OAuth-zai-1','zai','cust-1','active','SECRET-TOKENS','dev-1','4.1.2',
                     '[\"glm-5.4\"]',
                     '{\"data\":{\"balances\":[{\"show_name\":\"GLM-5.4\",\"meter\":\"model_usage\",
                       \"total_units\":3000000,\"used_units\":1200000,\"remaining_units\":1800000,
                       \"expires_at\":1796399999}]}}', 1796000000000, 1796605200000)",
            [],
        )
        .unwrap();
        conn.execute(
            "insert into claim_log (account_id,ts,plan_id,ok,code,message) values
             ('acc_1',1796382151524,'plan-1204',0,'captcha_risk_blocked','风控'),
             ('acc_1',1796382155738,'plan-1204',1,'0','套餐领取成功')",
            [],
        )
        .unwrap();
        conn.execute(
            "insert into quota_snapshots (account_id,ts,meter,remaining_units) values
             ('acc_1',1796381000000,'model_usage',2000000),('acc_1',1796382000000,'model_usage',1800000)",
            [],
        )
        .unwrap();
        path
    }

    #[test]
    fn missing_db_is_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_snapshot(dir.path()).unwrap().is_none());
    }

    #[test]
    fn reads_metadata_balance_and_claims() {
        let dir = tempfile::tempdir().unwrap();
        fixture(dir.path());
        let snap = read_snapshot(dir.path()).unwrap().expect("应读到快照");
        assert_eq!(snap.accounts.len(), 1);
        let acc = &snap.accounts[0];
        assert_eq!(acc.label, "OAuth-zai-1");
        assert_eq!(acc.capabilities, vec!["glm-5.4"]);
        assert_eq!(acc.balances.len(), 1);
        assert_eq!(acc.balances[0].remaining, Some(1_800_000));
        assert_eq!(acc.balances[0].expires_at, Some(1_796_399_999_000));
        assert_eq!(acc.card_expires_at, Some(1_796_605_200_000));

        let claim = &snap.claims[0];
        assert_eq!(claim.attempts, 2);
        assert_eq!(claim.succeeded, 1);
        assert!(claim.last_ok, "最近一次是成功");
        assert_eq!(claim.last_plan_id.as_deref(), Some("plan-1204"));
        assert_eq!(snap.quota_points, 2);
        assert_eq!(snap.claim_events, 2);
    }

    #[test]
    fn never_exposes_credential_columns() {
        let dir = tempfile::tempdir().unwrap();
        fixture(dir.path());
        let snap = read_snapshot(dir.path()).unwrap().unwrap();
        let json = serde_json::to_string(&snap).unwrap();
        // 库里写的哨兵值绝不能出现在序列化结果里
        assert!(!json.contains("SECRET-TOKENS"));
        assert!(!json.contains("dev-1"));
        assert!(!json.contains("enc_tokens"));
    }

    #[test]
    fn tolerates_missing_tables() {
        let dir = tempfile::tempdir().unwrap();
        let conn = Connection::open(db_path(dir.path())).unwrap();
        conn.execute_batch("create table accounts (id text primary key, label text, family text,
            status text, created_at integer);").unwrap();
        // 只有一张残表：不报错，各段退化为空
        let snap = read_snapshot(dir.path()).unwrap().unwrap();
        assert!(snap.accounts.is_empty());
        assert!(snap.claims.is_empty());
        assert_eq!(snap.quota_points, 0);
        assert_eq!(snap.keys, 0);
        assert_eq!(snap.usage_requests, 0);
    }
}
