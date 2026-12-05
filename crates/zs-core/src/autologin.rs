//! 浏览器登录添加账号：复用 ZCode 自带 CLI 的 login 命令（不自己复刻 OAuth）。
//!
//! 对齐 buddy autologin.js：
//!   `ZCode.exe（env ELECTRON_RUN_AS_NODE=1）resources/glm/zcode.cjs login --json`
//!   流程：CLI 打开浏览器授权（fallback URL 打到 stderr）→ 服务端轮询 → 完成后官方 CLI
//!   自己写 ~/.zcode/v2/credentials.json。本应用只负责拉起、转发授权 URL、解析结果，
//!   随后照常 capture_current 存快照。

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;

use crate::error::{Result, ZsError};
use crate::paths::{cli_path_from_exe, home_dir};
use crate::procutil::CREATE_NO_WINDOW;

pub const LOGIN_TIMEOUT: Duration = Duration::from_secs(5 * 60);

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

/// 解析 CLI 输出行里的授权 URL（纯函数）。匹配 `Fallback URL: <url>` 或 `sign in: <url>`。
pub fn parse_login_output(line: &str) -> Option<String> {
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

/// 从 stdout 全文里提取最终的 ready JSON（纯函数；从最后一行往前找）。
pub fn parse_ready_result(text: &str) -> Option<LoginResult> {
    for line in text.lines().rev().filter(|line| line.trim().starts_with('{')) {
        let Ok(value) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        if value.get("status").and_then(Value::as_str) != Some("ready") {
            continue;
        }
        let user = value.get("user").filter(|user| user.get("user_id").is_some())?;
        return Some(LoginResult {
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
            browser_opened: value.pointer("/browser/opened").and_then(Value::as_bool),
        });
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
    command
        .arg(&cli_path)
        .args(["login", "--json"])
        .env("ELECTRON_RUN_AS_NODE", "1")
        .current_dir(home_dir())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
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
    parse_ready_result(&stdout_text)
        .ok_or_else(|| ZsError::msg("登录流程结束但未取到账号信息（输出格式可能已变化）"))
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
}
