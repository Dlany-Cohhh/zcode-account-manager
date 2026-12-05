//! 诊断：版本诊断（上报的客户端版本 vs 官方最新）+ 导出前的脱敏。
//!
//! 目的只有一个——「活动刷不出来」时能自己查清是哪一环：版本落后、风控冷却、没有可用 token，
//! 还是上游确实没下发。这里的一切输出都不含凭据；日志片段导出前必须过 [`scrub`]。

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::error::{Result, ZsError};
use crate::paths::{atomic_write, read_json_file, Paths};

/// 官方更新日志页：服务端渲染，初始 HTML 就带版本号（2026-12-05 实测，无需执行 JS）
pub const CHANGELOG_URL: &str = "https://zcode.z.ai/cn/changelog";
/// 版本缓存的保质期：活动按客户端版本下发，版本信息越新越好
pub const VERSION_CACHE_TTL_SECS: u64 = 6 * 3600;
/// 拉取失败后至少隔多久再试，避免每轮探测都去敲更新日志页
pub const VERSION_RETRY_SECS: u64 = 3600;
/// 判定为「密钥 / token / 设备标识」的最小长度：账号短 ID、版本号、HTTP 状态都远短于它
const LONG_RUN_LEN: usize = 32;
const FETCH_TIMEOUT_SECS: u64 = 10;

// ---------------------------------------------------------------------------
// 版本解析
// ---------------------------------------------------------------------------

/// 点分数字版本比较：`candidate` 比 `current` 新返回 true。解析不了的版本一律不算更新（不替上游猜）。
pub fn version_is_newer(candidate: &str, current: &str) -> bool {
    match (parse_version(candidate), parse_version(current)) {
        (Some(candidate), Some(current)) => candidate > current,
        _ => false,
    }
}

fn parse_version(text: &str) -> Option<Vec<u32>> {
    let trimmed = text.trim().trim_start_matches(['v', 'V']);
    let parts: Option<Vec<u32>> = trimmed.split('.').map(|part| part.parse::<u32>().ok()).collect();
    parts.filter(|parts| !parts.is_empty())
}

/// 从更新日志 HTML 里提取版本号（去重、升序）。页面里裸数字噪声多（SVG 路径坐标、日期、千分位），
/// 只认两个可靠锚点：标题 `Release v3.16.3` 与下载链接 `releases/3.16.3/`。
pub fn extract_versions(html: &str) -> Vec<String> {
    let lower = html.to_ascii_lowercase();
    let mut versions: Vec<String> = Vec::new();
    for anchor in ["release v", "releases/"] {
        let mut from = 0;
        while let Some(offset) = lower[from..].find(anchor) {
            let start = from + offset + anchor.len();
            if let Some(version) = parse_version_at(html.as_bytes(), start) {
                versions.push(version);
            }
            from = start;
        }
    }
    versions.sort_unstable();
    versions.dedup();
    versions
}

/// 更新日志里的最新版本；一个都没认出来返回 None
pub fn latest_version(html: &str) -> Option<String> {
    extract_versions(html).pop()
}

/// 从 `start` 读一个 `主.次.修订` 版本号。至少三段、首段小于 100，避免把日期、坐标当成版本。
fn parse_version_at(bytes: &[u8], start: usize) -> Option<String> {
    let mut index = start;
    let mut segments: Vec<u32> = Vec::new();
    loop {
        let segment_start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        if index == segment_start {
            return None;
        }
        let value = std::str::from_utf8(&bytes[segment_start..index])
            .ok()?
            .parse::<u32>()
            .ok()?;
        if value >= 10_000 {
            return None;
        }
        segments.push(value);
        if index + 1 < bytes.len() && bytes[index] == b'.' && bytes[index + 1].is_ascii_digit() {
            index += 1;
        } else {
            break;
        }
    }
    (segments.len() >= 3 && segments[0] < 100)
        .then(|| segments.iter().map(u32::to_string).collect::<Vec<_>>().join("."))
}

// ---------------------------------------------------------------------------
// 版本诊断
// ---------------------------------------------------------------------------

/// 版本诊断快照：解释「为什么服务端没下发活动」时先看这里
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionStatus {
    /// 请求上游时上报的客户端版本（设置项 clientAppVersion）
    pub reported: String,
    /// 官方更新日志里的最新版本；从没拉到过就是 None
    pub latest: Option<String>,
    /// 上报版本落后于官方最新：服务端可能按版本过滤活动
    pub behind: bool,
    /// 没有可用缓存，或缓存已过保质期
    pub stale: bool,
    pub cache_age_secs: Option<u64>,
}

/// 版本缓存：`version` / `fetched_at` 是最近一次成功的结果，`attempted_at` 是最近一次尝试
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct VersionCache {
    version: Option<String>,
    fetched_at: u64,
    attempted_at: u64,
}

/// 只读缓存（不发请求）给出当前状态
pub fn read_version_status(paths: &Paths, reported: &str) -> VersionStatus {
    let cache = read_version_cache(paths);
    let now = unix_secs();
    let latest = cache.as_ref().and_then(|cache| cache.version.clone());
    let cache_age_secs = cache.as_ref().map(|cache| now.saturating_sub(cache.fetched_at));
    let stale = match &cache {
        None => true,
        Some(cache) => now.saturating_sub(cache.fetched_at) > VERSION_CACHE_TTL_SECS,
    };
    VersionStatus {
        behind: latest.as_deref().is_some_and(|latest| version_is_newer(latest, reported)),
        reported: reported.trim().to_string(),
        latest,
        stale,
        cache_age_secs,
    }
}

/// 是否该重新拉一次：缓存过保质期，且离上次尝试足够久
pub fn version_cache_due(paths: &Paths) -> bool {
    match read_version_cache(paths) {
        None => true,
        Some(cache) => {
            let now = unix_secs();
            now.saturating_sub(cache.fetched_at) > VERSION_CACHE_TTL_SECS
                && now.saturating_sub(cache.attempted_at) >= VERSION_RETRY_SECS
        }
    }
}

/// 拉官方更新日志并刷新缓存。失败时也记下「试过了」并保留旧缓存，把原因返回给调用方。
pub async fn refresh_latest_version(paths: &Paths) -> Result<()> {
    match fetch_latest_version().await {
        Ok(version) => write_version_cache(paths, Some(&version)),
        Err(error) => {
            if let Err(write_error) = write_version_cache(paths, None) {
                tracing::warn!("版本缓存写入失败：{write_error}");
            }
            Err(error)
        }
    }
}

async fn fetch_latest_version() -> Result<String> {
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(FETCH_TIMEOUT_SECS))
        .user_agent(concat!("zcode-switch/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|error| ZsError::msg(format!("创建 HTTP 客户端失败：{error}")))?;
    let response = http
        .get(CHANGELOG_URL)
        .send()
        .await
        .and_then(|response| response.error_for_status())
        .map_err(|error| ZsError::Network(format!("更新日志页拉取失败：{error}")))?;
    let html = response
        .text()
        .await
        .map_err(|error| ZsError::Network(format!("更新日志页读取失败：{error}")))?;
    latest_version(&html).ok_or_else(|| ZsError::msg("更新日志页里没找到版本号（页面结构可能变了）"))
}

fn read_version_cache(paths: &Paths) -> Option<VersionCache> {
    serde_json::from_value(read_json_file(&paths.version_cache_file())?).ok()
}

/// 写版本缓存；`version` 为 None 表示这次没拉到——只更新「上次尝试时间」，保留旧版本
fn write_version_cache(paths: &Paths, version: Option<&str>) -> Result<()> {
    let mut cache = read_version_cache(paths).unwrap_or_default();
    if let Some(version) = version {
        cache.version = Some(version.to_string());
        cache.fetched_at = unix_secs();
    }
    cache.attempted_at = unix_secs();
    let text = serde_json::to_string_pretty(&cache)?;
    atomic_write(&paths.version_cache_file(), &text)
}

fn unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// 脱敏
// ---------------------------------------------------------------------------

/// 日志 / 文本脱敏：JWT、长随机串（密钥、token、设备标识）、邮箱地址。
/// 账号短 ID、版本号、HTTP 状态这类短标识原样保留——排查时还要靠它们对号。
pub fn scrub(text: &str) -> String {
    String::from_utf8_lossy(&scrub_bytes(text.as_bytes())).into_owned()
}

fn is_token_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

fn is_local_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'%' | b'+' | b'-')
}

fn is_domain_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'-'
}

fn scrub_bytes(input: &[u8]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::with_capacity(input.len());
    let mut index = 0;
    while index < input.len() {
        if input[index] == b'@' {
            if let Some(end) = email_end(input, index) {
                mask_email(input, &mut out, index, end);
                index = end;
                continue;
            }
        }
        if is_token_char(input[index]) {
            let start = index;
            while index < input.len() && is_token_char(input[index]) {
                index += 1;
            }
            let run = &input[start..index];
            if run.len() >= LONG_RUN_LEN || run.starts_with(b"eyJ") {
                out.extend_from_slice(b"<redacted>");
            } else {
                out.extend_from_slice(run);
            }
        } else {
            out.push(input[index]);
            index += 1;
        }
    }
    out
}

/// `at` 是 `@` 的位置：右边像一个域名（字母数字标签、至少一个点）时返回域名的结束位置
fn email_end(input: &[u8], at: usize) -> Option<usize> {
    let mut index = at + 1;
    let mut letters = 0;
    let mut dots = 0;
    while index < input.len() && is_domain_char(input[index]) {
        if input[index] == b'.' {
            dots += 1;
        } else {
            letters += 1;
        }
        index += 1;
    }
    // 结尾的点和横线不算域名的一部分
    while index > at + 1 && !input[index - 1].is_ascii_alphanumeric() {
        index -= 1;
    }
    (letters > 0 && dots > 0).then_some(index)
}

/// 把 `out` 末尾已经写出的本地部分换成「首字符 + ***」，再接上 `@域名`
fn mask_email(input: &[u8], out: &mut Vec<u8>, at: usize, end: usize) {
    let mut start = at;
    while start > 0 && is_local_char(input[start - 1]) {
        start -= 1;
    }
    let local = &input[start..at];
    if out.ends_with(local) {
        out.truncate(out.len() - local.len());
    }
    if let Some(first) = local.first() {
        out.push(*first);
    }
    out.extend_from_slice(b"***@");
    out.extend_from_slice(&input[at + 1..end]);
}

/// 应用运行日志的最后几行（已脱敏）。日志单份最多 1 MB，超出会在下次启动时转存，整读不会太大。
pub fn log_tail(paths: &Paths, lines: usize) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(paths.app_log_file()) else {
        return Vec::new();
    };
    let total = text.lines().count();
    text.lines().skip(total.saturating_sub(lines)).map(scrub).collect()
}

/// 凭据键名归并成「类别」：`project-key-location:v1:<编码后的定位串>` 的末段带着账号标识，
/// 只留前面一段；普通键名（`zcodejwttoken`、`oauth:zai:access_token`）原样保留。
pub fn credential_kind(key: &str) -> String {
    match key.rsplit_once(':') {
        Some((head, tail)) if tail.chars().count() > CREDENTIAL_KIND_MAX_TAIL => format!("{head}:*"),
        _ => key.to_string(),
    }
}

/// 末段超过这个长度就当成带账号标识的定位串
const CREDENTIAL_KIND_MAX_TAIL: usize = 40;

/// 诊断文件的文件名：`zcode-switch-diagnostics-YYYYMMDD-HHmm.json`（本地时间）
pub fn export_file_name(ts_ms: i64) -> String {
    use chrono::TimeZone;
    chrono::Local
        .timestamp_millis_opt(ts_ms)
        .single()
        .map(|dt| format!("zcode-switch-diagnostics-{}.json", dt.format("%Y%m%d-%H%M")))
        .unwrap_or_else(|| "zcode-switch-diagnostics.json".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_versions_uses_anchors_and_takes_the_max() {
        let html = r#"<h2>Release v3.16.3</h2><span>发布于 2026年10月23日</span>
            <h2>Release v3.16.2</h2><h2>Release v4.1.2</h2>
            <a href="https://cdn-zcode.z.ai/zcode/electron/releases/3.16.3/macos-arm64/ZCode-3.16.3-mac-arm64.dmg">dmg</a>"#;
        assert_eq!(
            extract_versions(html),
            vec!["3.16.2".to_string(), "3.16.3".to_string(), "4.1.2".to_string()]
        );
        assert_eq!(latest_version(html).as_deref(), Some("4.1.2"));
    }

    #[test]
    fn extract_versions_ignores_noise_and_empty_pages() {
        // SVG 路径坐标、日期、千分位数字、没有锚点的裸版本号都不该被认成版本
        let html = r#"<path d="M57.787.384q2.76 0 4.776 1.032"></path><path d="v3.99.9q1.1"></path>
            <span>1024 次下载</span><span>2026-10-23</span><span>3.16.3</span>"#;
        assert!(extract_versions(html).is_empty());
        assert!(latest_version("").is_none());
    }

    #[test]
    fn versions_compare_numerically_and_unparsable_ones_never_win() {
        assert!(version_is_newer("4.2.0", "4.1.2"));
        assert!(version_is_newer("v4.1.10", "4.1.9"), "按数字比，不是按字符串");
        assert!(!version_is_newer("4.1.2", "4.1.2"));
        assert!(!version_is_newer("4.1", "4.1.2"));
        assert!(!version_is_newer("latest", "4.1.2"), "解析不了的版本不算更新");
        assert!(!version_is_newer("4.1.2", ""));
    }

    fn temp_paths() -> (Paths, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut paths = Paths::resolve();
        paths.data_dir = dir.path().to_path_buf();
        (paths, dir)
    }

    fn write_cache(paths: &Paths, version: Option<&str>, fetched_age_secs: u64, attempted_age_secs: u64) {
        let now = unix_secs();
        let cache = VersionCache {
            version: version.map(str::to_string),
            fetched_at: now.saturating_sub(fetched_age_secs),
            attempted_at: now.saturating_sub(attempted_age_secs),
        };
        std::fs::write(paths.version_cache_file(), serde_json::to_string(&cache).unwrap()).unwrap();
    }

    #[test]
    fn status_without_cache_is_stale_and_due() {
        let (paths, _dir) = temp_paths();
        let status = read_version_status(&paths, "4.1.2");
        assert!(status.stale, "没有缓存必须视为过期");
        assert_eq!(status.latest, None);
        assert!(!status.behind, "不知道官方版本就不能说落后");
        assert!(version_cache_due(&paths));
    }

    #[test]
    fn fresh_cache_reports_latest_and_not_behind() {
        let (paths, _dir) = temp_paths();
        write_cache(&paths, Some("4.1.2"), 60, 60);
        let status = read_version_status(&paths, "4.1.2");
        assert!(!status.stale);
        assert_eq!(status.latest.as_deref(), Some("4.1.2"));
        assert!(!status.behind);
        assert!(!version_cache_due(&paths), "新鲜缓存不用重拉");
    }

    #[test]
    fn status_flags_a_reported_version_behind_the_official_one() {
        let (paths, _dir) = temp_paths();
        write_cache(&paths, Some("4.2.0"), 60, 60);
        let status = read_version_status(&paths, "4.1.2");
        assert!(status.behind, "上报 4.1.2、官方已到 4.2.0：应提示更新身份头版本");
        assert_eq!(status.cache_age_secs, Some(60));
    }

    #[test]
    fn expired_cache_is_stale_but_failed_fetches_are_not_retried_too_often() {
        let (paths, _dir) = temp_paths();
        write_cache(&paths, Some("4.1.2"), VERSION_CACHE_TTL_SECS + 3600, 30);
        assert!(read_version_status(&paths, "4.1.2").stale, "过了保质期必须判过期");
        assert!(!version_cache_due(&paths), "刚试过（失败）就不该马上再试");
        write_cache(&paths, Some("4.1.2"), VERSION_CACHE_TTL_SECS + 3600, VERSION_RETRY_SECS + 1);
        assert!(version_cache_due(&paths), "隔够了就该重拉");
    }

    #[test]
    fn bad_cache_files_count_as_missing() {
        let (paths, _dir) = temp_paths();
        std::fs::write(paths.version_cache_file(), "not json").unwrap();
        assert!(read_version_status(&paths, "4.1.2").stale);
        assert!(version_cache_due(&paths));
    }

    #[test]
    fn scrub_masks_tokens_and_emails_but_keeps_short_identifiers() {
        let line = "探测 account=ab12… plans=1 status=Some(200) user=demo@example.com \
                    token=eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c \
                    mid=0123456789abcdef0123456789abcdef id=ab12cd34 ver=4.1.2 at=12:00 mail=a@b.cn";
        let scrubbed = scrub(line);
        assert!(!scrubbed.contains("demo@example.com") || scrubbed.contains("d***@example.com"));
        assert!(scrubbed.contains("d***@example.com"), "{scrubbed}");
        assert!(scrubbed.contains("a***@b.cn"), "{scrubbed}");
        assert!(!scrubbed.contains("eyJhbGci"), "JWT 要整段抹掉");
        assert!(!scrubbed.contains("SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV"), "签名段也要抹掉");
        assert!(!scrubbed.contains("0123456789abcdef"), "设备标识要抹掉");
        assert!(scrubbed.contains("account=ab12…"), "账号短 ID 保留，排查时靠它对号");
        assert!(scrubbed.contains("id=ab12cd34"));
        assert!(scrubbed.contains("ver=4.1.2"));
        assert!(scrubbed.contains("at=12:00"), "时间里的 @ 不是邮箱");
    }

    #[test]
    fn scrub_keeps_paths_and_non_ascii_text_intact() {
        let line = "写入 C:\\Users\\demo\\AppData\\Roaming\\zcode-switch\\accounts\\ab12cd34.json 失败：拒绝访问";
        assert_eq!(scrub(line), line);
        assert_eq!(scrub(""), "");
    }

    #[test]
    fn log_tail_returns_only_the_last_lines() {
        let (paths, dir) = temp_paths();
        std::fs::create_dir_all(dir.path().join("logs")).unwrap();
        std::fs::write(paths.app_log_file(), "one\ntwo dylan@example.com\nthree\n").unwrap();
        assert_eq!(log_tail(&paths, 2), vec!["two d***@example.com".to_string(), "three".to_string()]);
        assert_eq!(log_tail(&paths, 50).len(), 3, "要的行数比文件多就全给");
    }

    #[test]
    fn log_tail_of_a_missing_file_is_empty() {
        let (paths, _dir) = temp_paths();
        assert!(log_tail(&paths, 10).is_empty());
    }

    #[test]
    fn credential_keys_keep_their_kind_but_drop_account_specific_tails() {
        let tail = "project-key-location:v1:%5B%22https%3A%2F%2Fapi.z.ai%22%2C%22zai%22%5D-long-enough-to-hide";
        assert_eq!(credential_kind(tail), "project-key-location:v1:*");
        assert_eq!(credential_kind("oauth:zai:access_token"), "oauth:zai:access_token");
        assert_eq!(credential_kind("zcodejwttoken"), "zcodejwttoken");
        assert_eq!(credential_kind("oauth:active_provider"), "oauth:active_provider");
    }

    #[test]
    fn export_file_name_carries_the_local_timestamp() {
        assert!(export_file_name(0).starts_with("zcode-switch-diagnostics-1970") || export_file_name(0).starts_with("zcode-switch-diagnostics-1969"));
        assert!(export_file_name(0).ends_with(".json"));
        assert_eq!(export_file_name(i64::MAX), "zcode-switch-diagnostics.json", "时间戳溢出时退回不带时间的名字");
    }

    /// 需要外网，人工验证时运行：cargo test -p zs-core fetch_real_changelog -- --ignored
    #[tokio::test]
    #[ignore = "需要外网"]
    async fn fetch_real_changelog_smoke() {
        let latest = fetch_latest_version().await.expect("更新日志拉取或解析失败");
        assert_eq!(latest.split('.').count(), 3, "unexpected version: {latest}");
    }
}
