//! 网关集成：zcode2api（7sen1ot，Apache-2.0）以独立进程运行，本模块只做
//! 「进程发现 + 生命周期管理 + 控制台 HTTP 客户端」，不复制其源码。
//!
//! 口径（v1.6.6 实证，见 zcode-switch-framework.md §5）：
//! - `<data>/ports.json`：{pid, web_port, gateway_port, updated_at}
//! - `GET /healthz` 免登录健康检查
//! - `POST /api/auth/login {password}` → {token}；其余控制台接口 `Authorization: Bearer <token>`
//! - `GET /api/accounts` 直接返回数组；`POST /api/accounts/import-local`（空 body）导入本机 ZCode 凭据
//!
//! 两种运行形态：接管外部拉起的实例（计划任务/手动），或由本应用 spawn 自有实例。
//! 两种形态下停止前都校验 pid ↔ zcode2api.exe 路径，拒绝结束无关进程。

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Result, ZsError};
use crate::procutil::{process_exe, run_capture, same_path, CREATE_NO_WINDOW};

pub const DEFAULT_WEB_PORT: u16 = 6789;
pub const DEFAULT_GATEWAY_PORT: u16 = 6780;
/// `status()` 在「进程不在」时给的通用原因。调用方拼提示语时据此判断它是否值得单独复述。
pub const GATEWAY_NOT_RUNNING: &str = "网关未运行";
const START_READY_TIMEOUT: Duration = Duration::from_secs(20);
const STOP_WAIT: Duration = Duration::from_secs(5);
/// 控制台 API 字段全是 snake_case；`mod tolerant`（文件底部）提供兼容字符串形式数字的反序列化。
pub use tolerant::{Tolerant, TolerantString};

// ---------------------------------------------------------------------------
// ports.json / healthz
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PortsFile {
    #[serde(default)]
    pub backend: Option<String>,
    pub pid: u32,
    #[serde(default = "default_web_port")]
    pub web_port: u16,
    #[serde(default = "default_gateway_port")]
    pub gateway_port: u16,
    #[serde(default)]
    pub updated_at: Option<String>,
}

fn default_web_port() -> u16 {
    DEFAULT_WEB_PORT
}
fn default_gateway_port() -> u16 {
    DEFAULT_GATEWAY_PORT
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct HealthInfo {
    pub ok: bool,
    pub version: Option<String>,
    pub backend: Option<String>,
    pub scope: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GatewayStatus {
    pub running: bool,
    /// 是否为 zcode-switch 自己 spawn 的实例（false = 接管外部实例或未运行）
    pub managed: bool,
    pub pid: Option<u32>,
    pub web_port: Option<u16>,
    pub gateway_port: Option<u16>,
    pub version: Option<String>,
    pub root_dir: Option<String>,
    pub exe_path: Option<String>,
    pub data_dir: Option<String>,
    pub health: Option<HealthInfo>,
    pub uptime_sec: Option<u64>,
    pub error: Option<String>,
}

// ---------------------------------------------------------------------------
// 生命周期
// ---------------------------------------------------------------------------

/// spawn 自有实例时注入的环境变量（默认全空 = 沿用网关自身的 data/ 与默认端口）。
#[derive(Debug, Clone, Default)]
pub struct SupervisorEnv {
    pub data_dir: Option<PathBuf>,
    pub web_port: Option<u16>,
    pub gateway_port: Option<u16>,
    pub admin_password: Option<String>,
}

#[derive(Debug)]
pub struct GatewaySupervisor {
    root_dir: PathBuf,
    exe_path: PathBuf,
    data_dir: PathBuf,
    env: SupervisorEnv,
    child: Option<tokio::process::Child>,
    started_at: Option<Instant>,
}

fn is_gateway_root(root: &Path) -> bool {
    root.join("zcode2api.exe").is_file()
}

/// 驱动器根目录扫描：目录名以 zcode2api 开头且含 zcode2api.exe；多版本并存取字典序最新。
fn discover_root() -> Option<PathBuf> {
    for drive in ["D:", "C:", "E:"] {
        let Ok(entries) = std::fs::read_dir(format!("{drive}\\")) else {
            continue;
        };
        let mut hits: Vec<PathBuf> = entries
            .flatten()
            .filter(|entry| {
                let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
                name.starts_with("zcode2api") && is_gateway_root(&entry.path())
            })
            .map(|entry| entry.path())
            .collect();
        hits.sort();
        if let Some(hit) = hits.pop() {
            return Some(hit);
        }
    }
    None
}

impl GatewaySupervisor {
    /// 发现本机网关安装目录：设置覆盖 > 环境变量 ZCODE2API_ROOT > 驱动器根目录扫描。找不到返回 None。
    pub fn discover(root_override: Option<&str>) -> Option<Self> {
        let root = root_override
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var("ZCODE2API_ROOT").ok().map(PathBuf::from))
            .or_else(discover_root)?;
        if !is_gateway_root(&root) {
            return None;
        }
        Some(Self::new(root, SupervisorEnv::default()))
    }

    pub fn new(root_dir: PathBuf, env: SupervisorEnv) -> Self {
        let exe_path = root_dir.join("zcode2api.exe");
        let data_dir = env
            .data_dir
            .clone()
            .unwrap_or_else(|| root_dir.join("data"));
        Self {
            root_dir,
            exe_path,
            data_dir,
            env,
            child: None,
            started_at: None,
        }
    }

    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }
    pub fn exe_path(&self) -> &Path {
        &self.exe_path
    }
    pub fn ports_file(&self) -> PathBuf {
        self.data_dir.join("ports.json")
    }
    pub fn admin_password_file(&self) -> PathBuf {
        self.data_dir.join("admin-password.txt")
    }
    pub fn is_managed(&self) -> bool {
        self.child.is_some()
    }

    pub fn read_ports(&self) -> Option<PortsFile> {
        let text = std::fs::read_to_string(self.ports_file()).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// 读取网关自动生成的管理密码文件（首次启动时创建）。
    pub fn read_admin_password_file(&self) -> Option<String> {
        std::fs::read_to_string(self.admin_password_file())
            .ok()
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty())
    }

    async fn probe_health(web_port: u16, gateway_port: u16) -> Result<HealthInfo> {
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .map_err(|e| ZsError::Gateway(e.to_string()))?;
        let mut last = ZsError::Gateway("网关未响应".into());
        for base in [format!("http://127.0.0.1:{web_port}"), format!("http://127.0.0.1:{gateway_port}")] {
            match client.get(format!("{base}/healthz")).send().await {
                Ok(response) if response.status().is_success() => {
                    return response
                        .json::<HealthInfo>()
                        .await
                        .map_err(|e| ZsError::Gateway(format!("healthz 响应无法解析：{e}")));
                }
                Ok(response) => {
                    last = ZsError::Gateway(format!("healthz 返回 HTTP {}", response.status().as_u16()));
                }
                Err(e) => last = ZsError::Gateway(format!("连接失败：{e}")),
            }
        }
        Err(last)
    }

    /// 当前状态：ports.json → pid 存活且确为本安装目录的 zcode2api.exe → /healthz。
    pub async fn status(&self) -> GatewayStatus {
        let mut status = GatewayStatus {
            running: false,
            managed: self.child.is_some(),
            pid: None,
            web_port: self.env.web_port.or(Some(DEFAULT_WEB_PORT)),
            gateway_port: self.env.gateway_port.or(Some(DEFAULT_GATEWAY_PORT)),
            version: None,
            root_dir: Some(self.root_dir.to_string_lossy().to_string()),
            exe_path: Some(self.exe_path.to_string_lossy().to_string()),
            data_dir: Some(self.data_dir.to_string_lossy().to_string()),
            health: None,
            uptime_sec: self.started_at.map(|started| started.elapsed().as_secs()),
            error: None,
        };
        let Some(ports) = self.read_ports() else {
            status.error = Some("未找到 ports.json（网关尚未在本机启动过）".into());
            return status;
        };
        status.pid = Some(ports.pid);
        match process_exe(ports.pid) {
            Some(exe) if same_path(&exe, &self.exe_path) => {}
            Some(_) => {
                status.error = Some("ports.json 记录的 pid 已被其他程序占用（网关未运行）".into());
                return status;
            }
            None => {
                status.error = Some(GATEWAY_NOT_RUNNING.into());
                return status;
            }
        }
        status.web_port = Some(ports.web_port);
        status.gateway_port = Some(ports.gateway_port);
        match Self::probe_health(ports.web_port, ports.gateway_port).await {
            Ok(health) => {
                status.running = true;
                status.version = health.version.clone();
                status.health = Some(health);
            }
            Err(e) => status.error = Some(format!("进程在运行但健康检查失败：{e}")),
        }
        status
    }

    /// 启动网关（已在运行则直接接管）。镜像 scripts/start.ps1：`zcode2api.exe --root <dir>`，
    /// 等待 ports.json 记录本进程 pid 且 /healthz 通过。
    pub async fn start(&mut self) -> Result<GatewayStatus> {
        let current = self.status().await;
        if current.running {
            return Ok(current);
        }
        std::fs::create_dir_all(&self.data_dir)?;
        let open_log = |name: &str| -> Result<std::fs::File> {
            Ok(std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.data_dir.join(name))?)
        };
        let stdout = open_log("service.stdout.log")?;
        let stderr = open_log("service.stderr.log")?;

        let mut command = tokio::process::Command::new(&self.exe_path);
        command
            .arg("--root")
            .arg(&self.root_dir)
            .current_dir(&self.root_dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::from(stdout))
            .stderr(std::process::Stdio::from(stderr));
        if let Some(data_dir) = &self.env.data_dir {
            command.env("ZCODE2API_DATA_DIR", data_dir);
        }
        if let Some(port) = self.env.web_port {
            command.env("ZCODE2API_WEB_PORT", port.to_string());
        }
        if let Some(port) = self.env.gateway_port {
            command.env("ZCODE2API_GATEWAY_PORT", port.to_string());
        }
        if let Some(password) = &self.env.admin_password {
            command.env("ZCODE2API_ADMIN_PASSWORD", password);
        }
        #[cfg(windows)]
        command.creation_flags(CREATE_NO_WINDOW);
        let mut child = command
            .spawn()
            .map_err(|e| ZsError::Gateway(format!("拉起 zcode2api.exe 失败：{e}")))?;
        let pid = child
            .id()
            .ok_or_else(|| ZsError::Gateway("无法获取网关进程 pid".into()))?;

        let started = Instant::now();
        loop {
            if let Some(status) = child
                .try_wait()
                .map_err(|e| ZsError::Gateway(format!("等待网关启动失败：{e}")))?
            {
                self.child = None;
                return Err(ZsError::Gateway(format!(
                    "网关启动后立即退出（代码 {status}）：{}",
                    self.stderr_tail()
                )));
            }
            if let Some(ports) = self.read_ports() {
                if ports.pid == pid {
                    if let Ok(health) = Self::probe_health(ports.web_port, ports.gateway_port).await {
                        self.child = Some(child);
                        self.started_at = Some(started);
                        let mut status = self.status().await;
                        status.version = health.version.clone();
                        return Ok(status);
                    }
                }
            }
            if started.elapsed() > START_READY_TIMEOUT {
                let _ = child.kill().await;
                let _ = child.wait().await;
                return Err(ZsError::Gateway(format!(
                    "网关 {}s 内未就绪：{}",
                    START_READY_TIMEOUT.as_secs(),
                    self.stderr_tail()
                )));
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    fn stderr_tail(&self) -> String {
        let text = std::fs::read_to_string(self.data_dir.join("service.stderr.log")).unwrap_or_default();
        match text.lines().rev().find(|line| !line.trim().is_empty()) {
            Some(line) => line.chars().take(200).collect(),
            None => "（stderr 为空，详见 data/service.stdout.log）".into(),
        }
    }

    /// 停止网关。pid 必须对应本安装目录的 zcode2api.exe，否则拒绝（镜像 stop.ps1 的安全检查）。
    pub async fn stop(&mut self) -> Result<()> {
        let Some(ports) = self.read_ports() else {
            self.child = None;
            return Ok(());
        };
        match process_exe(ports.pid) {
            None => {
                self.child = None;
                return Ok(());
            }
            Some(exe) if !same_path(&exe, &self.exe_path) => {
                return Err(ZsError::Gateway(
                    "ports.json 的 pid 对应其他程序，已拒绝结束无关进程".into(),
                ));
            }
            Some(_) => {}
        }
        // 结束整棵进程树（网关可能带 node 子进程）
        #[cfg(windows)]
        {
            run_capture(
                "taskkill",
                &["/F", "/T", "/PID", &ports.pid.to_string()],
                Duration::from_secs(5),
            );
        }
        #[cfg(not(windows))]
        {
            if let Some(mut child) = self.child.take() {
                let _ = child.kill().await;
                let _ = child.wait().await;
            } else {
                let _ = tokio::process::Command::new("kill").arg(ports.pid).status().await;
            }
        }
        self.child = None;
        self.started_at = None;
        let deadline = Instant::now() + STOP_WAIT;
        while Instant::now() < deadline {
            if !crate::procutil::process_alive(ports.pid) {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        Err(ZsError::Gateway(format!("停止网关超时（pid {} 仍在运行）", ports.pid)))
    }

    /// 重启网关：先停再起。运行中的外部实例同样会被结束，是否允许由调用方（界面确认）决定。
    pub async fn restart(&mut self) -> Result<GatewayStatus> {
        self.stop().await?;
        self.start().await
    }
}

// ---------------------------------------------------------------------------
// 运行日志
// ---------------------------------------------------------------------------

/// 网关日志的来源文件（相对 data 目录）：自身滚动日志 + 本应用拉起它时的 stdout 落盘。
const LOG_FILES: [&str; 2] = ["logs/app.log", "service.stdout.log"];
/// 单个文件最多读取的尾部字节数：日志再大也只看最近这些，不会把整个文件读进内存。
const LOG_TAIL_BYTES: u64 = 256 * 1024;
/// 行首时间戳长度（`2026/12/05 02:11:20`），用于跨文件排序。
const TIMESTAMP_LEN: usize = 19;
const LOG_LINE_MAX_CHARS: usize = 400;
const LOG_MAX_LINES: usize = 500;

/// 网关日志的最近若干行：各来源文件只取尾部，按行首时间戳合并排序、去重。
/// 日志里可能夹带令牌/密钥，返回前逐行脱敏。某个来源文件不存在视为没有（不算错误）。
pub fn log_tail(data_dir: &Path, max_lines: usize) -> Result<Vec<String>> {
    let max_lines = max_lines.clamp(1, LOG_MAX_LINES);
    let mut lines: Vec<(String, String)> = Vec::new();
    for relative in LOG_FILES {
        let text = match read_tail(&data_dir.join(relative), LOG_TAIL_BYTES) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(ZsError::msg(format!("读取网关日志失败（{relative}）：{e}"))),
        };
        for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
            let sort_key: String = line.chars().take(TIMESTAMP_LEN).collect();
            lines.push((sort_key, redact_log_line(line)));
        }
    }
    lines.sort_unstable();
    lines.dedup();
    let skip = lines.len().saturating_sub(max_lines);
    Ok(lines
        .split_off(skip)
        .into_iter()
        .map(|(_, line)| line)
        .collect())
}

/// 只读文件尾部 `max_bytes`。起点落在行中间时，被截断的第一行丢弃。
fn read_tail(path: &Path, max_bytes: u64) -> std::io::Result<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    let start = size.saturating_sub(max_bytes);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::with_capacity((size - start) as usize);
    file.read_to_end(&mut bytes)?;
    let mut text = String::from_utf8_lossy(&bytes).to_string();
    if start > 0 {
        if let Some(index) = text.find('\n') {
            text.drain(..=index);
        } else {
            text.clear();
        }
    }
    Ok(text)
}

/// 日志脱敏：JWT（`eyJ…`）、`sk-…` 形态的密钥、`Bearer ` 之后的令牌。
/// 不追求穷举，只挡住最常见的几种凭据形态；每行同时截到 `LOG_LINE_MAX_CHARS` 个字符。
fn redact_log_line(line: &str) -> String {
    fn token_end(text: &str, keep: impl Fn(char) -> bool) -> usize {
        text.char_indices()
            .find(|(_, character)| !keep(*character))
            .map_or(text.len(), |(index, _)| index)
    }
    let is_token_char =
        |character: char| character.is_ascii_alphanumeric() || character == '-' || character == '_';

    let mut out = String::with_capacity(line.len());
    let mut index = 0;
    let mut written = 0usize;
    while let Some(rest) = line.get(index..) {
        let bytes = rest.as_bytes();
        if rest.starts_with("eyJ") {
            let end = token_end(rest, |character| {
                is_token_char(character) || character == '.'
            });
            let token = &rest[..end];
            if token.len() >= 20 && token.bytes().filter(|byte| *byte == b'.').count() >= 2 {
                out.push_str("<jwt>");
                index += end;
                continue;
            }
        }
        if rest.starts_with("sk-") {
            let end = token_end(rest, is_token_char);
            if end >= 12 {
                out.push_str("sk-<redacted>");
                index += end;
                continue;
            }
        }
        if bytes.len() >= 7 && bytes[..7].eq_ignore_ascii_case(b"bearer ") {
            let end = 7 + token_end(&rest[7..], |character| !character.is_whitespace());
            if end >= 15 {
                out.push_str("Bearer <redacted>");
                index += end;
                continue;
            }
        }
        let Some(character) = rest.chars().next() else {
            break;
        };
        out.push(character);
        index += character.len_utf8();
        written += 1;
        if written > LOG_LINE_MAX_CHARS {
            break;
        }
    }
    out.chars().take(LOG_LINE_MAX_CHARS).collect()
}

// ---------------------------------------------------------------------------
// 控制台 / 网关 HTTP 客户端
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GatewayAccount {
    pub id: String,
    pub status: String,
    pub label: Option<String>,
    pub family: Option<String>,
    #[serde(alias = "platform_name")]
    pub platform_name: Option<String>,
    #[serde(alias = "customer_id")]
    pub customer_id: Option<TolerantString>,
    /// 剩余额度（网关侧 billing 口径）
    #[serde(alias = "remaining")]
    pub remaining: Option<Tolerant>,
    #[serde(alias = "pending_total")]
    pub pending_total: Option<Tolerant>,
    #[serde(alias = "group_id")]
    pub group_id: Option<String>,
    #[serde(alias = "card_expires_at")]
    pub card_expires_at: Option<TolerantString>,
    #[serde(alias = "web_cookie_expires_at")]
    pub web_cookie_expires_at: Option<TolerantString>,
    #[serde(alias = "last_error")]
    pub last_error: Option<String>,
    #[serde(alias = "has_zcode_jwt")]
    pub has_zcode_jwt: Option<bool>,
    #[serde(alias = "has_web_jwt")]
    pub has_web_jwt: Option<bool>,
    #[serde(alias = "last_balance")]
    pub last_balance: Option<Tolerant>,
    #[serde(alias = "proxy_url")]
    pub proxy_url: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct GatewayKey {
    pub id: String,
    pub name: Option<String>,
    #[serde(alias = "created_at")]
    pub created_at: Option<TolerantString>,
    #[serde(alias = "updated_at")]
    pub updated_at: Option<TolerantString>,
    #[serde(alias = "last_used_at")]
    pub last_used_at: Option<TolerantString>,
    pub permission: Option<Value>,
    #[serde(alias = "group_id")]
    pub group_id: Option<String>,
    #[serde(alias = "quota_limit")]
    pub quota_limit: Option<Value>,
}

#[derive(Debug, Clone)]
pub struct GatewayClient {
    http: reqwest::Client,
    web_base: String,
    gateway_base: String,
    token: Option<String>,
}

impl GatewayClient {
    pub fn new(web_port: u16, gateway_port: u16) -> Self {
        Self::with_bases(&format!("http://127.0.0.1:{web_port}"), &format!("http://127.0.0.1:{gateway_port}"))
    }

    pub fn with_bases(web_base: &str, gateway_base: &str) -> Self {
        Self {
            // 网关恒为回环地址：绕过系统代理，避免本机代理劫持 127.0.0.1
            http: reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(15))
                .build()
                .expect("reqwest client"),
            web_base: web_base.trim_end_matches('/').to_string(),
            gateway_base: gateway_base.trim_end_matches('/').to_string(),
            token: None,
        }
    }

    pub fn logged_in(&self) -> bool {
        self.token.is_some()
    }

    pub fn restore_token(&mut self, token: Option<String>) {
        self.token = token.filter(|t| !t.is_empty());
    }

    pub async fn healthz(&self) -> Result<HealthInfo> {
        let mut last = ZsError::Gateway("网关未响应".into());
        for base in [&self.web_base, &self.gateway_base] {
            match self.http.get(format!("{base}/healthz")).send().await {
                Ok(response) if response.status().is_success() => {
                    return response
                        .json::<HealthInfo>()
                        .await
                        .map_err(|e| ZsError::Gateway(format!("healthz 响应无法解析：{e}")));
                }
                Ok(response) => last = ZsError::Gateway(format!("healthz 返回 HTTP {}", response.status().as_u16())),
                Err(e) => last = ZsError::Gateway(format!("连接网关失败：{e}")),
            }
        }
        Err(last)
    }

    /// 管理密码换会话 token：`POST /api/auth/login {password}` → `{token}`。
    /// 登录失败（401 / ok:false / 其他非 2xx）统一报网关给的错误文案，不能误报成「会话过期」。
    pub async fn login(&mut self, password: &str) -> Result<()> {
        let response = self
            .http
            .post(format!("{}/api/auth/login", self.web_base))
            .timeout(Duration::from_secs(15))
            .json(&serde_json::json!({ "password": password }))
            .send()
            .await
            .map_err(|e| ZsError::Gateway(format!("连接网关失败：{e}")))?;
        let status = response.status().as_u16();
        let text = response.text().await.unwrap_or_default();
        let data: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if let Some(token) = data.get("token").and_then(Value::as_str).filter(|t| !t.is_empty()) {
            self.token = Some(token.to_string());
            return Ok(());
        }
        if status == 401 || !(200..300).contains(&status) || data.get("ok") == Some(&Value::Bool(false)) {
            return Err(ZsError::Gateway(
                error_message(&data).unwrap_or_else(|| "管理密码错误".into()),
            ));
        }
        Err(ZsError::Gateway(
            "登录响应缺少 token（网关版本可能不兼容）".into(),
        ))
    }

    pub async fn accounts(&self) -> Result<Vec<GatewayAccount>> {
        let data = self.api(Method::GET, "/api/accounts", None, true).await?;
        data.as_array()
            .ok_or_else(|| ZsError::Gateway("/api/accounts 响应不是数组（网关版本可能不兼容）".into()))
            .and_then(|rows| {
                rows.iter()
                    .cloned()
                    .map(serde_json::from_value::<GatewayAccount>)
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(|e| ZsError::Gateway(format!("账号数据解析失败：{e}")))
            })
    }

    /// 把本机当前 ZCode 登录态导入网关账号池（由网关自己读取 ~/.zcode，本应用不经手凭据）。
    pub async fn import_local(&self) -> Result<Value> {
        self.api(Method::POST, "/api/accounts/import-local", Some(&serde_json::json!({})), true)
            .await
    }

    /// 发起一次 OAuth 授权流程：`POST /api/accounts/oauth/start {provider}`。
    ///
    /// 返回 `{ flow_id, authorize_url, expires_at }`。授权在**浏览器里**完成，
    /// 回调由网关自己接（`zcode://oauth/callback`），所以本应用不需要注册协议、也不经手 code。
    pub async fn oauth_start(&self, provider: &str) -> Result<Value> {
        let body = serde_json::json!({ "provider": provider });
        self.api(Method::POST, "/api/accounts/oauth/start", Some(&body), true)
            .await
    }

    /// 查询授权流程状态：`pending | done | failed | expired | cancelled`。
    pub async fn oauth_status(&self, flow_id: &str) -> Result<Value> {
        let id = sanitize_segment(flow_id)?;
        self.api(Method::GET, &format!("/api/accounts/oauth/status/{id}"), None, true)
            .await
    }

    /// 取消授权流程（用户关掉浏览器或超时后收尾，避免网关侧挂着 pending）。
    pub async fn oauth_cancel(&self, flow_id: &str) -> Result<()> {
        let id = sanitize_segment(flow_id)?;
        self.api(Method::POST, &format!("/api/accounts/oauth/cancel/{id}"), None, true)
            .await
            .map(|_| ())
    }

    pub async fn keys(&self) -> Result<Vec<GatewayKey>> {
        let data = self.api(Method::GET, "/api/keys", None, true).await?;
        data.as_array()
            .ok_or_else(|| ZsError::Gateway("/api/keys 响应不是数组（网关版本可能不兼容）".into()))
            .and_then(|rows| {
                rows.iter()
                    .cloned()
                    .map(serde_json::from_value::<GatewayKey>)
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(|e| ZsError::Gateway(format!("密钥数据解析失败：{e}")))
            })
    }

    /// 新建网关密钥：`POST /api/keys {name}` → 含一次性 `secret`。
    pub async fn create_key(&self, name: &str) -> Result<Value> {
        self.api(Method::POST, "/api/keys", Some(&serde_json::json!({ "name": name })), true)
            .await
    }

    pub async fn delete_key(&self, id: &str) -> Result<()> {
        let id = sanitize_segment(id)?;
        self.api(Method::DELETE, &format!("/api/keys/{id}"), None, true).await?;
        Ok(())
    }

    /// `GET /api/usage/stats?hours=N`（原样透传，字段见控制台 usage 页）。
    /// 控制台只给分组数组、不给总数，这里补上 `totalRequests` / `okRequests` / `totalTokens`
    /// 供界面直接显示（见 `usage_totals`）。
    pub async fn usage_stats(&self, hours: u32) -> Result<Value> {
        let mut data = self
            .api(
                Method::GET,
                &format!("/api/usage/stats?hours={}", hours.clamp(1, 24 * 30)),
                None,
                true,
            )
            .await?;
        let totals = usage_totals(&data);
        if let Some(object) = data.as_object_mut() {
            object.insert("totalRequests".into(), Value::from(totals.requests));
            object.insert("okRequests".into(), Value::from(totals.ok));
            object.insert("totalTokens".into(), Value::from(totals.tokens));
        }
        Ok(data)
    }

    /// 网关侧可用模型：`GET <gateway>/v1/models`（Bearer 网关密钥）。
    pub async fn models(&self, api_key: &str) -> Result<Vec<String>> {
        let response = self
            .http
            .get(format!("{}/v1/models", self.gateway_base))
            .bearer_auth(api_key)
            .send()
            .await
            .map_err(|e| ZsError::Gateway(format!("连接网关失败：{e}")))?;
        let status = response.status().as_u16();
        if status == 401 || status == 403 {
            // /v1 的 401/403 是 Bearer 网关密钥被拒，不是管理控制台会话过期。
            // 网关返回 {"error":{"code":"invalid_api_key","message":"无效密钥"}}，把真实原因带出来。
            let body: Value = response.json().await.unwrap_or(Value::Null);
            let reason = body
                .get("error")
                .and_then(|e| {
                    e.as_str()
                        .map(|s| s.to_string())
                        .or_else(|| e.get("message").and_then(Value::as_str).map(|s| s.to_string()))
                })
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("HTTP {status}"));
            return Err(ZsError::GatewayKeyInvalid(reason));
        }
        let data: Value = response
            .json()
            .await
            .map_err(|e| ZsError::Gateway(format!("/v1/models 响应无法解析：{e}")))?;
        if !(200..300).contains(&status) {
            return Err(ZsError::Gateway(error_message(&data).unwrap_or_else(|| format!("HTTP {status}"))));
        }
        Ok(data
            .get("data")
            .and_then(Value::as_array)
            .map(|rows| rows.iter().filter_map(|row| row.get("id").and_then(Value::as_str).map(str::to_string)).collect())
            .unwrap_or_default())
    }

    async fn api(&self, method: Method, path: &str, body: Option<&Value>, auth: bool) -> Result<Value> {
        let mut request = self
            .http
            .request(method, format!("{}{}", self.web_base, path))
            .timeout(Duration::from_secs(15));
        if let Some(body) = body {
            request = request.json(body);
        }
        if auth {
            let token = self
                .token
                .as_deref()
                .ok_or(ZsError::GatewayUnauthorized)?;
            request = request.bearer_auth(token);
        }
        let response = request.send().await.map_err(|e| ZsError::Gateway(format!("连接网关失败：{e}")))?;
        let status = response.status().as_u16();
        let text = response.text().await.unwrap_or_default();
        let data: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if status == 401 {
            return Err(ZsError::GatewayUnauthorized);
        }
        if !(200..300).contains(&status) {
            return Err(ZsError::Gateway(error_message(&data).unwrap_or_else(|| format!("HTTP {status}"))));
        }
        Ok(data)
    }
}

/// 路径片段只允许安全字符，杜绝把任意文本拼进 URL。
fn sanitize_segment(segment: &str) -> Result<String> {
    if segment.is_empty()
        || segment.len() > 128
        || !segment.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(ZsError::Gateway("非法的资源标识".into()));
    }
    Ok(segment.to_string())
}

/// 用量统计的汇总值（控制台接口本身不给总数，由 `usage_totals` 从分组数组汇总）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageTotals {
    pub requests: u64,
    pub ok: u64,
    /// 输入 + 输出 token
    pub tokens: u64,
}

/// 从 `/api/usage/stats` 的分组数组算总数：请求数 = Σ byHour.reqs，token = Σ byHour.(tin + tout)
/// （与控制台 usage 页同口径）。非数字条目按 0 计；没有分组数组时退回显式的 total* 字段。
pub fn usage_totals(stats: &Value) -> UsageTotals {
    let count = |value: Option<&Value>| value.and_then(Value::as_f64).map(|number| number.max(0.0)).unwrap_or(0.0);
    let sum = |rows: Option<&Vec<Value>>, key: &str| {
        rows.map(|rows| rows.iter().map(|row| count(row.get(key))).sum::<f64>())
            .unwrap_or(0.0)
    };
    let field = |name: &str| stats.get(name);
    if let Some(hours) = stats.get("byHour").and_then(Value::as_array) {
        return UsageTotals {
            requests: sum(Some(hours), "reqs") as u64,
            ok: sum(Some(hours), "ok") as u64,
            tokens: (sum(Some(hours), "tin") + sum(Some(hours), "tout")) as u64,
        };
    }
    UsageTotals {
        requests: count(field("totalRequests")) as u64,
        ok: count(field("okRequests")) as u64,
        tokens: count(field("totalTokens")) as u64,
    }
}

fn error_message(data: &Value) -> Option<String> {
    if let Some(text) = data.as_str() {
        return Some(text.to_string());
    }
    ["error", "msg", "message"]
        .iter()
        .find_map(|key| data.get(*key).and_then(Value::as_str))
        .map(str::to_string)
}

mod tolerant {
    use serde::{Deserialize, Deserializer, Serialize};
    use std::fmt;

    /// 接受数字或数字字符串的 f64。
    #[derive(Debug, Clone, Copy, PartialEq, Serialize, Default)]
    pub struct Tolerant(pub f64);

    impl<'de> Deserialize<'de> for Tolerant {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
            let value = serde_json::Value::deserialize(deserializer)?;
            let number = match value {
                serde_json::Value::Number(n) => n.as_f64(),
                serde_json::Value::String(s) => s.trim().replace(',', "").parse::<f64>().ok(),
                _ => None,
            };
            number
                .filter(|n| n.is_finite())
                .map(Tolerant)
                .ok_or_else(|| serde::de::Error::custom("不是有效数字"))
        }
    }

    /// 接受字符串 / 数字 / 布尔的字符串。
    #[derive(Debug, Clone, PartialEq, Serialize, Default)]
    pub struct TolerantString(pub String);

    impl<'de> Deserialize<'de> for TolerantString {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
            let value = serde_json::Value::deserialize(deserializer)?;
            let text = match value {
                serde_json::Value::String(s) => s,
                serde_json::Value::Number(n) => n.to_string(),
                serde_json::Value::Bool(b) => b.to_string(),
                _ => return Err(serde::de::Error::custom("不是字符串或数字")),
            };
            Ok(TolerantString(text))
        }
    }

    impl fmt::Display for TolerantString {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(&self.0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{MockServer, Response};

    #[test]
    fn ports_file_defaults_ports_when_missing() {
        let ports: PortsFile = serde_json::from_str(r#"{"pid":42}"#).unwrap();
        assert_eq!(ports.pid, 42);
        assert_eq!(ports.web_port, DEFAULT_WEB_PORT);
        assert_eq!(ports.gateway_port, DEFAULT_GATEWAY_PORT);
    }

    #[test]
    fn health_info_parses_real_shape() {
        let health: HealthInfo =
            serde_json::from_str(r#"{"backend":"go","inference_driver":"http","ok":true,"scope":"web","ts":1796386899780,"version":"v1.6.6"}"#)
                .unwrap();
        assert!(health.ok);
        assert_eq!(health.version.as_deref(), Some("v1.6.6"));
    }

    #[test]
    fn account_parses_console_snake_case_fields() {
        let account: GatewayAccount = serde_json::from_str(
            r#"{"id":"acc_1","status":"active","label":"主号","family":"zai","platform_name":"Z.ai","remaining":"1200","pending_total":3.5,"customer_id":123456,"card_expires_at":1796605200,"has_zcode_jwt":true,"last_error":"ok"}"#,
        )
        .unwrap();
        assert_eq!(account.id, "acc_1");
        assert_eq!(account.platform_name.as_deref(), Some("Z.ai"));
        assert_eq!(account.remaining, Some(Tolerant(1200.0)));
        assert_eq!(account.pending_total, Some(Tolerant(3.5)));
        assert_eq!(account.customer_id.as_ref().map(|v| v.0.as_str()), Some("123456"));
        assert_eq!(account.has_zcode_jwt, Some(true));
        // 序列化给前端用 camelCase
        let json = serde_json::to_value(&account).unwrap();
        assert_eq!(json["platformName"], "Z.ai");
        assert_eq!(json["cardExpiresAt"], "1796605200");
        assert_eq!(json["remaining"], 1200.0);
    }

    #[test]
    fn sanitize_segment_rejects_path_injection() {
        assert_eq!(sanitize_segment("key_01-AB").unwrap(), "key_01-AB");
        assert!(sanitize_segment("../etc").is_err());
        assert!(sanitize_segment("").is_err());
        assert!(sanitize_segment("a/b?x=1").is_err());
    }

    #[tokio::test]
    async fn client_requires_login_before_console_calls() {
        let server = MockServer::start(vec![]).await;
        let client = GatewayClient::with_bases(&server.origin, &server.origin);
        assert!(matches!(client.accounts().await, Err(ZsError::GatewayUnauthorized)));
        assert!(server.requests().is_empty()); // 未登录不发请求
    }

    #[tokio::test]
    async fn login_then_accounts_with_bearer_token() {
        let server = MockServer::start(vec![
            Response::json(200, r#"{"token":"tok123"}"#),
            Response::json(
                200,
                r#"[{"id":"a1","status":"active","label":"主号","remaining":1200,"platform_name":"zai","has_zcode_jwt":true}]"#,
            ),
        ])
        .await;
        let mut client = GatewayClient::with_bases(&server.origin, &server.origin);
        client.login("pw-secret").await.unwrap();
        assert!(client.logged_in());
        let accounts = client.accounts().await.unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].id, "a1");
        assert_eq!(accounts[0].remaining, Some(Tolerant(1200.0)));

        let requests = server.requests();
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[0].path, "/api/auth/login");
        assert!(requests[0].body.contains("pw-secret"));
        assert_eq!(requests[0].header("authorization"), None); // 登录不带 token
        assert_eq!(requests[1].method, "GET");
        assert_eq!(requests[1].path, "/api/accounts");
        assert_eq!(requests[1].header("authorization"), Some("Bearer tok123"));
    }

    #[tokio::test]
    async fn wrong_password_maps_gateway_error() {
        let server = MockServer::start(vec![Response::json(200, r#"{"ok":false,"error":"管理密码错误"}"#)]).await;
        let mut client = GatewayClient::with_bases(&server.origin, &server.origin);
        let error = client.login("bad").await.unwrap_err();
        assert!(error.to_string().contains("管理密码错误"));
        assert!(!client.logged_in());
    }

    #[tokio::test]
    async fn session_expiry_maps_unauthorized() {
        let server = MockServer::start(vec![Response::json(401, r#"{"error":"未登录或会话过期","ok":false}"#)]).await;
        let mut client = GatewayClient::with_bases(&server.origin, &server.origin);
        client.restore_token(Some("expired".into()));
        assert!(matches!(client.keys().await, Err(ZsError::GatewayUnauthorized)));
    }

    #[tokio::test]
    async fn models_401_reports_invalid_key_not_session_expiry() {
        let server = MockServer::start(vec![Response::json(
            401,
            r#"{"error":{"code":"invalid_api_key","message":"无效密钥","type":"authentication_error"}}"#,
        )])
        .await;
        let client = GatewayClient::with_bases(&server.origin, &server.origin);
        let error = client.models("bad-key").await.unwrap_err();
        assert!(matches!(error, ZsError::GatewayKeyInvalid(_)), "{error:?}");
        let text = error.to_string();
        assert!(text.contains("无效密钥"), "{text}");
        assert!(!text.contains("会话过期"), "{text}");
    }

    #[tokio::test]
    async fn import_local_posts_empty_object() {
        let server = MockServer::start(vec![Response::json(200, r#"{"ok":true,"imported":1}"#)]).await;
        let mut client = GatewayClient::with_bases(&server.origin, &server.origin);
        client.restore_token(Some("tok".into()));
        let result = client.import_local().await.unwrap();
        assert_eq!(result["imported"], 1);
        let requests = server.requests();
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[0].path, "/api/accounts/import-local");
        assert_eq!(requests[0].body, "{}");
        assert_eq!(requests[0].header("content-type"), Some("application/json"));
    }

    #[tokio::test]
    async fn key_delete_uses_sanitized_path() {
        let server = MockServer::start(vec![Response::json(200, r#"{"ok":true}"#)]).await;
        let mut client = GatewayClient::with_bases(&server.origin, &server.origin);
        client.restore_token(Some("tok".into()));
        client.delete_key("k_1").await.unwrap();
        let requests = server.requests();
        assert_eq!(requests[0].method, "DELETE");
        assert_eq!(requests[0].path, "/api/keys/k_1");
    }

    #[tokio::test]
    async fn models_uses_gateway_base_and_key() {
        let web = MockServer::start(vec![]).await;
        let gateway = MockServer::start(vec![Response::json(
            200,
            r#"{"object":"list","data":[{"id":"glm-flash"},{"id":"glm-5.4"}]}"#,
        )])
        .await;
        let client = GatewayClient::with_bases(&web.origin, &gateway.origin);
        let models = client.models("gw-key").await.unwrap();
        assert_eq!(models, vec!["glm-flash", "glm-5.4"]);
        let requests = gateway.requests();
        assert_eq!(requests[0].path, "/v1/models");
        assert_eq!(requests[0].header("authorization"), Some("Bearer gw-key"));
    }

    /// 控制台 v1.6.6 的 `/api/usage/stats` 实测形状：只有分组数组，没有总数。
    const USAGE_STATS_SHAPE: &str = r#"{
        "byAccount": [{"account_id":null,"busy":1,"label":null,"ok":0,"reqs":3,"tokens":120}],
        "byHour": [
            {"avg_ttft":null,"bucket":"2026-12-05 03:00","ok":2,"reqs":2,"tin":100,"tout":20,"treason":0},
            {"avg_ttft":null,"bucket":"2026-12-05 04:00","ok":0,"reqs":1,"tin":30,"tout":0,"treason":1}
        ],
        "byKey": [{"key_id":"k1","name":"zs","reqs":3,"tokens":150}],
        "byModel": [{"model":"m","ok":2,"reqs":3,"tin":130,"tout":20}],
        "byStatus": [{"n":2,"status":"ok"},{"n":1,"status":"error"}],
        "hours":24, "range_end":1, "range_start":0, "time_unit":"hour", "ttft":null, "utc_offset_minutes":480
    }"#;

    #[test]
    fn usage_totals_sum_grouped_rows_from_real_shape() {
        let stats: Value = serde_json::from_str(USAGE_STATS_SHAPE).unwrap();
        let totals = usage_totals(&stats);
        assert_eq!(totals.requests, 3, "请求数 = Σ byHour.reqs");
        assert_eq!(totals.ok, 2);
        assert_eq!(totals.tokens, 150, "token = Σ byHour.(tin + tout)");
    }

    #[test]
    fn usage_totals_fall_back_to_explicit_totals_or_zero() {
        // 以后版本若直接给总数，就原样采用
        let explicit =
            serde_json::json!({ "totalRequests": 7, "totalTokens": 900, "okRequests": 5 });
        let expected = UsageTotals {
            requests: 7,
            ok: 5,
            tokens: 900,
        };
        assert_eq!(usage_totals(&explicit), expected);
        // 分组数组里混进非数字也不能崩：按 0 计
        let junk = serde_json::json!({ "byHour": [{ "reqs": "x", "tin": null, "tout": 4 }, { "reqs": 2 }] });
        let expected = UsageTotals {
            requests: 2,
            ok: 0,
            tokens: 4,
        };
        assert_eq!(usage_totals(&junk), expected);
        assert_eq!(usage_totals(&Value::Null), UsageTotals::default());
    }

    #[tokio::test]
    async fn usage_stats_adds_totals_for_the_ui() {
        let server = MockServer::start(vec![Response::json(200, USAGE_STATS_SHAPE)]).await;
        let mut client = GatewayClient::with_bases(&server.origin, &server.origin);
        client.restore_token(Some("tok".into()));
        let stats = client.usage_stats(24).await.unwrap();
        assert_eq!(stats["totalRequests"], 3);
        assert_eq!(stats["totalTokens"], 150);
        assert_eq!(stats["okRequests"], 2);
        assert_eq!(stats["hours"], 24, "原始字段原样保留");
        let requests = server.requests();
        assert_eq!(requests[0].path, "/api/usage/stats?hours=24");
    }

    #[tokio::test]
    async fn supervisor_reports_not_installed_for_fake_root() {
        let dir = tempfile::tempdir().unwrap();
        assert!(GatewaySupervisor::discover(dir.path().to_str()).is_none());
    }

    #[tokio::test]
    async fn supervisor_status_without_ports_file_is_stopped() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("zcode2api.exe"), b"MZ-fake").unwrap();
        let supervisor = GatewaySupervisor::new(
            dir.path().to_path_buf(),
            SupervisorEnv {
                data_dir: Some(dir.path().join("data")),
                ..Default::default()
            },
        );
        let status = supervisor.status().await;
        assert!(!status.running);
        assert!(!status.managed);
        assert!(status.error.as_deref().unwrap().contains("ports.json"));
        assert!(supervisor.read_admin_password_file().is_none());
    }

    #[tokio::test]
    async fn supervisor_refuses_to_start_missing_binary() {
        let dir = tempfile::tempdir().unwrap();
        let mut supervisor = GatewaySupervisor::new(dir.path().to_path_buf(), SupervisorEnv::default());
        let error = supervisor.start().await.unwrap_err();
        assert!(error.to_string().contains("拉起 zcode2api.exe 失败"));
        assert!(!supervisor.is_managed());
    }

    fn write_log(dir: &Path, relative: &str, text: &str) {
        let path = dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn log_tail_merges_sources_sorts_by_time_and_dedupes() {
        let dir = tempfile::tempdir().unwrap();
        write_log(
            dir.path(),
            "logs/app.log",
            "2026/12/05 02:11:20 Go HTTP 服务已启动\n2026/12/05 02:12:00 处理请求\n",
        );
        write_log(
            dir.path(),
            "service.stdout.log",
            "2026/12/04 20:35:24 旧的启动\n2026/12/05 02:11:20 Go HTTP 服务已启动\n",
        );
        let lines = log_tail(dir.path(), 10).unwrap();
        assert_eq!(
            lines,
            vec![
                "2026/12/04 20:35:24 旧的启动",
                "2026/12/05 02:11:20 Go HTTP 服务已启动",
                "2026/12/05 02:12:00 处理请求",
            ],
            "两份日志按时间合并，同一启动行只保留一条"
        );
        let recent = log_tail(dir.path(), 2).unwrap();
        assert_eq!(recent.len(), 2);
        assert_eq!(
            recent[0], "2026/12/05 02:11:20 Go HTTP 服务已启动",
            "只要最近的 N 行"
        );
        assert_eq!(log_tail(dir.path(), 0).unwrap().len(), 1, "至少返回 1 行");
    }

    #[test]
    fn log_tail_redacts_credentials_and_caps_line_length() {
        let line = redact_log_line(
            "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.abcDEF_-123 key=sk-live-abcdefghijklmnop1234 user=eyJnot-a-token 中文",
        );
        assert_eq!(
            line,
            "Authorization: Bearer <redacted> key=sk-<redacted> user=eyJnot-a-token 中文"
        );
        assert_eq!(
            redact_log_line("token=eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.abcDEF_-123 ok"),
            "token=<jwt> ok"
        );
        assert_eq!(
            redact_log_line(&"x".repeat(1000)).chars().count(),
            LOG_LINE_MAX_CHARS
        );
    }

    #[test]
    fn log_tail_drops_partial_first_line_of_truncated_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut text = String::from("2026/12/05 02:11:19 早于读取窗口的行\n");
        text.push_str(&"x".repeat(LOG_TAIL_BYTES as usize + 10));
        text.push_str("\n2026/12/05 02:11:21 结束\n");
        write_log(dir.path(), "logs/app.log", &text);
        assert_eq!(
            log_tail(dir.path(), 10).unwrap(),
            vec!["2026/12/05 02:11:21 结束"]
        );
    }

    #[test]
    fn log_tail_without_files_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        assert!(log_tail(dir.path(), 50).unwrap().is_empty());
    }

    /// 真机端到端：用隔离数据目录 + 独立端口 + 临时密码启动真实 zcode2api.exe。
    /// 运行：ZS_LIVE_GATEWAY_ROOT=<含 zcode2api.exe 的目录> cargo test -p zs-core gateway_live -- --ignored
    #[tokio::test]
    #[ignore]
    async fn gateway_live_start_login_stop_isolated_instance() {
        let root = std::env::var("ZS_LIVE_GATEWAY_ROOT").expect("ZS_LIVE_GATEWAY_ROOT");
        let dir = tempfile::tempdir().unwrap();
        let mut supervisor = GatewaySupervisor::discover(Some(&root)).expect("gateway root");
        let ports = free_loopback_ports();
        supervisor = GatewaySupervisor::new(
            supervisor.root_dir().to_path_buf(),
            SupervisorEnv {
                data_dir: Some(dir.path().join("data")),
                web_port: Some(ports.0),
                gateway_port: Some(ports.1),
                admin_password: Some("zs-live-test-password".into()),
            },
        );
        let status = supervisor.start().await.expect("start isolated gateway");
        assert!(status.running);
        assert!(status.managed);
        assert_eq!(status.web_port, Some(ports.0));
        let version = status.version.clone().expect("version from healthz");

        let mut client = GatewayClient::new(ports.0, ports.1);
        assert!(client.accounts().await.is_err()); // 未登录
        client.login("zs-live-test-password").await.expect("login");
        let accounts = client.accounts().await.expect("accounts");
        assert!(accounts.is_empty(), "隔离实例账号池应为空");
        let keys = client.keys().await.expect("keys");
        let _ = keys;
        let stats = client.usage_stats(24).await.expect("usage stats");
        assert!(stats.get("byHour").is_some(), "usage stats 应含 byHour：{stats}");
        // 只打印字段名与类型，便于核对界面读取的字段（隔离实例里没有真实数据）
        eprintln!("usage stats shape (empty): {}", shape_of(&stats));
        let created = client.create_key("zs-live-test").await.expect("create key");
        let key_id = created.get("id").and_then(Value::as_str).expect("key id").to_string();
        assert!(created.get("secret").and_then(Value::as_str).is_some(), "新密钥应返回一次性 secret");
        eprintln!("created key shape: {}", shape_of(&created));
        let models = client
            .models(created.get("secret").and_then(Value::as_str).unwrap())
            .await
            .expect("models");
        // 隔离实例账号池为空，模型目录也可能为空；这里只验证接口可用，不假设有模型。
        let _ = models;
        let listed = client.keys().await.expect("keys after create");
        if let Some(row) = listed.first() {
            eprintln!(
                "key row shape: {}",
                shape_of(&serde_json::to_value(row).unwrap_or(Value::Null))
            );
            // 时间字段是元数据（不是凭据），原样打印以确认格式（RFC3339 / 时间戳 / Go 零值）
            eprintln!(
                "key row times: createdAt={:?} lastUsedAt={:?}",
                row.created_at, row.last_used_at
            );
        }
        // 用测试密钥打一个请求：账号池是空的，网关不会转发到上游，但统计里会出现一条记录，
        // 这样才能看到 byStatus / byHour 等数组元素的字段名（界面要用它们算总数）
        let probe = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(20))
            .build()
            .expect("probe client")
            .post(format!("http://127.0.0.1:{}/v1/chat/completions", ports.1))
            .bearer_auth(created.get("secret").and_then(Value::as_str).unwrap())
            .json(&serde_json::json!({ "model": "zs-probe", "messages": [{ "role": "user", "content": "ping" }] }))
            .send()
            .await;
        match probe {
            Ok(response) => eprintln!("probe response: HTTP {}", response.status().as_u16()),
            Err(error) => eprintln!("probe request failed: {error}"),
        }
        let stats = client
            .usage_stats(24)
            .await
            .expect("usage stats after probe");
        eprintln!("usage stats shape (after probe): {}", shape_of(&stats));
        // 控制台不给总数：必须由我们汇总出来，否则界面上的「网关用量」永远是 --
        assert_eq!(
            stats["totalRequests"],
            1,
            "探测请求应计入总请求数：{}",
            shape_of(&stats)
        );
        assert_eq!(stats["okRequests"], 0, "账号池为空，探测请求不可能成功");
        client.delete_key(&key_id).await.expect("delete key");

        // 重启：旧进程结束、新进程就绪，pid 必须变化
        let restarted = supervisor.restart().await.expect("restart");
        assert!(restarted.running);
        assert_ne!(restarted.pid, status.pid, "重启后应是新进程");

        // 日志尾部：隔离数据目录里应有本次启动的记录
        let names: Vec<String> = std::fs::read_dir(supervisor.data_dir())
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.file_name().to_string_lossy().to_string())
                    .collect()
            })
            .unwrap_or_default();
        eprintln!("isolated data dir after restart: {names:?}");
        let tail = log_tail(supervisor.data_dir(), 50).expect("log tail");
        assert!(tail.iter().any(|line| line.contains("HTTP")), "日志里应有启动记录：{tail:?}");

        supervisor.stop().await.expect("stop");
        let after = supervisor.status().await;
        assert!(!after.running);
        assert!(!after.managed);
        let _ = version;
    }

    /// 把 JSON 压成「字段名:类型」的形状描述，不输出任何取值（避免把密钥带进测试输出）。
    fn shape_of(value: &Value) -> String {
        fn walk(value: &Value, out: &mut String) {
            match value {
                Value::Object(map) => {
                    out.push('{');
                    for (index, (key, item)) in map.iter().enumerate() {
                        if index > 0 {
                            out.push_str(", ");
                        }
                        out.push_str(key);
                        out.push_str(": ");
                        walk(item, out);
                    }
                    out.push('}');
                }
                Value::Array(items) => {
                    out.push('[');
                    if let Some(first) = items.first() {
                        walk(first, out);
                    }
                    out.push_str(&format!(" ×{}]", items.len()));
                }
                Value::String(_) => out.push_str("string"),
                Value::Number(_) => out.push_str("number"),
                Value::Bool(_) => out.push_str("bool"),
                Value::Null => out.push_str("null"),
            }
        }
        let mut out = String::new();
        walk(value, &mut out);
        out
    }

    /// 取两个未被占用的回环端口（让 OS 分配后释放；极小概率被抢占，测试可重跑）。
    fn free_loopback_ports() -> (u16, u16) {
        use std::net::TcpListener;
        let first = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let second = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        (first, second)
    }
}
