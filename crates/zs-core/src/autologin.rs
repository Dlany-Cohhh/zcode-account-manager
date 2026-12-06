//! 浏览器登录添加账号：复用 ZCode 自带 CLI 的 login 命令（不自己复刻 OAuth）。
//!
//! 对齐 buddy autologin.js：
//!   `ZCode.exe（env ELECTRON_RUN_AS_NODE=1）resources/glm/zcode.cjs login --json`
//!   流程：CLI 打开浏览器授权（fallback URL 打到 stderr）→ 服务端轮询 → 完成后官方 CLI
//!   自己写 ~/.zcode/v2/credentials.json。本应用只负责拉起、转发授权 URL、解析结果，
//!   随后照常 capture_current 存快照。

use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;

use crate::crypto::CredentialDecryptor;
use crate::error::{Result, ZsError};
use crate::paths::{atomic_write, cli_path_from_exe, home_dir, read_json_file, Paths};
use crate::procutil::CREATE_NO_WINDOW;
use crate::session::{reseal_like, ACTIVE_PROVIDER_KEY};

pub const LOGIN_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// ZCode 桌面端 `ZaiProviderAdapter.businessTokenResolver` 使用的业务 Token 交换地址。
/// CLI `zcode.cjs login` 会直接把 1 小时有效期的 OAuth access_token 写进 `oauth:zai:access_token`，
/// 而 ZCode 桌面端冷启动需要的是这里换出来的长效 business token（否则会报 `project_token_invalid_response`
/// 并在 1 小时后过期被拒）。
const ZAI_BUSINESS_LOGIN_URL: &str = "https://api.z.ai/api/auth/z/login";
const ZAI_ACCESS_TOKEN_KEY: &str = "oauth:zai:access_token";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginEvent {
    /// `authorize-url` | `info` | `done`
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl LoginEvent {
    pub fn info(message: impl Into<String>) -> Self {
        Self { kind: "info".into(), url: None, message: Some(message.into()) }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginResult {
    pub provider: String,
    pub user: Value,
    pub model: Option<String>,
    pub credentials_path: String,
    pub browser_opened: Option<bool>,
}

/// 解析 CLI 输出行里的授权 URL（纯函数）。
/// 匹配单行 `Fallback URL: <url>` / `sign in: <url>`，以及 `--no-browser` 下独占一行的 `https://...`。
pub fn parse_login_output(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        let url = trimmed.split_whitespace().next()?;
        if !url.is_empty() {
            return Some(url.to_string());
        }
    }
    for marker in ["Fallback URL", "sign in"] {
        if let Some(index) = line.find(marker) {
            let after = line[index + marker.len()..].trim_start();
            let after = after.strip_prefix(':')?.trim_start();
            let url = after.split_whitespace().next()?;
            if !url.is_empty() {
                return Some(url.to_string());
            }
        }
    }
    None
}

/// 从 stdout 全文里提取最终的 ready JSON（纯函数）。
/// 兼容两种输出形态：ZCode 4.1+ 的多行美化 JSON（`JSON.stringify(obj, null, 2)`）
/// 以及逐行 NDJSON。
pub fn parse_ready_result(text: &str) -> Option<LoginResult> {
    let parse_obj = |value: Value| -> Option<LoginResult> {
        if value.get("status").and_then(Value::as_str) != Some("ready") {
            return None;
        }
        let user = value.get("user").filter(|user| user.get("user_id").is_some())?;
        Some(LoginResult {
            provider: value
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            user: user.clone(),
            model: value.get("model").and_then(Value::as_str).map(str::to_string),
            credentials_path: value
                .get("credentialsPath")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            browser_opened: value
                .get("browserOpened")
                .and_then(Value::as_bool)
                .or_else(|| value.pointer("/browser/opened").and_then(Value::as_bool)),
        })
    };

    // 1. 先尝试把整段 stdout（或首尾花括号区间）作为单个（可能是多行美化的）JSON 解析
    let trimmed = text.trim();
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        if let Some(res) = parse_obj(value) {
            return Some(res);
        }
    }
    if let (Some(start), Some(end)) = (trimmed.find('{'), trimmed.rfind('}')) {
        if start < end {
            if let Ok(value) = serde_json::from_str::<Value>(&trimmed[start..=end]) {
                if let Some(res) = parse_obj(value) {
                    return Some(res);
                }
            }
        }
    }

    // 2. 回退：逐行 NDJSON（从最后一行往前找）
    for line in text.lines().rev().filter(|line| line.trim().starts_with('{')) {
        let Ok(value) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        if let Some(res) = parse_obj(value) {
            return Some(res);
        }
    }
    None
}

/// 按行转发子进程输出；`is_stderr` 标记来源。
async fn pump<S: tokio::io::AsyncRead + Unpin>(
    stream: S,
    is_stderr: bool,
    sender: mpsc::UnboundedSender<(bool, String)>,
) {
    let mut lines = BufReader::new(stream).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if sender.send((is_stderr, line)).is_err() {
            break;
        }
    }
}

/// 构造 Node 24+ ESM `--import` data URL 钩子，把 `import("@napi-rs/keyring")`
/// 映射到 ZCode 安装目录下的 `resources/app.asar/node_modules/@napi-rs/keyring/index.js`。
///
/// ZCode 4.1+ 的 `zcode.cjs` 通过 ESM `import("@napi-rs/keyring")` 访问 Windows 凭据管理器，
/// 而 ESM 解析不读 `NODE_PATH`；直接以 `ELECTRON_RUN_AS_NODE=1` 拉起时会因找不到该模块
/// 误报「System credential storage is unavailable」。此钩子零临时文件、不修改 ZCode 本体。
pub fn keyring_esm_import_hook(zcode_exe: &Path) -> Option<String> {
    let resources = zcode_exe.parent()?.join("resources");
    let asar = resources.join("app.asar");
    if !asar.is_file() {
        return None;
    }
    let entry = asar
        .join("node_modules")
        .join("@napi-rs")
        .join("keyring")
        .join("index.js");
    let escaped = serde_json::to_string(&entry.to_string_lossy().replace('\\', "/")).ok()?;
    let js = format!(
        "import {{ registerHooks }} from 'node:module';\
         import {{ pathToFileURL }} from 'node:url';\
         const target = pathToFileURL({escaped}).href;\
         registerHooks({{ resolve(s, c, next) {{ if (s === '@napi-rs/keyring') return {{ shortCircuit: true, url: target }}; return next(s, c); }} }});"
    );
    Some(format!("data:text/javascript;base64,{}", B64.encode(js.as_bytes())))
}

/// 定位 ZCode 4.1+ 内置 provider 配置文件（`resources/config/provider/zcode-builtin.json`）。
/// `ZCode.exe` 正常启动时会通过 `ZCODE_BUILTIN_PROVIDER_CONFIG_FILE` 注入给 CLI 子进程；
/// 以 `ELECTRON_RUN_AS_NODE=1` 直接拉起 `zcode.cjs` 时必须显式补上，否则 CLI 的相对路径兜底会找不到它。
pub fn builtin_provider_config_path(zcode_exe: &Path) -> Option<PathBuf> {
    let dir = zcode_exe.parent()?;
    [
        dir.join("resources").join("config").join("provider").join("zcode-builtin.json"),
        dir.join("resources").join("glm").join("provider").join("zcode-builtin.json"),
    ]
    .into_iter()
    .find(|candidate| candidate.is_file())
}

/// 拉起官方 CLI 登录流程并等待完成。`on_event` 收到授权 URL 等进度事件。
pub async fn login_via_cli<F>(
    zcode_exe: &Path,
    cli_path: Option<&Path>,
    timeout: Duration,
    mut on_event: F,
) -> Result<LoginResult>
where
    F: FnMut(LoginEvent) + Send,
{
    let cli_path: PathBuf = cli_path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| cli_path_from_exe(zcode_exe));
    if !zcode_exe.is_file() {
        return Err(ZsError::msg(format!(
            "找不到 ZCode.exe（{}），无法调用其登录命令",
            zcode_exe.display()
        )));
    }
    if !cli_path.is_file() {
        return Err(ZsError::msg(format!(
            "找不到 ZCode CLI（{}），客户端目录结构可能已变化",
            cli_path.display()
        )));
    }

    let mut command = tokio::process::Command::new(zcode_exe);
    if let Some(hook) = keyring_esm_import_hook(zcode_exe) {
        command.arg("--import").arg(hook);
    }
    command
        .arg(&cli_path)
        // 传 --no-browser：ZCode CLI 在 Windows 上用 `cmd.exe /c start "" <url>` 会被 `&` 截断
        // 导致 response_type / redirect_uri / state 丢失；改为由我们用 ShellExecuteW 完整打开
        .args(["login", "--json", "--no-browser"])
        .env("ELECTRON_RUN_AS_NODE", "1")
        .current_dir(home_dir())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if let Some(dir) = zcode_exe.parent() {
        let resources = dir.join("resources");
        let node_path = format!(
            "{};{}",
            resources.join("app.asar").join("node_modules").display(),
            resources.join("app.asar.unpacked").join("node_modules").display()
        );
        command.env("NODE_PATH", node_path);
    }
    if let Some(cfg) = builtin_provider_config_path(zcode_exe) {
        command
            .env("ZCODE_BUILTIN_PROVIDER_CONFIG_FILE", &cfg)
            .env("ZCODE_BUILTIN_PROVIDER_BUNDLED_CONFIG_FILE", &cfg);
    }
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);
    let mut child = command
        .spawn()
        .map_err(|e| ZsError::msg(format!("拉起 ZCode CLI 登录失败：{e}")))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| ZsError::msg("无法读取登录进程输出"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| ZsError::msg("无法读取登录进程输出"))?;

    let (sender, mut receiver) = mpsc::unbounded_channel::<(bool, String)>();
    let stdout_pump = tokio::spawn(pump(stdout, false, sender.clone()));
    let stderr_pump = tokio::spawn(pump(stderr, true, sender));

    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);

    let mut stdout_text = String::new();
    let mut stderr_lines: Vec<String> = Vec::new();
    let mut exited: Option<std::process::ExitStatus> = None;
    let mut browser_opened = false;
    loop {
        tokio::select! {
            line = receiver.recv() => match line {
                Some((is_stderr, line)) => {
                    if is_stderr {
                        stderr_lines.push(line.clone());
                    } else {
                        stdout_text.push_str(&line);
                        stdout_text.push('\n');
                    }
                    if let Some(url) = parse_login_output(&line) {
                        if !browser_opened {
                            browser_opened = true;
                            let _ = crate::shellopen::open_url(&url);
                        }
                        on_event(LoginEvent { kind: "authorize-url".into(), url: Some(url), message: None });
                    }
                }
                None => break,
            },
            status = child.wait(), if exited.is_none() => match status {
                Ok(status) => exited = Some(status),
                Err(e) => {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    return Err(ZsError::msg(format!("等待登录进程失败：{e}")));
                }
            },
            _ = &mut deadline => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                return Err(ZsError::msg("登录超时（5 分钟）——请重试并在浏览器里尽快完成授权"));
            }
        }
    }
    let _ = stdout_pump.await;
    let _ = stderr_pump.await;
    let exited = match exited {
        Some(status) => status,
        None => child.wait().await.map_err(|e| ZsError::msg(format!("等待登录进程失败：{e}")))?,
    };
    if !exited.success() {
        let last_error = stderr_lines
            .iter()
            .rev()
            .map(String::as_str)
            .find(|line| !line.trim().is_empty())
            .map(str::to_string);
        return Err(ZsError::msg(
            last_error.unwrap_or_else(|| format!("登录命令退出码 {exited}（未完成授权或服务端拒绝）")),
        ));
    }
    let result = parse_ready_result(&stdout_text)
        .ok_or_else(|| ZsError::msg("登录流程结束但未取到账号信息（输出格式可能已变化）"))?;
    if result.provider == "zai" {
        let creds_path = if !result.credentials_path.trim().is_empty() {
            PathBuf::from(result.credentials_path.trim())
        } else {
            Paths::resolve().credentials_file
        };
        upgrade_zai_credentials_file(&creds_path).await?;
    }
    Ok(result)
}

/// 校验 `api.z.ai/api/auth/z/login` 返回体并提取长效 business `access_token`（纯函数）。
/// 对齐 ZCode host `ZaiBusinessTokenResolver.exchangeBusinessToken`。
pub fn parse_zai_business_login_response(body: &Value) -> Result<String> {
    if body.get("success").and_then(Value::as_bool) == Some(false) {
        return Err(ZsError::msg("Z.ai 业务登录接口返回失败（success=false）"));
    }
    let code_ok = match body.get("code") {
        None | Some(Value::Null) => true,
        Some(Value::Number(n)) => n.as_i64().is_some_and(|v| v == 0 || v == 200),
        Some(Value::String(s)) => s == "0" || s == "200",
        _ => false,
    };
    if !code_ok {
        return Err(ZsError::msg(format!(
            "Z.ai 业务登录接口返回异常状态码：{}",
            body.get("code").unwrap_or(&Value::Null)
        )));
    }
    let data = body.get("data");
    let token = data
        .and_then(|d| d.get("access_token").or_else(|| d.get("accessToken")))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ZsError::msg("Z.ai 业务登录接口未返回 access_token"))?;
    Ok(token.to_string())
}

/// 用 CLI 拿到的 OAuth `access_token` 换取 ZCode 桌面端认可的长效 business token。
pub async fn exchange_zai_business_token(oauth_token: &str, login_url: &str) -> Result<String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| ZsError::msg(format!("初始化 HTTP 客户端失败：{e}")))?;
    let response = client
        .post(login_url)
        .json(&serde_json::json!({ "token": oauth_token }))
        .send()
        .await
        .map_err(|e| ZsError::msg(format!("换取 Z.ai 长效业务 Token 失败：{e}")))?;
    let status = response.status();
    let body: Value = response
        .json()
        .await
        .map_err(|e| ZsError::msg(format!("解析 Z.ai 业务登录响应失败（HTTP {status}）：{e}")))?;
    if !status.is_success() {
        return Err(ZsError::msg(format!(
            "换取 Z.ai 长效业务 Token 失败：HTTP {status}"
        )));
    }
    parse_zai_business_login_response(&body)
}

/// 把 `zcode.cjs login` 写出的 `oauth:zai:access_token`（1 小时 OAuth Token）升级为
/// ZCode 桌面端所需的长效 business token，按原加密信封格式写回 `credentials.json`。
pub async fn upgrade_zai_credentials_file(credentials_path: &Path) -> Result<bool> {
    let mut credentials = read_json_file(credentials_path).ok_or_else(|| {
        ZsError::msg(format!(
            "登录完成后无法读取凭据文件：{}",
            credentials_path.display()
        ))
    })?;
    let decryptor = CredentialDecryptor::new(credentials_path);
    let entries = credentials
        .as_object_mut()
        .ok_or_else(|| ZsError::msg("凭据文件不是 JSON 对象"))?;
    let provider = entries
        .get(ACTIVE_PROVIDER_KEY)
        .and_then(Value::as_str)
        .and_then(|raw| decryptor.decrypt_opt(raw))
        .map(|s| s.trim().to_string());
    if provider.as_deref() != Some("zai") {
        return Ok(false);
    }
    let original = entries
        .get(ZAI_ACCESS_TOKEN_KEY)
        .and_then(Value::as_str)
        .ok_or_else(|| ZsError::msg("凭据文件缺少 oauth:zai:access_token"))?
        .to_string();
    let oauth_token = decryptor
        .decrypt(&original)
        .map_err(|e| ZsError::msg(format!("解密 oauth:zai:access_token 失败：{e}")))?;
    let business_token =
        exchange_zai_business_token(oauth_token.trim(), ZAI_BUSINESS_LOGIN_URL).await?;
    let sealed = reseal_like(&decryptor, &original, &business_token)?;
    entries.insert(ZAI_ACCESS_TOKEN_KEY.into(), Value::String(sealed));
    let serialized = serde_json::to_string_pretty(&credentials)
        .map_err(|e| ZsError::msg(format!("序列化凭据文件失败：{e}")))?;
    atomic_write(credentials_path, &serialized)?;
    tracing::info!("已将 CLI 登录的 oauth:zai:access_token 升级为 ZCode 桌面端长效业务 Token");
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_authorize_url_variants() {
        assert_eq!(
            parse_login_output("Fallback URL: https://zcode.z.ai/oauth/cli?state=abc").as_deref(),
            Some("https://zcode.z.ai/oauth/cli?state=abc")
        );
        assert_eq!(
            parse_login_output("请在浏览器完成授权，或 sign in: https://example.com/x").as_deref(),
            Some("https://example.com/x")
        );
        assert_eq!(parse_login_output("waiting for authorization..."), None);
        assert_eq!(parse_login_output("sign in:"), None);
    }

    #[test]
    fn parses_ready_result_from_last_json_line() {
        let stdout = "{\"status\":\"pending\"}\nnoise line\n{\"status\":\"ready\",\"provider\":\"zai\",\"user\":{\"user_id\":\"123\"},\"model\":\"glm-5.4\",\"credentialsPath\":\"C:/x/credentials.json\",\"browser\":{\"opened\":true}}\n";
        let result = parse_ready_result(stdout).unwrap();
        assert_eq!(result.provider, "zai");
        assert_eq!(result.user["user_id"], "123");
        assert_eq!(result.model.as_deref(), Some("glm-5.4"));
        assert_eq!(result.browser_opened, Some(true));
    }

    #[test]
    fn parses_pretty_printed_multiline_ready_json_and_standalone_url() {
        let stdout = "{\n  \"status\": \"ready\",\n  \"provider\": \"zai\",\n  \"user\": {\n    \"user_id\": \"u-42\",\n    \"name\": \"Alice\"\n  },\n  \"model\": \"glm-5.4\",\n  \"credentialsPath\": \"C:/x/credentials.json\",\n  \"browserOpened\": false\n}\n";
        let result = parse_ready_result(stdout).unwrap();
        assert_eq!(result.provider, "zai");
        assert_eq!(result.user["user_id"], "u-42");
        assert_eq!(result.browser_opened, Some(false));
        assert_eq!(
            parse_login_output("  https://chat.z.ai/oauth?a=1&b=2  ").as_deref(),
            Some("https://chat.z.ai/oauth?a=1&b=2")
        );
    }

    #[test]
    fn ready_result_requires_user_id() {
        assert!(parse_ready_result("{\"status\":\"ready\",\"user\":{}}").is_none());
        assert!(parse_ready_result("").is_none());
    }

    #[tokio::test]
    async fn missing_cli_is_reported_without_spawning() {
        let dir = tempfile::tempdir().unwrap();
        let error = login_via_cli(&dir.path().join("missing.exe"), None, Duration::from_secs(1), |_| {})
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("找不到 ZCode.exe"), "{error}");
    }

    #[tokio::test]
    async fn missing_cli_script_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        // 占位的 "ZCode.exe"：只验证路径校验，不会被执行（CLI 脚本不存在时提前返回）
        let exe = dir.path().join("ZCode.exe");
        std::fs::write(&exe, b"placeholder").unwrap();
        let error = login_via_cli(&exe, None, Duration::from_secs(1), |_| {})
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("找不到 ZCode CLI"), "{error}");
    }

    #[test]
    fn parses_zai_business_login_response_variants() {
        assert_eq!(
            parse_zai_business_login_response(&serde_json::json!({
                "code": 0,
                "data": { "access_token": "biz-tok-1" }
            }))
            .unwrap(),
            "biz-tok-1"
        );
        assert_eq!(
            parse_zai_business_login_response(&serde_json::json!({
                "code": "200",
                "data": { "accessToken": "biz-tok-2" }
            }))
            .unwrap(),
            "biz-tok-2"
        );
        assert_eq!(
            parse_zai_business_login_response(&serde_json::json!({
                "data": { "access_token": "biz-tok-3" }
            }))
            .unwrap(),
            "biz-tok-3"
        );
        assert!(parse_zai_business_login_response(&serde_json::json!({
            "success": false,
            "data": { "access_token": "biz-tok" }
        }))
        .is_err());
        assert!(parse_zai_business_login_response(&serde_json::json!({
            "code": 401,
            "data": { "access_token": "biz-tok" }
        }))
        .is_err());
        assert!(parse_zai_business_login_response(&serde_json::json!({
            "code": 0,
            "data": {}
        }))
        .is_err());
    }
}
