//! zcode-switch CLI（headless 场景与验证基线）。
//!   zs-cli status / list / capture / use / quota / rename / delete / rollback / kill / launch
//!   zs-cli claim-preview / diagnose / behavior / backup-export / buddy-import
//!
//! 全局选项放在子命令前后都可以：
//!   --lang zh|en  CLI 自己的文案用哪种语言（默认中文；核心库的错误信息不翻译）
//!   --json        机器可读输出：成功 {ok:true, …}，失败 {ok:false, error}。
//!                 主要命令给结构化字段，其余命令的文本包在 output 字段里
//! 切换类命令受 ZCODE_SWITCH_DISABLE_SWITCH=1 护栏保护（agent 会话/CI 环境请勿执行 use/rollback）。
//!
//! 输出一律走 say! / prompt!（见 text 模块）：翻译与 JSON 收集都靠它们；text 模块的单元测试
//! 会扫本文件，出现没登记的中文文案或绕开通道的 println! 都算失败。

#[macro_use]
#[path = "zs-cli/text.rs"]
mod text;

use std::path::PathBuf;
use std::time::Duration;

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use serde_json::{json, Map, Value};
use zs_core::switcher::{default_backend, Switcher};
use zs_core::{backup, paths, BillingClient, Paths, Settings, Store, ZsError};

#[derive(Parser)]
#[command(name = "zs-cli", version, about = "zcode-switch 命令行：ZCode 多账号切换与额度")]
struct Cli {
    /// CLI 文案的语言：zh（默认）或 en。核心库的错误信息固定中文
    #[arg(long, global = true, value_name = "zh|en", value_parser = ["zh", "en"], default_value = "zh")]
    lang: String,

    /// 机器可读输出：主要命令给结构化字段，其余命令的文本包在 output 字段里
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// 当前登录态、路径与网关概览
    Status,
    /// 账号快照列表
    List,
    /// 保存当前登录态为快照
    Capture { name: Option<String> },
    /// 切换到指定账号（默认热切换；--full 完整重启，ZCode 运行中时需要 --force 确认）
    Use {
        query: String,
        /// 完整切换：关闭 ZCode、写入登录态后重启（默认只重启会话进程）
        #[arg(long)]
        full: bool,
        /// ZCode 运行中也执行完整切换（会先关闭 ZCode）
        #[arg(long)]
        force: bool,
    },
    /// 查询额度并缓存：current | all | <id|名称>
    Quota { target: Option<String> },
    /// 查看当前可领取的活动（只读，不执行领取）
    ClaimPreview {
        id: Option<String>,
        /// 打印 HTTP 状态与上游原始 JSON（不含 token），用于排查「为什么看不到活动」
        #[arg(long)]
        raw: bool,
    },
    /// 重命名快照
    Rename { id: String, name: String },
    /// 删除快照
    Delete { id: String },
    /// 回滚到上次切换前
    Rollback,
    /// 关闭全部 ZCode 进程（主窗口与 agent）
    Kill,
    /// 启动 ZCode（路径取设置里的 zcodeExe，没设就自动探测）
    Launch,
    /// 查看或修改后台行为开关；不带选项时只查看
    Behavior {
        /// 活动探测：on | off
        #[arg(long)]
        activity_probe: Option<Switch>,
        /// 自动领取：on | off
        #[arg(long)]
        auto_claim: Option<Switch>,
        /// 到点自动领取：on | off
        #[arg(long)]
        claim_at_effective: Option<Switch>,
    },
    /// 设置 ZCode 程序路径；不带路径则清空，回到自动探测
    Setpath { path: Option<PathBuf> },
    /// 诊断当前登录态凭据（只输出计数与错误，不输出明文）
    Diagnose,
    /// 导出 .zbak 加密备份（全部账号，或 --id 指定的一个）
    BackupExport {
        file: PathBuf,
        passphrase: String,
        /// 只导出这个账号；省略为全部
        #[arg(long)]
        id: Option<String>,
    },
    /// 一次性导入 zcode-buddy 数据目录
    BuddyImport { dir: Option<PathBuf> },
}

/// on | off
#[derive(Clone, Copy, ValueEnum)]
enum Switch {
    On,
    Off,
}

impl Switch {
    fn is_on(self) -> bool {
        matches!(self, Switch::On)
    }
}

/// 解析参数。`--lang` 得先于 clap 生效：帮助文案也是 CLI 自己的输出，要跟着语言走。
fn parse() -> Cli {
    text::set_lang(requested_lang().unwrap_or_else(default_lang));
    let command = text::localize(Cli::command());
    let matches = command.get_matches();
    Cli::from_arg_matches(&matches).unwrap_or_else(|error| error.exit())
}

/// 命令行里显式给出的 `--lang`（`--help` 这类由 clap 提前退出的情况也用得上）
fn requested_lang() -> Option<text::Lang> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let value = match arg.as_str() {
            "--lang" => args.next()?,
            other => match other.strip_prefix("--lang=") {
                Some(value) => value.to_string(),
                None => continue,
            },
        };
        return text::Lang::parse(&value);
    }
    None
}

fn default_lang() -> text::Lang {
    std::env::var("ZS_CLI_LANG")
        .ok()
        .and_then(|value| text::Lang::parse(&value))
        .unwrap_or(text::Lang::Zh)
}

fn fmt_num(value: Option<f64>) -> String {
    match value {
        None => "—".into(),
        Some(v) => {
            if (v - v.round()).abs() < f64::EPSILON {
                format!("{}", v.round() as i64)
            } else {
                format!("{v:.1}")
            }
        }
    }
}

fn fmt_date(ts: Option<i64>) -> String {
    use chrono::TimeZone;
    ts.and_then(|ms| chrono::Local.timestamp_millis_opt(ms).single())
        .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "—".into())
}

/// 百分比的小字注脚，如「（已用 12.3%）」；没有百分比就是空串
fn used_note(percent: Option<f64>) -> String {
    percent
        .map(|p| text::tr_fmt("（已用 {}%）", &[&format!("{p:.1}") as &dyn std::fmt::Display]))
        .unwrap_or_default()
}

/// 按开关挑一句文案（两种结局都要在英文表里登记）
fn pick(flag: bool, yes: &'static str, no: &'static str) -> String {
    text::tr(if flag { yes } else { no })
}

fn display_path(path: &std::path::Path) -> String {
    path.display().to_string()
}

fn print_quota(title: &str, info: &zs_core::QuotaInfo) {
    say!("");
    say!("【{}】", title);
    if let Some(plan) = &info.plan {
        let plan_name = plan
            .plan_name
            .as_ref()
            .map(|name| text::tr_fmt("（{}）", &[name as &dyn std::fmt::Display]))
            .unwrap_or_default();
        say!(
            "  套餐: {}{}  到期: {}",
            plan.tier.clone().unwrap_or_default(),
            plan_name,
            fmt_date(plan.expires_at)
        );
    }
    say!(
        "  额度: {} / {}{}",
        fmt_num(info.remaining),
        fmt_num(info.total),
        used_note(info.percent_used)
    );
    for item in &info.items {
        say!(
            "   - {}: {} / {}（来源 {}）",
            item.name,
            fmt_num(item.remaining),
            fmt_num(item.total),
            info.usage_source.as_deref().unwrap_or("-")
        );
    }
    if info.is_empty {
        say!("  （该账号暂无套餐/额度数据）");
    }
}

/// 刷新一个账号的额度，返回结构化结果（JSON 模式用）；文本模式下边查边打印。
async fn refresh_one(store: &Store, client: &BillingClient, account: &zs_core::Account) -> Value {
    prompt!("查询 [{}] {} ... ", account.id, account.name);
    match client
        .query_account(store.decryptor(), account, &store.paths().logs_dir)
        .await
    {
        Ok(info) => {
            // 额度已经取到：写不进快照只是缓存失败，如实带出来，不吞
            let save_error = store
                .save_quota(&account.id, info.clone(), None)
                .err()
                .map(|error| error.to_string());
            match &save_error {
                Some(error) => say!("OK（写入快照失败：{}）", error),
                None => say!("OK"),
            }
            print_quota(&account.name, &info);
            json!({ "id": account.id, "name": account.name, "ok": true, "saveError": save_error, "quota": info })
        }
        Err(ZsError::TokenInvalid(_)) => {
            store.mark_token_expired(&account.id).unwrap_or_default();
            let message = text::tr("失败：Token 已过期，请重新登录后再抓取");
            say!("{}", message);
            json!({ "id": account.id, "name": account.name, "ok": false, "error": message })
        }
        Err(error) => {
            say!("失败：{}", error);
            json!({ "id": account.id, "name": account.name, "ok": false, "error": error.to_string() })
        }
    }
}

/// 一条命令跑完后的产出：JSON 模式下要么是结构化字段，要么把打印过的文本包进 output
enum Report {
    Fields(Map<String, Value>),
    Printed,
}

fn fields(value: Value) -> Report {
    // 传进来的都是 json! 的对象字面量；万一不是，给空对象也比 panic 强
    Report::Fields(value.as_object().cloned().unwrap_or_default())
}

#[tokio::main]
async fn main() {
    let cli = parse();
    text::set_lang(text::Lang::parse(&cli.lang).unwrap_or(text::Lang::Zh));
    if cli.json {
        text::begin_capture();
    }
    match run(cli.command).await {
        Ok(report) => {
            let (mut payload, include_text) = match report {
                Report::Fields(object) => (object, false),
                Report::Printed => (Map::new(), true),
            };
            if include_text {
                let output = text::take_capture();
                if !output.trim().is_empty() {
                    payload.insert("output".into(), Value::String(output));
                }
            }
            if cli.json {
                let mut envelope = Map::new();
                envelope.insert("ok".into(), Value::Bool(true));
                envelope.extend(payload);
                text::emit(&serde_json::to_string_pretty(&Value::Object(envelope)).unwrap_or_else(|_| "{\"ok\":true}".into()));
            }
        }
        Err(error) => {
            if cli.json {
                text::take_capture();
                text::emit(&json!({ "ok": false, "error": error.to_string() }).to_string());
            } else {
                text::error_line(&text::tr_fmt("错误：{}", &[&error as &dyn std::fmt::Display]));
            }
            std::process::exit(1);
        }
    }
}

async fn run(command: Commands) -> Result<Report, ZsError> {
    let paths = Paths::resolve();
    let store = Store::new(paths.clone());
    let settings = Settings::load(&paths);

    match command {
        Commands::Status => {
            let zcode_running = default_backend().is_zcode_running();
            let zcode_exe = paths::find_zcode_exe();
            let can_rollback = Switcher::new(default_backend(), paths.clone()).has_last_backup();
            say!("ZCode 客户端 : {}", pick(zcode_running, "运行中", "未运行"));
            say!(
                "ZCode 路径   : {}",
                zcode_exe
                    .as_deref()
                    .map(display_path)
                    .unwrap_or_else(|| text::tr("未找到（可设 ZCODE_EXE）"))
            );
            say!("credentials  : {}", display_path(&paths.credentials_file));
            say!("快照目录     : {}", display_path(&paths.store_dir()));
            say!("数据目录     : {}", display_path(&paths.data_dir));
            say!("可回滚       : {}", pick(can_rollback, "是", "否"));
            let current = match store.current_fingerprint() {
                Ok(Some(fp)) => {
                    say!("当前账号     : {}", fp.label);
                    say!("  user_id    : {}", fp.user_id);
                    say!("  shortId    : {}", fp.short_id);
                    say!("  provider   : {}", fp.provider);
                    json!(fp)
                }
                Ok(None) => {
                    say!("当前账号     : 未登录（credentials.json 不存在）");
                    Value::Null
                }
                Err(error) => {
                    say!("当前账号     : 无法识别（{}）", error);
                    json!({ "error": error.to_string() })
                }
            };
            Ok(fields(json!({
                "zcodeRunning": zcode_running,
                "zcodeExe": zcode_exe.as_deref().map(display_path),
                "credentialsFile": display_path(&paths.credentials_file),
                "storeDir": display_path(&paths.store_dir()),
                "dataDir": display_path(&paths.data_dir),
                "canRollback": can_rollback,
                "current": current,
            })))
        }

        Commands::List => {
            let accounts = store.list_accounts(false)?;
            if accounts.is_empty() {
                say!("暂无账号快照，先用 `capture` 保存当前登录态。");
                return Ok(fields(json!({ "accounts": [] })));
            }
            let current = store.current_fingerprint().ok().flatten();
            let mut rows = Vec::new();
            let mut marked_current = false;
            for account in &accounts {
                let is_current = current.as_ref().is_some_and(|fp| fp.short_id == account.id);
                marked_current |= is_current;
                let mark = if is_current { "*" } else { " " };
                let quota_text = account.quota.as_ref().map(|quota| {
                    text::tr_fmt(
                        "{} / {}{}",
                        &[&fmt_num(quota.remaining) as &dyn std::fmt::Display, &fmt_num(quota.total), &used_note(quota.percent_used)],
                    )
                });
                let email = account.email.as_ref().map(|email| format!(" <{email}>")).unwrap_or_default();
                say!("{} [{}] {}{}", mark, account.id, account.name, email);
                say!(
                    "    抓取: {}  上次使用: {}  额度: {}",
                    fmt_date(Some(account.captured_at)),
                    fmt_date(account.last_used_at),
                    quota_text.unwrap_or_else(|| text::tr("未查询"))
                );
                rows.push(json!({
                    "id": account.id,
                    "name": account.name,
                    "email": account.email,
                    "current": is_current,
                    "capturedAt": account.captured_at,
                    "lastUsedAt": account.last_used_at,
                    "quota": account.quota,
                }));
            }
            if marked_current {
                say!("");
                say!("* 为当前登录账号");
            }
            Ok(fields(json!({ "accounts": rows })))
        }

        Commands::Capture { name } => {
            let (account, updated) = store.capture_current(name.as_deref(), true, None)?;
            let email = account.email.as_ref().map(|email| format!(" <{email}>")).unwrap_or_default();
            say!("{}成功：[{}] {}{}", pick(updated, "更新", "保存"), account.id, account.name, email);
            Ok(fields(json!({ "id": account.id, "name": account.name, "email": account.email, "updated": updated })))
        }

        Commands::Use { query, full, force } => {
            let account = store
                .find_account(&query)
                .ok_or_else(|| msg!("找不到账号：{}（用 list 查看现有快照）", query))?;
            say!("切换到 [{}] {} ...", account.id, account.name);
            let switcher = Switcher::new(default_backend(), paths.clone());
            let mut state = zs_core::switcher::SnapshotState::new(
                account.credentials.clone(),
                account.config.clone(),
            );
            state.device_mid = account.virtual_device_mid.clone();
            let use_hot = !full && settings.hot_switch;
            // 完整切换会先关掉 ZCode：它正开着的时候必须明确 --force，不能悄悄把用户的窗口关了
            if !use_hot && default_backend().is_zcode_running() && !force {
                return Err(msg!("ZCode 正在运行：完整切换会先关闭它，确认请加 --force"));
            }
            let outcome = if use_hot {
                let hot = switcher.hot_switch_state(&state, 8000).await?;
                if hot.hot {
                    say!(
                        "热切换完成（杀掉 {} 个 agent，respawn: {}）",
                        hot.killed.len(),
                        pick(hot.respawned, "已确认", "未观察到")
                    );
                    store.touch(&account.id)?;
                    return Ok(fields(json!({
                        "id": account.id,
                        "name": account.name,
                        "hot": true,
                        "killed": hot.killed,
                        "respawned": hot.respawned,
                    })));
                }
                if default_backend().is_zcode_running() && !force {
                    return Err(msg!(
                        "不具备热切换条件（{}），只能完整切换；ZCode 正在运行，确认关闭并重启请加 --force",
                        hot.reason.clone().unwrap_or_default()
                    ));
                }
                say!("不具备热切换条件（{}），回退完整切换...", hot.reason.clone().unwrap_or_default());
                switcher.apply_state(&state, true).await?
            } else {
                switcher.apply_state(&state, true).await?
            };
            store.touch(&account.id)?;
            // 把实际写入的登录态回写进快照（修复过的凭据格式、换新的会话代号）
            let _ = store.sync_live_back();
            if !outcome.repaired.is_empty() {
                say!("写入前修复了 {} 个字段的凭据格式（旧版写法，ZCode 原本不认）", outcome.repaired.len());
            }
            let closed = if outcome.was_running { text::tr("（ZCode 已关闭）") } else { String::new() };
            let after = if outcome.restarted { text::tr(" ZCode 已重新启动。") } else { text::tr(" 请手动启动 ZCode。") };
            say!("完成。{}{}", closed, after);
            Ok(fields(json!({
                "id": account.id,
                "name": account.name,
                "hot": false,
                "wasRunning": outcome.was_running,
                "restarted": outcome.restarted,
                "repaired": outcome.repaired,
            })))
        }

        Commands::Quota { target } => {
            let client = BillingClient::from_settings(&settings, &paths);
            match target.as_deref().unwrap_or("current") {
                "current" => {
                    let info = client.query_current_state(store.decryptor(), &paths).await?;
                    let fp = store.current_fingerprint()?;
                    let title = fp.map(|f| f.label).unwrap_or_else(|| text::tr("当前登录账号"));
                    print_quota(&title, &info);
                    Ok(fields(json!({ "target": "current", "quota": info })))
                }
                "all" => {
                    let accounts = store.list_accounts(true)?;
                    if accounts.is_empty() {
                        say!("暂无账号快照。");
                        return Ok(fields(json!({ "target": "all", "results": [] })));
                    }
                    let mut results = Vec::new();
                    for account in &accounts {
                        results.push(refresh_one(&store, &client, account).await);
                        tokio::time::sleep(Duration::from_millis(800)).await; // 降低限流概率
                    }
                    Ok(fields(json!({ "target": "all", "results": results })))
                }
                query => {
                    let account = store.find_account(query).ok_or_else(|| msg!("找不到账号：{}", query))?;
                    let result = refresh_one(&store, &client, &account).await;
                    Ok(fields(json!({ "target": query, "results": [result] })))
                }
            }
        }

        Commands::ClaimPreview { id, raw } => {
            let client = BillingClient::from_settings(&settings, &paths);
            let (credentials, config) = match &id {
                Some(id) => {
                    let account = store
                        .read_account(id)
                        .ok_or_else(|| msg!("找不到账号：{}", id))?;
                    let credentials: serde_json::Value = serde_json::from_str(&account.credentials)
                        .map_err(|e| ZsError::msg(text::tr_fmt("快照 credentials 不是有效 JSON：{}", &[&e as &dyn std::fmt::Display])))?;
                    let config = account
                        .config
                        .as_deref()
                        .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok());
                    (credentials, config)
                }
                None => {
                    let credentials = paths::read_json_file(&paths.credentials_file)
                        .ok_or_else(|| msg!("读取登录态失败：请先登录 ZCode"))?;
                    let config = paths::read_json_file(&paths.config_file);
                    (credentials, config)
                }
            };

            let plans = zs_core::claim::preview_plans(
                &client,
                store.decryptor(),
                &credentials,
                config.as_ref(),
                None,
            )
            .await?;

            let raw_json = if raw {
                let (status, body) = zs_core::claim::preview_probe(
                    &client,
                    store.decryptor(),
                    &credentials,
                    config.as_ref(),
                    None,
                )
                .await?;
                say!("HTTP {}", status);
                match &body {
                    Some(value) => say!(
                        "{}",
                        serde_json::to_string_pretty(value).unwrap_or_else(|_| text::tr("<无法序列化>"))
                    ),
                    None => say!("<响应不是 JSON>"),
                }
                say!("");
                Some(json!({ "status": status, "body": body }))
            } else {
                None
            };

            if plans.is_empty() {
                say!("当前没有可领取的活动（上游 200 但未下发 plans：今天没有活动，或已领取）。");
            } else {
                say!("可领取活动 {} 个：", plans.len());
                for plan in &plans {
                    say!("");
                    say!("· {}  [{}]  优先级 {}", plan.name, plan.plan_id, plan.priority);
                    if !plan.description.is_empty() {
                        say!("  {}", plan.description);
                    }
                    for line in plan.grant_lines() {
                        say!("  · {}", line);
                    }
                    match plan.effective_at {
                        Some(0) => say!("  生效时间：立即生效"),
                        Some(ms) => say!("  生效时间：{}", fmt_date(Some(ms))),
                        None => say!("  生效时间：领取后确认（上游未下发 effective_at，不猜测）"),
                    }
                }
            }
            Ok(fields(json!({ "plans": plans, "raw": raw_json })))
        }

        Commands::Rename { id, name } => {
            let account = store.rename_account(&id, &name)?;
            say!("已重命名为：{}", account.name);
            Ok(fields(json!({ "id": account.id, "name": account.name })))
        }

        Commands::Delete { id } => {
            store.delete_account(&id)?;
            say!("已删除：{}", id);
            Ok(fields(json!({ "deleted": id })))
        }

        Commands::Rollback => {
            let switcher = Switcher::new(default_backend(), paths.clone());
            let outcome = switcher.rollback(true).await?;
            let after = if outcome.restarted { text::tr("ZCode 已重新启动。") } else { text::tr("请手动启动 ZCode。") };
            say!("已回滚。{}", after);
            Ok(fields(json!({ "wasRunning": outcome.was_running, "restarted": outcome.restarted })))
        }

        Commands::Kill => {
            // 返回 false 只在 taskkill 拉不起来或超时的时候（ZCode 没在运行不算失败）
            if !default_backend().kill_all_zcode() {
                return Err(msg!("关闭 ZCode 失败：taskkill 未能执行或超时"));
            }
            say!("已关闭全部 ZCode 进程。");
            Ok(fields(json!({ "killed": true })))
        }

        Commands::Launch => {
            let exe = Switcher::new(default_backend(), paths.clone()).launch_zcode()?;
            say!("ZCode 已启动：{}", display_path(&exe));
            Ok(fields(json!({ "launched": display_path(&exe) })))
        }

        Commands::Behavior { activity_probe, auto_claim, claim_at_effective } => {
            let updated = activity_probe.is_some() || auto_claim.is_some() || claim_at_effective.is_some();
            let settings = if updated {
                let mut patch = Map::new();
                if let Some(value) = activity_probe {
                    patch.insert("activityProbe".into(), Value::Bool(value.is_on()));
                }
                if let Some(value) = auto_claim {
                    patch.insert("autoClaim".into(), Value::Bool(value.is_on()));
                }
                if let Some(value) = claim_at_effective {
                    patch.insert("claimAtEffective".into(), Value::Bool(value.is_on()));
                }
                Settings::update(&paths, &Value::Object(patch))?
            } else {
                settings
            };
            say!("活动探测    : {}", pick(settings.activity_probe, "开", "关"));
            say!("自动领取    : {}", pick(settings.auto_claim, "开", "关"));
            say!("到点自动领取: {}", pick(settings.claim_at_effective, "开", "关"));
            if updated {
                say!("已更新。");
            }
            Ok(fields(json!({
                "activityProbe": settings.activity_probe,
                "autoClaim": settings.auto_claim,
                "claimAtEffective": settings.claim_at_effective,
                "updated": updated,
            })))
        }

        Commands::Setpath { path } => {
            let exe = match path {
                Some(path) => {
                    if !path.is_file() {
                        return Err(msg!("所选文件不存在：{}", display_path(&path)));
                    }
                    Some(display_path(&path))
                }
                None => None,
            };
            let next = Settings::update(&paths, &json!({ "zcodeExe": exe }))?;
            say!(
                "ZCode 路径：{}",
                next.zcode_exe.clone().unwrap_or_else(|| text::tr("自动探测"))
            );
            Ok(fields(json!({ "zcodeExe": next.zcode_exe })))
        }

        Commands::Diagnose => {
            let diagnosis = store.diagnose_credentials();
            say!("credentials.json : {}", pick(diagnosis.exists, "存在", "不存在"));
            say!("credential-source: {}", diagnosis.source.as_deref().unwrap_or("—"));
            say!("字符串字段       : {}（可解密 {}）", diagnosis.total, diagnosis.decrypted);
            if !diagnosis.prefixes.is_empty() {
                for (prefix, count) in &diagnosis.prefixes {
                    say!("  {}: {}", prefix, count);
                }
            }
            if let Some(error) = &diagnosis.first_error {
                say!("首个解密错误     : {}", error);
            }
            Ok(Report::Printed)
        }

        Commands::BackupExport { file, passphrase, id } => {
            let ids = id.map(|id| vec![id]);
            let count = backup::export_backup(&store, &file, &passphrase, ids.as_deref())?;
            say!("已导出 {} 个账号到 {}", count, display_path(&file));
            Ok(Report::Printed)
        }

        Commands::BuddyImport { dir } => {
            let dir = match dir {
                Some(dir) => dir,
                None => {
                    let base = std::env::var("APPDATA")
                        .map_err(|_| msg!("未配置 APPDATA 环境变量，请把 zcode-buddy 数据目录作为参数传入"))?;
                    PathBuf::from(base).join("zcode-buddy")
                }
            };
            let summary = backup::import_buddy(&store, &dir)?;
            say!(
                "从 zcode-buddy 导入 {} / 跳过 {} / 每日记录补入 {} 天",
                summary.imported,
                summary.skipped,
                summary.daily_added
            );
            Ok(Report::Printed)
        }
    }
}
