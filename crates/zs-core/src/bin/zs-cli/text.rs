//! CLI 文案与输出通道。
//!
//! - 中文原文就是键，英文走 [`EN`] 对照表；核心库的错误信息不在这张表里（按约定不翻译）。
//! - 所有输出走 [`line`] / [`raw`]：`--json` 模式下它们被收进缓冲区，由 main 决定怎么包进 JSON。
//! - 单元测试会扫 main 的源码：出现没登记的中文文案、或绕开通道直接 println!，都算失败。

use std::cell::{Cell, RefCell};
use std::fmt::Display;

use clap::Command;

/// 文案语言。中文是源语言：代码里写的就是中文原文。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    Zh,
    En,
}

impl Lang {
    pub fn parse(value: &str) -> Option<Lang> {
        match value.trim().to_ascii_lowercase().as_str() {
            "zh" | "zh-cn" | "cn" => Some(Lang::Zh),
            "en" => Some(Lang::En),
            _ => None,
        }
    }
}

thread_local! {
    static LANG: Cell<Lang> = const { Cell::new(Lang::Zh) };
    static CAPTURE: RefCell<Option<String>> = const { RefCell::new(None) };
}

pub fn set_lang(lang: Lang) {
    LANG.with(|slot| slot.set(lang));
}

pub fn lang() -> Lang {
    LANG.with(|slot| slot.get())
}

/// 之后经 [`line`] / [`raw`] 输出的文本都收进缓冲区，不再打印
pub fn begin_capture() {
    CAPTURE.with(|slot| *slot.borrow_mut() = Some(String::new()));
}

/// 取走缓冲区里的文本，并恢复直接打印
pub fn take_capture() -> String {
    CAPTURE.with(|slot| slot.borrow_mut().take()).unwrap_or_default()
}

fn write(text: &str) {
    CAPTURE.with(|slot| {
        let mut capture = slot.borrow_mut();
        match capture.as_mut() {
            Some(buffer) => buffer.push_str(text),
            None => print!("{text}"),
        }
    });
}

/// 输出一行（翻译已由调用方做完）
pub fn line(text: &str) {
    write(text);
    write("\n");
}

/// 输出一段不带换行的文本
pub fn raw(text: &str) {
    write(text);
}

/// 最终的 JSON 信封直接落 stdout：它本来就不进缓冲区，也不需要翻译
pub fn emit(text: &str) {
    println!("{text}");
}

pub fn error_line(text: &str) {
    eprintln!("{text}");
}

fn lookup(text: &str) -> &str {
    if lang() == Lang::Zh {
        return text;
    }
    EN.binary_search_by_key(&text, |(key, _)| *key)
        .map(|index| EN[index].1)
        .unwrap_or(text)
}

/// 文案翻译：英文表里查不到就原样输出
pub fn tr(text: &str) -> String {
    lookup(text).to_string()
}

/// 按出现顺序把模板里的 `{}` 换成参数。模板是运行时按语言选出来的，所以不能用 `format!`。
/// 参数比占位符多说明文案改了：补在末尾，不悄悄丢掉。
pub fn tr_fmt(template: &str, args: &[&dyn Display]) -> String {
    let mut out = String::new();
    let mut rest = lookup(template);
    let mut next = args.iter();
    while let Some(position) = rest.find("{}") {
        out.push_str(&rest[..position]);
        match next.next() {
            Some(arg) => out.push_str(&arg.to_string()),
            None => out.push_str("{}"),
        }
        rest = &rest[position + 2..];
    }
    out.push_str(rest);
    for extra in next {
        out.push(' ');
        out.push_str(&extra.to_string());
    }
    out
}

/// 把 clap 的帮助文案按当前语言翻译。子命令与参数的 about / help 就是代码里的中文原文（doc 注释），
/// 所以同一张对照表够用。
pub fn localize(command: Command) -> Command {
    let english = lang() == Lang::En;
    let command = match command.get_about().filter(|_| english).map(|text| tr(&text.to_string())) {
        Some(about) => command.about(about),
        None => command,
    };
    command
        .mut_args(|arg| translate_arg(arg, english))
        .mut_subcommands(|sub| {
            let sub = match sub.get_about().filter(|_| english).map(|text| tr(&text.to_string())) {
                Some(about) => sub.about(about),
                None => sub,
            };
            sub.mut_args(|arg| translate_arg(arg, english))
        })
}

fn translate_arg(arg: clap::Arg, english: bool) -> clap::Arg {
    match arg.get_help().filter(|_| english).map(|text| tr(&text.to_string())) {
        Some(help) => arg.help(help),
        None => arg,
    }
}

/// 英文对照表：键是代码里的中文原文，必须按字节序升序（查表用二分）。
#[rustfmt::skip]
const EN: &[(&str, &str)] = &[
    ("    抓取: {}  上次使用: {}  额度: {}", "    Captured: {}  Last used: {}  Quota: {}"),
    ("   - {}: {} / {}（来源 {}）", "   - {}: {} / {} (source {})"),
    ("  套餐: {}{}  到期: {}", "  Plan: {}{}  Expires: {}"),
    ("  导入 [{}] {}（{}）{}", "  Imported [{}] {} ({}){}"),
    ("  版本       : {}", "  Version    : {}"),
    ("  生效时间：{}", "  Effective: {}"),
    ("  生效时间：立即生效", "  Effective: immediately"),
    ("  生效时间：领取后确认（上游未下发 effective_at，不猜测）", "  Effective: confirmed after claiming (upstream sent no effective_at; not guessing)"),
    ("  跳过 {}：{}", "  Skipped {}: {}"),
    ("  额度: {} / {}{}", "  Quota: {} / {}{}"),
    ("  （该账号暂无套餐/额度数据）", "  (no plan or quota data for this account yet)"),
    (" ZCode 已重新启动。", " ZCode was restarted."),
    (" · 已存在，仅更新", " · already existed, updated only"),
    (" 请手动启动 ZCode。", " Start ZCode manually."),
    ("* 为当前登录账号", "* current login account"),
    ("<响应不是 JSON>", "<response is not JSON>"),
    ("<无法序列化>", "<cannot serialize>"),
    ("CLI 文案的语言：zh（默认）或 en。核心库的错误信息固定中文", "Language of CLI messages: zh (default) or en. Core library errors stay in Chinese"),
    ("OK（写入快照失败：{}）", "OK (failed to save the snapshot: {})"),
    ("ZCode 客户端 : {}", "ZCode client : {}"),
    ("ZCode 已启动：{}", "ZCode launched: {}"),
    ("ZCode 已重新启动。", "ZCode was restarted."),
    ("ZCode 正在运行：完整切换会先关闭它，确认请加 --force", "ZCode is running: a full switch closes it first; add --force to confirm"),
    ("ZCode 路径   : {}", "ZCode path   : {}"),
    ("ZCode 路径：{}", "ZCode path: {}"),
    ("ZCode 运行中也执行完整切换（会先关闭 ZCode）", "Run a full switch even while ZCode is running (ZCode is closed first)"),
    ("[{}] {}  状态={}  剩余={}  平台={}{}", "[{}] {}  status={}  remaining={}  platform={}{}"),
    ("zcode-switch 命令行：ZCode 多账号切换与额度", "zcode-switch command line: multi-account switching and quota for ZCode"),
    ("{}成功：[{}] {}{}", "{}: [{}] {}{}"),
    ("· {}  [{}]  优先级 {}", "· {}  [{}]  priority {}"),
    ("【{}】", "[{}]"),
    ("一次性导入 zcode-buddy 数据目录", "Import a zcode-buddy data directory (one-off)"),
    ("上次记录 pid {}", "last recorded pid {}"),
    ("不具备热切换条件（{}），只能完整切换；ZCode 正在运行，确认关闭并重启请加 --force", "Hot switch not possible ({}), only a full switch would work; ZCode is running, add --force to confirm closing and restarting it"),
    ("不具备热切换条件（{}），回退完整切换...", "Hot switch not possible ({}), falling back to a full switch..."),
    ("不存在", "missing"),
    ("从 zcode-buddy 导入 {} / 跳过 {} / 每日记录补入 {} 天", "From zcode-buddy: imported {} / skipped {} / backfilled {} days of daily records"),
    ("从网关库导入**可切换**账号（解 enc:v1 → 用 ZCode 主密钥重加密）", "Import switchable accounts from the gateway database (decrypt enc:v1, re-encrypt with the ZCode master key)"),
    ("保存", "Saved"),
    ("保存当前登录态为快照", "Save the current login state as a snapshot"),
    ("关", "off"),
    ("关闭 ZCode 失败：taskkill 未能执行或超时", "Failed to close ZCode: taskkill did not run or timed out"),
    ("关闭全部 ZCode 进程（主窗口与 agent）", "Close all ZCode processes (main window and agents)"),
    ("写入前修复了 {} 个字段的凭据格式（旧版写法，ZCode 原本不认）", "Repaired the credential format of {} fields before writing (legacy layout ZCode did not recognise)"),
    ("切换到 [{}] {} ...", "Switching to [{}] {} ..."),
    ("切换到指定账号（默认热切换；--full 完整重启，ZCode 运行中时需要 --force 确认）", "Switch to an account (hot switch by default; --full restarts ZCode and needs --force while it is running)"),
    ("删除快照", "Delete a snapshot"),
    ("到点自动领取: {}", "Claim at effective : {}"),
    ("到点自动领取：on | off", "Claim at effective time: on | off"),
    ("只导出这个账号；省略为全部", "Export only this account; omit for all"),
    ("可回滚       : {}", "Can roll back : {}"),
    ("可领取活动 {} 个：", "{} claimable activities:"),
    ("否", "no"),
    ("启动 ZCode（路径取设置里的 zcodeExe，没设就自动探测）", "Launch ZCode (uses zcodeExe from settings, auto-detected when unset)"),
    ("回滚到上次切换前", "Roll back to the state before the last switch"),
    ("备注     : {}", "Note       : {}"),
    ("失败：Token 已过期，请重新登录后再抓取", "Failed: token expired, sign in again before refreshing"),
    ("失败：{}", "Failed: {}"),
    ("字符串字段       : {}（可解密 {}）", "String fields     : {} ({} decryptable)"),
    ("存在", "present"),
    ("完成。{}{}", "Done.{}{}"),
    ("完成：导入 {} 个，跳过 {} 个。", "Finished: {} imported, {} skipped."),
    ("完整切换：关闭 ZCode、写入登录态后重启（默认只重启会话进程）", "Full switch: close ZCode, write the login state, then restart (default restarts only the session process)"),
    ("导入失败：{}", "Import failed: {}"),
    ("导出 .zbak 加密备份（全部账号，或 --id 指定的一个）", "Export an encrypted .zbak backup (all accounts, or one given by --id)"),
    ("已关闭全部 ZCode 进程。", "All ZCode processes closed."),
    ("已删除：{}", "Deleted: {}"),
    ("已回滚。{}", "Rolled back. {}"),
    ("已导入 {} 个账号到网关池", "Imported {} accounts into the gateway pool"),
    ("已导出 {} 个账号到 {}", "Exported {} accounts to {}"),
    ("已更新。", "Updated."),
    ("已确认", "confirmed"),
    ("已重命名为：{}", "Renamed to: {}"),
    ("开", "on"),
    ("当前没有可领取的活动（上游 200 但未下发 plans：今天没有活动，或已领取）。", "No claimable activities right now (upstream returned 200 without plans: none today, or already claimed)."),
    ("当前登录态、路径与网关概览", "Overview of the login state, paths and gateway"),
    ("当前登录账号", "Current login account"),
    ("当前账号     : {}", "Account      : {}"),
    ("当前账号     : 无法识别（{}）", "Account      : unrecognised ({})"),
    ("当前账号     : 未登录（credentials.json 不存在）", "Account      : not signed in (credentials.json missing)"),
    ("快照 credentials 不是有效 JSON：{}", "Snapshot credentials is not valid JSON: {}"),
    ("快照目录     : {}", "Snapshot dir : {}"),
    ("所选文件不存在：{}", "File does not exist: {}"),
    ("打印 HTTP 状态与上游原始 JSON（不含 token），用于排查「为什么看不到活动」", "Print the HTTP status and raw upstream JSON (no tokens) to debug why activities are missing"),
    ("找不到账号：{}", "Account not found: {}"),
    ("找不到账号：{}（用 list 查看现有快照）", "Account not found: {} (run list to see the snapshots)"),
    ("把当前 ZCode 登录态导入网关账号池", "Import the current ZCode login state into the gateway pool"),
    ("数据目录     : {}", "Data dir     : {}"),
    ("无进程记录", "no process record"),
    ("是", "yes"),
    ("暂无账号快照。", "No account snapshots yet."),
    ("暂无账号快照，先用 `capture` 保存当前登录态。", "No account snapshots yet; run `capture` first to save the current login state."),
    ("更新", "Updated"),
    ("未找到本机网关安装", "No local gateway installation found"),
    ("未找到本机网关安装，请用 --root 指定", "No local gateway installation found; pass --root"),
    ("未找到（可设 ZCODE_EXE）", "not found (set ZCODE_EXE)"),
    ("未查询", "not queried"),
    ("未知原因", "unknown reason"),
    ("未观察到", "not observed"),
    ("未运行", "not running"),
    ("未配置 APPDATA 环境变量，请把 zcode-buddy 数据目录作为参数传入", "APPDATA is not set; pass the zcode-buddy data directory as an argument"),
    ("机器可读输出：主要命令给结构化字段，其余命令的文本包在 output 字段里", "Machine-readable output: main commands return structured fields, other commands wrap their text in the output field"),
    ("查看当前可领取的活动（只读，不执行领取）", "Show claimable activities (read-only, claims nothing)"),
    ("查看或修改后台行为开关；不带选项时只查看", "Show or change background behaviour switches; shows current values when no option is given"),
    ("查询 [{}] {} ... ", "Querying [{}] {} ... "),
    ("查询额度并缓存：current | all | <id|名称>", "Query and cache quota: current | all | <id|name>"),
    ("根目录   : {}", "Root dir  : {}"),
    ("活动探测    : {}", "Activity probe     : {}"),
    ("活动探测：on | off", "Activity probe: on | off"),
    ("热切换完成（杀掉 {} 个 agent，respawn: {}）", "Hot switch done ({} agents killed, respawn: {})"),
    ("版本     : {}", "Version  : {}"),
    ("端口     : web {} / gateway {}", "Ports    : web {} / gateway {}"),
    ("管理密码未配置（设置或 data/admin-password.txt 均为空）", "Admin password not configured (empty in both settings and data/admin-password.txt)"),
    ("网关         : {} {}", "Gateway       : {} {}"),
    ("网关         : 未找到本机安装", "Gateway       : no local installation found"),
    ("网关安装根目录或 data 目录；省略则自动探测", "Gateway install root or data directory; auto-detected when omitted"),
    ("网关数据目录：{}", "Gateway data directory: {}"),
    ("网关未启动（无 ports.json）", "Gateway is not running (no ports.json)"),
    ("网关未运行{}，请先启动网关（应用「API 网关」页，或网关目录的 scripts/start.ps1）", "Gateway is not running{}; start it first (the app's API Gateway page, or scripts/start.ps1 in the gateway directory)"),
    ("网关账号池为空。", "The gateway account pool is empty."),
    ("网关账号池列表（需要设置里配置管理密码）", "List the gateway account pool (needs the admin password in settings)"),
    ("网关运行状态", "Gateway status"),
    ("网关：未找到本机安装（可在设置里指定根目录）", "Gateway: no local installation found (set the root directory in settings)"),
    ("自动探测", "auto-detect"),
    ("自动领取    : {}", "Auto claim         : {}"),
    ("自动领取：on | off", "Auto claim: on | off"),
    ("设置 ZCode 程序路径；不带路径则清空，回到自动探测", "Set the ZCode executable path; without a path it is cleared and auto-detected again"),
    ("诊断当前登录态凭据（只输出计数与错误，不输出明文）", "Diagnose the current login credentials (counts and errors only, never plaintext)"),
    ("请手动启动 ZCode。", "Start ZCode manually."),
    ("读取登录态失败：请先登录 ZCode", "Could not read the login state: sign in to ZCode first"),
    ("账号快照列表", "List account snapshots"),
    ("运行中", "running"),
    ("运行状态 : {}（{}）", "State     : {} ({})"),
    ("重命名快照", "Rename a snapshot"),
    ("错误：{}", "Error: {}"),
    ("首个解密错误     : {}", "First decrypt error: {}"),
    ("（ZCode 已关闭）", " (ZCode was closed)"),
    ("（{}）", " ({})"),
    ("（已用 {}%）", " ({}% used)"),
];

/// `println!` 的双语版：第一个参数是中文原文，同时作为英文表的键；其余参数按 `{}` 顺序填入
macro_rules! say {
    ($text:literal) => {
        text::line(&text::tr($text))
    };
    ($text:literal, $($arg:expr),+ $(,)?) => {
        text::line(&text::tr_fmt($text, &[$(&$arg as &dyn ::std::fmt::Display),+]))
    };
}

/// 同 `say!`，但不带换行
macro_rules! prompt {
    ($text:literal, $($arg:expr),+ $(,)?) => {
        text::raw(&text::tr_fmt($text, &[$(&$arg as &dyn ::std::fmt::Display),+]))
    };
}

/// 构造一条 CLI 自己的错误信息（会翻译）；核心库返回的错误不要过这里
macro_rules! msg {
    ($text:literal) => {
        zs_core::ZsError::msg(text::tr($text))
    };
    ($text:literal, $($arg:expr),+ $(,)?) => {
        zs_core::ZsError::msg(text::tr_fmt($text, &[$(&$arg as &dyn ::std::fmt::Display),+]))
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAIN: &str = include_str!("../zs-cli.rs");
    /// 从这里往上是 `Cli` / `Commands` 的定义：其中的 `///` 注释会变成 clap 的帮助文案
    const HELP_SCOPE_END: &str = "#[derive(Clone, Copy, ValueEnum)]";

    fn has_cjk(text: &str) -> bool {
        text.chars().any(|c| {
            let point = c as u32;
            (0x2E80..=0x9FFF).contains(&point) || (0xFF00..=0xFFEF).contains(&point)
        })
    }

    /// 源码里所有双引号字符串字面量的原文（跳过行注释与转义字符；本文件不用原始字符串）
    fn string_literals(source: &str) -> Vec<&str> {
        let bytes = source.as_bytes();
        let mut literals = Vec::new();
        let mut index = 0;
        while index < bytes.len() {
            match bytes.get(index) {
                Some(b'/') if bytes.get(index + 1) == Some(&b'/') => {
                    while index < bytes.len() && bytes[index] != b'\n' {
                        index += 1;
                    }
                }
                Some(b'"') => {
                    let start = index + 1;
                    index += 1;
                    while index < bytes.len() && bytes[index] != b'"' {
                        if bytes[index] == b'\\' {
                            index += 1;
                        }
                        index += 1;
                    }
                    literals.push(&source[start..index.min(bytes.len())]);
                    index += 1;
                }
                _ => index += 1,
            }
        }
        literals
    }

    /// 会变成 clap 帮助文案的 doc 注释（`Cli` / `Commands` 定义里的 `///`）
    fn help_texts(source: &str) -> Vec<&str> {
        let scope = &source[..source.find(HELP_SCOPE_END).expect("找不到 Commands 定义的结束标记")];
        scope
            .lines()
            .filter_map(|line| line.trim().strip_prefix("///").map(str::trim))
            .filter(|text| has_cjk(text))
            .collect()
    }

    fn english(text: &str) -> Result<&'static str, String> {
        EN.binary_search_by_key(&text, |(key, _)| *key)
            .map(|index| EN[index].1)
            .map_err(|_| text.to_string())
    }

    #[test]
    fn english_table_is_sorted_by_key() {
        let unsorted: Vec<(&str, &str)> = EN.windows(2).filter(|pair| pair[0].0 >= pair[1].0).map(|pair| (pair[0].0, pair[1].0)).collect();
        assert!(unsorted.is_empty(), "英文表必须按键的字节序升序（查表用二分），这几对顺序不对：{unsorted:?}");
    }

    #[test]
    fn english_keeps_every_placeholder() {
        let broken: Vec<(&str, &str)> = EN
            .iter()
            .filter(|(zh, en)| zh.matches("{}").count() != en.matches("{}").count())
            .map(|(zh, en)| (*zh, *en))
            .collect();
        assert!(broken.is_empty(), "中英占位符数量不一致：{broken:?}");
    }

    #[test]
    fn every_chinese_string_in_main_is_translated() {
        let missing: Vec<String> = string_literals(MAIN)
            .into_iter()
            .filter(|literal| has_cjk(literal))
            .filter(|literal| english(literal).is_err())
            .map(str::to_string)
            .collect();
        assert!(missing.is_empty(), "这些中文文案没登记进英文表：{missing:?}");
    }

    #[test]
    fn every_help_text_is_translated() {
        let missing: Vec<String> = help_texts(MAIN).into_iter().filter(|text| english(text).is_err()).map(str::to_string).collect();
        assert!(missing.is_empty(), "这些帮助文案没登记进英文表：{missing:?}");
    }

    #[test]
    fn english_table_has_no_stale_entries() {
        let mut used: Vec<&str> = string_literals(MAIN).into_iter().filter(|literal| has_cjk(literal)).collect();
        used.extend(help_texts(MAIN));
        let stale: Vec<&str> = EN.iter().map(|(key, _)| *key).filter(|key| !used.contains(key)).collect();
        assert!(stale.is_empty(), "英文表里这些键在代码里已经不存在：{stale:?}");
    }

    #[test]
    fn main_prints_only_through_the_text_channel() {
        // 带上左括号再找：模块说明里举例提到的 println! 不算数
        for forbidden in ["println!(", "print!(\"", "eprintln!("] {
            assert!(!MAIN.contains(forbidden), "main 里出现了 {forbidden}：输出必须走 say! / prompt!，否则翻译和 --json 都会漏掉它");
        }
    }

    #[test]
    fn templates_are_filled_in_order() {
        assert_eq!(tr_fmt("{} + {} = {}", &[&1, &2, &3]), "1 + 2 = 3");
        assert_eq!(tr_fmt("没有参数", &[]), "没有参数");
        // 参数比占位符多：补在末尾，不丢
        assert_eq!(tr_fmt("只有 {}", &[&"a", &"b"]), "只有 a b");
        // 占位符比参数多：多出来的原样留着，便于看出文案和调用对不上
        assert_eq!(tr_fmt("{} {}", &[&"a"]), "a {}");
    }

    #[test]
    fn english_is_used_only_when_selected_and_unknown_text_passes_through() {
        assert_eq!(lang(), Lang::Zh, "默认中文");
        assert_eq!(tr("运行中"), "运行中");
        set_lang(Lang::En);
        assert_eq!(tr("运行中"), "running");
        assert_eq!(tr_fmt("切换到 [{}] {} ...", &[&"ab12", &"name"]), "Switching to [ab12] name ...");
        // 英文表里没有的（核心库的错误信息、纯 ASCII 模板）原样输出
        assert_eq!(tr("核心库的错误"), "核心库的错误");
        assert_eq!(tr_fmt("{} / {}{}", &[&1, &2, &""]), "1 / 2");
        set_lang(Lang::Zh);
    }

    #[test]
    fn captured_text_is_kept_out_of_stdout_until_taken() {
        begin_capture();
        line("第一行");
        raw("第二行");
        assert_eq!(take_capture(), "第一行\n第二行", "缓冲区里保留换行，取走后清空");
        assert_eq!(take_capture(), "");
    }

    #[test]
    fn lang_accepts_common_spellings() {
        assert_eq!(Lang::parse("zh"), Some(Lang::Zh));
        assert_eq!(Lang::parse(" ZH-CN "), Some(Lang::Zh));
        assert_eq!(Lang::parse("en"), Some(Lang::En));
        assert_eq!(Lang::parse("fr"), None);
        assert_eq!(Lang::parse(""), None);
    }
}
