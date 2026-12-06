//! 切换核心。安全策略对齐 buddy switcher.js 与参考项目 wjsqqj/zcode-switch 的 `switch_to`：
//!   1. ZCode 运行中改登录态文件会被客户端退出时回写覆盖 → 切换前必须关闭（或只杀 agent 子进程）
//!   2. 替换前把当前登录态备份到 .last/，支持一键回滚
//!   3. 原子写：先写 .tmp 再 rename，避免半写损坏登录态
//!   4. 写入失败自动用 .last 恢复
//!   5. 热切换：杀 agent（`zcode.cjs app-server`）子进程，不关主窗口
//!   6. 写入前先按 ZCode 冷启动的判定验收目标登录态（`session` 模块）：能修的修，修不了的
//!      拒绝切换——ZCode 读到不认的凭据不是报错，而是静默清空整个会话
//!   7. 新增护栏：ZCODE_SWITCH_DISABLE_SWITCH=1 时拒绝一切切换/回滚（CI 与 agent 会话环境）。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::Value;

use crate::crypto::CredentialDecryptor;
use crate::error::{Result, ZsError};
use crate::fingerprint::{extract_from, Fingerprint};
use crate::paths::{atomic_write, read_text_file, resolve_zcode_exe, Paths};
use crate::session::prepare_for_zcode;

/// agent 子进程的命令行特征（resources/glm/zcode.cjs app-server --stdio）
pub const AGENT_SIGNATURE: &str = ".cjs app-server";

/// `credential-source` 文件的合法内容：`os` + 换行。ZCode 精确比较、不 trim。
const CREDENTIAL_SOURCE_OS: &str = "os\n";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AgentProc {
    pub pid: u32,
    pub cmdline: String,
}

/// 解析 PowerShell 输出为 [{pid, cmdline}]（纯函数；每行 `pid\tcmdline`，其余忽略）。
pub fn parse_agent_output(text: &str) -> Vec<AgentProc> {
    let mut out = Vec::new();
    for line in text.lines() {
        let Some(tab) = line.find('\t') else { continue };
        if tab == 0 {
            continue;
        }
        let Ok(pid) = line[..tab].trim().parse::<u32>() else { continue };
        if pid == 0 {
            continue;
        }
        out.push(AgentProc { pid, cmdline: line[tab + 1..].to_string() });
    }
    out
}

/// 进程操作后端（测试注入 FakeBackend）。
pub trait ProcessBackend: Send + Sync {
    fn is_zcode_running(&self) -> bool;
    /// 强制结束进程树，返回是否成功
    fn kill_tree(&self, pid: u32) -> bool;
    /// 强制结束全部 ZCode 进程
    fn kill_all_zcode(&self) -> bool;
    /// 列出 agent 子进程；None = 枚举失败（与空数组区分）
    fn list_agents(&self) -> Option<Vec<AgentProc>>;
    fn launch_zcode(&self, exe: &Path) -> Result<()>;
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotState {
    pub credentials: String,
    pub config: Option<String>,
    /// 账号级设备标识：切换后写进 ZCode 的 `telemetry-state.json`，
    /// 让客户端自己发的请求与我们的额度/领卡请求共用同一个设备画像。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_mid: Option<String>,
}

impl SnapshotState {
    pub fn new(credentials: impl Into<String>, config: Option<String>) -> Self {
        Self { credentials: credentials.into(), config, device_mid: None }
    }
}

/// ZCode 网页远程控制的中继口令哈希在 credentials.json 里的键名
const RELAY_PASS_KEY: &str = "web-remote-control:external-relay:pass_hash";

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SwitchOutcome {
    pub was_running: bool,
    pub restarted: bool,
    /// 目标账号本来就是当前登录态：没有杀进程、没有写文件
    pub already_active: bool,
    /// 写入前自动修复过的凭据键（旧版写坏的 enc:v2 信封、账号资料形状）
    pub repaired: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HotSwitchOutcome {
    pub hot: bool,
    pub killed: Vec<u32>,
    pub respawned: bool,
    pub reason: Option<String>,
    /// 新 agent 起来后登录态又被回写（父进程内存里的旧 token 落盘）：建议改用完整切换
    pub writeback: bool,
    /// 写入前自动修复过的凭据键
    pub repaired: Vec<String>,
}

/// 本机 `credentials.json` 的实时状态（区分「被 ZCode 真正清空」与「正在写入时的瞬态不可读」）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveSessionState {
    /// 正常识别出当前登录账号的 `short_id`
    Active(String),
    /// 文件是完整 JSON 对象，但已明确缺少会话键（`oauth:active_provider` 与 `zcodejwttoken` 均不存在）
    Cleared,
    /// 文件被占用、为空或处于半写截断状态（绝不能误判成「ZCode 清空了凭据」）
    Transient,
}

/// 护栏：测试/agent 会话环境禁用切换。
pub fn check_switch_allowed() -> Result<()> {
    if std::env::var("ZCODE_SWITCH_DISABLE_SWITCH").ok().as_deref() == Some("1") {
        return Err(ZsError::SwitchDisabled);
    }
    Ok(())
}

pub struct Switcher {
    backend: Arc<dyn ProcessBackend>,
    paths: Paths,
    /// 按本机 ZCode 主密钥解 / 加密凭据；主密钥只在首次用到时读一次凭据管理器
    decryptor: CredentialDecryptor,
    /// 护栏开关（构造时读 ZCODE_SWITCH_DISABLE_SWITCH，测试可显式指定，避免并行测试读全局环境变量）
    guard_enabled: bool,
}

impl Switcher {
    pub fn new(backend: Arc<dyn ProcessBackend>, paths: Paths) -> Self {
        let decryptor = CredentialDecryptor::new(paths.credentials_file.clone());
        Self {
            backend,
            paths,
            decryptor,
            guard_enabled: std::env::var("ZCODE_SWITCH_DISABLE_SWITCH").ok().as_deref() == Some("1"),
        }
    }

    /// 显式指定护栏状态（测试/嵌入式调用用）。
    pub fn with_guard(mut self, deny_switching: bool) -> Self {
        self.guard_enabled = deny_switching;
        self
    }

    /// 测试专用：注入固定的 os 主密钥，不访问凭据管理器。
    #[cfg(test)]
    fn with_test_os_key(mut self, key: [u8; 32]) -> Self {
        self.decryptor = CredentialDecryptor::with_test_os_key(self.paths.credentials_file.clone(), key);
        self
    }

    fn check_allowed(&self) -> Result<()> {
        if self.guard_enabled {
            return Err(ZsError::SwitchDisabled);
        }
        Ok(())
    }

    fn read_current_state(&self) -> Result<SnapshotState> {
        let credentials = read_text_file(&self.paths.credentials_file)
            .ok_or_else(|| ZsError::msg(format!("读取登录态失败：{} 不存在", self.paths.credentials_file.display())))?;
        Ok(SnapshotState::new(credentials, read_text_file(&self.paths.config_file)))
    }

    /// 备份当前登录态到 .last/（切换前调用）。
    /// 若当前登录态已被清空（无身份），而 `.last/` 里已有有效登录态，则保留旧备份不被空会话覆盖。
    pub fn backup_current(&self) -> Result<()> {
        let state = self.read_current_state()?;
        if self.identity_of(&state.credentials).is_none()
            && self.read_last_backup_fingerprint(&self.decryptor).is_some()
        {
            tracing::warn!("当前登录态为空，保留 .last/ 中已有的有效回滚备份");
            return Ok(());
        }
        std::fs::create_dir_all(self.paths.last_backup_dir())?;
        atomic_write(&self.paths.last_backup_dir().join("credentials.json"), &state.credentials)?;
        match &state.config {
            Some(config) => atomic_write(&self.paths.last_backup_dir().join("config.json"), config)?,
            None => {
                let target = self.paths.last_backup_dir().join("config.json");
                let _ = std::fs::remove_file(target);
            }
        }
        Ok(())
    }

    pub fn has_last_backup(&self) -> bool {
        let dir = self.paths.last_backup_dir();
        dir.join("credentials.json").is_file()
    }

    fn identity_of(&self, credentials: &str) -> Option<Fingerprint> {
        let value: Value = serde_json::from_str(credentials).ok()?;
        extract_from(&self.decryptor, &value, None)
    }

    /// 目标快照是否就是当前登录态（按 user_id 判定）。
    /// 判不出身份时保守返回 false——仍走完整流程，不做危险的“跳过”。
    pub fn is_same_login(&self, target: &SnapshotState) -> bool {
        let Some(live) = read_text_file(&self.paths.credentials_file) else { return false };
        let (Some(live_id), Some(target_id)) = (self.identity_of(&live), self.identity_of(&target.credentials))
        else {
            return false;
        };
        !live_id.user_id.trim().is_empty() && live_id.user_id == target_id.user_id
    }

    /// 当前登录态的账号标识（short_id）；凭据缺失或被清空时返回 None。
    pub fn live_short_id(&self) -> Option<String> {
        let live = read_text_file(&self.paths.credentials_file)?;
        self.identity_of(&live).map(|fp| fp.short_id)
    }

    /// 结构化检查本机 `credentials.json` 状态，供切换后盯梢循环区分「瞬态写入」与「会话被清空」。
    pub fn inspect_live_session(&self) -> LiveSessionState {
        let Ok(raw) = std::fs::read_to_string(&self.paths.credentials_file) else {
            return LiveSessionState::Transient;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return LiveSessionState::Transient;
        }
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(trimmed) else {
            return LiveSessionState::Transient;
        };
        if let Some(fp) = extract_from(&self.decryptor, &Value::Object(obj.clone()), None) {
            return LiveSessionState::Active(fp.short_id);
        }
        let has_provider = obj.get("oauth:active_provider").and_then(Value::as_str).is_some();
        let has_jwt = obj.get("zcodejwttoken").and_then(Value::as_str).is_some();
        if !has_provider && !has_jwt {
            LiveSessionState::Cleared
        } else {
            LiveSessionState::Transient
        }
    }

    /// 写入 ZCode 之前的验收预处理（规则见 `session` 模块）：修掉已知的旧写法、换新的会话代号，
    /// 再按 ZCode 冷启动的判定逐项核对。有问题就返回 Err——此时还没杀进程、没写文件。
    fn prepare_target(&self, target: &SnapshotState) -> Result<(SnapshotState, Vec<String>)> {
        let credentials: Value = serde_json::from_str(&target.credentials)
            .map_err(|e| ZsError::msg(format!("目标账号快照不完整（credentials 不是有效 JSON）：{e}")))?;
        let (prepared, repaired) = prepare_for_zcode(&self.decryptor, &credentials, crate::store::now_ms())?;
        let mut prepared = prepared;
        // 清理与账号绑定的派生缓存键（account-provider:account:*），避免残留旧账号身份导致 ZCode 刷新失败
        if let Some(map) = prepared.as_object_mut() {
            map.retain(|k, _| !k.starts_with("account-provider:account:"));
        }
        self.preserve_relay_pass_hash(&mut prepared);
        let state = SnapshotState {
            credentials: serde_json::to_string_pretty(&prepared)?,
            config: target.config.clone(),
            device_mid: target.device_mid.clone(),
        };
        Ok((state, repaired))
    }

    /// 把当前登录态里的远程控制中继口令哈希带进目标登录态。
    ///
    /// 这个键跟**设备**走而不是跟账号走：整份写入目标快照会让它跟着换成那个账号存快照时的值，
    /// 远程控制的配对口令就每切一次号变一次。当前登录态里没有这个键（或读不出来）就不动目标。
    fn preserve_relay_pass_hash(&self, target: &mut Value) {
        let live = match read_text_file(&self.paths.credentials_file) {
            Some(text) => match serde_json::from_str::<Value>(&text) {
                Ok(live) => live,
                Err(e) => {
                    tracing::warn!("当前登录态不是有效 JSON，跳过中继口令保留：{e}");
                    return;
                }
            },
            None => return,
        };
        let Some(relay) = live.get(RELAY_PASS_KEY) else { return };
        if let Some(map) = target.as_object_mut() {
            map.insert(RELAY_PASS_KEY.to_string(), relay.clone());
        }
    }

    /// 原子写 + 立即回读校验（最多 3 次，间隔递增）。
    ///
    /// 只写一次不够：ZCode 退出瞬间、杀软扫描都可能把内容还原或写空。
    /// 写完必须读回比对 user_id，比中才算成功——这是“以为切成了”的唯一防线。
    fn write_state_verified(&self, target: &SnapshotState) -> Result<()> {
        if target.credentials.trim().is_empty() {
            return Err(ZsError::msg("目标账号快照不完整（credentials 为空）"));
        }
        let want = self.identity_of(&target.credentials);
        let mut last_error: Option<String> = None;
        for attempt in 0..3u32 {
            if let Err(e) = self.write_state_raw(target) {
                last_error = Some(format!("写入登录态失败：{e}"));
            } else {
                self.repair_credential_source(&target.credentials);
                match self.read_back_matches(target, want.as_ref()) {
                    Ok(true) => {
                        // 再等一拍，确认没有被别的进程回写
                        std::thread::sleep(Duration::from_millis(150));
                        if self.read_back_matches(target, want.as_ref()).unwrap_or(false) {
                            return Ok(());
                        }
                        last_error = Some("写入后登录态被回写（被 ZCode 或其他进程覆盖）".into());
                    }
                    Ok(false) => last_error = Some("写入后读回的账号与目标不一致".into()),
                    Err(e) => last_error = Some(e),
                }
            }
            std::thread::sleep(Duration::from_millis(250 + u64::from(attempt) * 250));
        }
        Err(ZsError::msg(last_error.unwrap_or_else(|| "写入登录态校验失败".into())))
    }

    fn read_back_matches(
        &self,
        target: &SnapshotState,
        want: Option<&Fingerprint>,
    ) -> std::result::Result<bool, String> {
        let Some(live) = read_text_file(&self.paths.credentials_file) else {
            return Err("写入后 credentials.json 消失（ZCode 判定凭据库无效会直接清空）".into());
        };
        if live.trim() == target.credentials.trim() {
            return Ok(true);
        }
        match (want, self.identity_of(&live)) {
            (Some(want), Some(got)) => Ok(want.user_id == got.user_id),
            // 解析不出身份（如网关构造的旧快照）→ 只认字节一致，上面已判过
            _ => Ok(false),
        }
    }

    fn write_state_raw(&self, state: &SnapshotState) -> Result<()> {
        atomic_write(&self.paths.credentials_file, &state.credentials)?;
        if self.paths.is_new_gen_provider_config() {
            // 新代际：provider 全在 provider_config.json，config.json 不被读取；
            // 旧快照残留的 config.json 一并清掉，避免与新账号混用
            let _ = std::fs::remove_file(&self.paths.config_file);
            return Ok(());
        }
        match &state.config {
            Some(config) => atomic_write(&self.paths.config_file, config)?,
            // 4.1.2 无 config.json；若旧快照留下了 config.json，清掉避免与目标账号混用
            None => {
                let _ = std::fs::remove_file(&self.paths.config_file);
            }
        }
        Ok(())
    }

    /// `credential-source` 决定 ZCode 用哪种主密钥。ZCode 精确比较文件内容：必须是 `os` + 换行，
    /// 而且这个文件只允许在用系统钥匙串时存在。密文全是 `enc:v2:os:` 却留着别的内容，冷启动
    /// 取不到主密钥，会把凭据清空。
    fn repair_credential_source(&self, credentials: &str) {
        let file = &self.paths.credential_source_file;
        if !file.is_file() {
            return;
        }
        if credentials.contains(crate::crypto::V2_OS_PREFIX) {
            if read_text_file(file).as_deref() != Some(CREDENTIAL_SOURCE_OS) {
                tracing::warn!("credential-source 内容不是 \"os\\n\"，修正（ZCode 精确比较，不符会取不到主密钥）");
                let _ = atomic_write(file, CREDENTIAL_SOURCE_OS);
            }
        } else if credentials.contains(crate::crypto::V2_ENV_PREFIX) {
            // env 方案下这个文件必须不存在：它一旦存在，ZCode 就只会走系统钥匙串
            tracing::warn!("密文用的是 enc:v2:env 却存在 credential-source，移除");
            let _ = std::fs::remove_file(file);
        }
    }

    /// 跨 family 切换（zai ↔ bigmodel）后必须把 `providerFamilyDomain` 对齐到新账号，
    /// 否则 ZCode 仍按上一个账号的域名发请求。
    pub fn align_family_domain(&self, target: &SnapshotState) {
        let Ok(creds) = serde_json::from_str::<Value>(&target.credentials) else { return };
        let Some(provider) = creds
            .get("oauth:active_provider")
            .and_then(Value::as_str)
            .and_then(|raw| self.decryptor.decrypt_opt(raw))
            .map(|p| p.trim().to_lowercase())
            .filter(|p| p == "zai" || p == "bigmodel")
        else {
            return;
        };
        let file = &self.paths.zcode_setting_file;
        let Ok(raw) = std::fs::read_to_string(file) else { return };
        let Ok(mut value) = serde_json::from_str::<Value>(&raw) else {
            tracing::warn!("setting.json 解析失败，跳过 providerFamilyDomain 对齐");
            return;
        };
        let Some(obj) = value.as_object_mut() else { return };
        if obj.get("providerFamilyDomain").and_then(Value::as_str) == Some(provider.as_str()) {
            return;
        }
        obj.insert("providerFamilyDomain".into(), Value::String(provider));
        obj.insert("providerFamilyDomainUpdatedAt".into(), Value::from(crate::store::now_ms()));
        let body = serde_json::to_string_pretty(&value).unwrap_or_default() + "\n";
        if let Err(e) = atomic_write(file, &body) {
            tracing::warn!("setting.json 写回失败（忽略）：{e}");
        }
    }

    /// 清套餐缓存：不清的话新账号会先看到上一个账号的套餐（`coding-plan-cache.json`）。
    fn reset_plan_cache(&self) {
        let file = &self.paths.plan_cache_file;
        if file.is_file() {
            if let Err(e) = std::fs::remove_file(file) {
                tracing::warn!("删除 coding-plan-cache.json 失败（忽略）：{e}");
            }
        }
    }

    /// 把账号设备标识写进 ZCode 的 telemetry-state.json（其余字段保留），
    /// 让客户端自己的请求与我们的额度/领卡请求共用同一份设备画像。
    pub fn apply_device_mid(&self, mid: Option<&str>) {
        let Some(mid) = mid.map(str::trim).filter(|m| !m.is_empty()) else { return };
        let file = &self.paths.telemetry_state_file;
        let mut value = read_text_file(file)
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .filter(Value::is_object)
            .unwrap_or_else(|| Value::Object(Default::default()));
        if value.get("deviceMid").and_then(Value::as_str) == Some(mid) {
            return;
        }
        value["deviceMid"] = Value::String(mid.to_string());
        let body = serde_json::to_string_pretty(&value).unwrap_or_default() + "\n";
        if let Err(e) = atomic_write(file, &body) {
            tracing::warn!("写入 deviceMid 失败（忽略）：{e}");
        }
    }

    fn restore_last(&self) -> Result<()> {
        let credentials = read_text_file(&self.paths.last_backup_dir().join("credentials.json"))
            .ok_or_else(|| ZsError::msg(".last/credentials.json 不存在"))?;
        let config = read_text_file(&self.paths.last_backup_dir().join("config.json"));
        self.write_state_raw(&SnapshotState::new(credentials, config))
    }

    fn kill_all_and_wait(&self, wait_ms: u64) -> bool {
        self.backend.kill_all_zcode();
        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        while Instant::now() < deadline {
            if !self.backend.is_zcode_running() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        !self.backend.is_zcode_running()
    }

    fn launch(&self) -> bool {
        self.launch_with(None)
    }

    /// 手动启动 ZCode（托盘菜单）：用设置里的路径，没设就自动探测。
    /// 已在运行直接报错，不重复拉起第二个实例。
    pub fn launch_zcode(&self) -> Result<PathBuf> {
        if self.backend.is_zcode_running() {
            return Err(ZsError::msg("ZCode 已经在运行"));
        }
        let exe = resolve_zcode_exe(&self.paths)
            .ok_or_else(|| ZsError::msg("找不到 ZCode 程序，请先在「设置 → 切换与窗口」里选择 ZCode.exe"))?;
        self.backend.launch_zcode(&exe)?;
        Ok(exe)
    }

    /// 用指定 exe 启动；`None` 时现场探测。
    /// 切换流程必须在**杀进程之前**先把路径取好——路径发现可能依赖运行中的进程。
    fn launch_with(&self, exe: Option<PathBuf>) -> bool {
        let Some(exe) = exe.or_else(|| resolve_zcode_exe(&self.paths)) else { return false };
        self.backend.launch_zcode(&exe).is_ok()
    }

    /// 完整切换：验收目标登录态 → 关闭 ZCode（如运行中）→ 备份 → 原子替换 → 可选重启。
    pub async fn apply_state(&self, target: &SnapshotState, restart: bool) -> Result<SwitchOutcome> {
        self.check_allowed()?;
        if target.credentials.trim().is_empty() {
            return Err(ZsError::msg("目标账号快照不完整"));
        }
        // ZCode 冷启动会不会接受这份登录态：先修掉已知的旧写法，再逐项核对。
        // 不通过就到此为止——还没杀进程、没写文件
        let (target, repaired) = self.prepare_target(target)?;
        let target = &target;
        let was_running = self.backend.is_zcode_running();
        // 已经是这个账号：不杀进程、不写文件（无谓的杀进程本身就是风险）
        if self.is_same_login(target) {
            self.apply_device_mid(target.device_mid.as_deref());
            return Ok(SwitchOutcome {
                was_running,
                restarted: false,
                already_active: true,
                repaired: Vec::new(),
            });
        }
        // 先解析 exe：兜底依赖「运行中的进程」，杀掉后就取不到了
        let exe = if restart { resolve_zcode_exe(&self.paths) } else { None };
        if was_running && !self.kill_all_and_wait(8000) {
            return Err(ZsError::msg("关闭 ZCode 超时，已取消切换（避免登录态被回写损坏）"));
        }
        self.backup_current()?;
        if let Err(e) = self.write_state_verified(target) {
            let _ = self.restore_last();
            return Err(ZsError::msg(format!("{e}，已自动回滚到切换前的登录态")));
        }
        self.align_family_domain(target);
        self.reset_plan_cache();
        self.apply_device_mid(target.device_mid.as_deref());
        let mut restarted = false;
        if restart {
            restarted = self.launch_with(exe);
            if !restarted {
                tracing::warn!("登录态已切换，但启动 ZCode 失败");
            }
        }
        if !repaired.is_empty() {
            tracing::info!(target: "zs::switcher", repaired = ?repaired, "写入前修复了目标登录态的凭据格式");
        }
        Ok(SwitchOutcome { was_running, restarted, already_active: false, repaired })
    }

    /// 热切换：验收目标登录态 → 杀掉全部 agent 子进程 → 原子替换登录态 → 轮询父进程重新拉起。
    /// hot=false 表示不具备热切换条件，调用方应回退完整切换。
    pub async fn hot_switch_state(&self, target: &SnapshotState, respawn_wait_ms: u64) -> Result<HotSwitchOutcome> {
        self.check_allowed()?;
        if target.credentials.trim().is_empty() {
            return Err(ZsError::msg("目标账号快照不完整"));
        }
        let Some(agents) = self.backend.list_agents() else {
            return Ok(HotSwitchOutcome {
                hot: false,
                killed: vec![],
                respawned: false,
                writeback: false,
                reason: Some("无法枚举 ZCode 子进程".into()),
                repaired: vec![],
            });
        };
        if agents.is_empty() {
            return Ok(HotSwitchOutcome {
                hot: false,
                killed: vec![],
                respawned: false,
                writeback: false,
                reason: Some("ZCode 没有 agent 子进程在运行".into()),
                repaired: vec![],
            });
        }
        // ZCode 冷启动（新 agent 启动）会不会接受这份登录态：不通过就到此为止，还没杀进程
        let (target, repaired) = self.prepare_target(target)?;
        let target = &target;
        // 已经是这个账号：不杀 agent
        if self.is_same_login(target) {
            self.apply_device_mid(target.device_mid.as_deref());
            return Ok(HotSwitchOutcome {
                hot: true,
                killed: vec![],
                respawned: false,
                writeback: false,
                reason: Some("已经是当前账号".into()),
                repaired: vec![],
            });
        }
        let killed: Vec<u32> = agents.iter().map(|a| a.pid).collect();
        for pid in &killed {
            self.backend.kill_tree(*pid);
        }
        tokio::time::sleep(Duration::from_millis(700)).await; // 等文件句柄释放

        self.backup_current()?;
        if let Err(e) = self.write_state_verified(target) {
            let _ = self.restore_last();
            return Err(ZsError::msg(format!("{e}，已自动回滚到切换前的登录态")));
        }
        self.align_family_domain(target);
        self.reset_plan_cache();
        self.apply_device_mid(target.device_mid.as_deref());

        // 轮询等父进程重新拉起 agent（新 agent 读到的就是刚写入的新登录态）
        let deadline = Instant::now() + Duration::from_millis(respawn_wait_ms);
        let mut respawned = false;
        while Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(600)).await;
            if let Some(now) = self.backend.list_agents() {
                if now.iter().any(|a| !killed.contains(&a.pid)) {
                    respawned = true;
                    break;
                }
            }
        }
        // 父进程内存里还是旧 token，可能把登录态写回去——这是热切换唯一的真实风险，
        // 探测到就明确告知，让上层建议改用完整切换。
        let writeback = respawned
            && !self
                .read_back_matches(target, self.identity_of(&target.credentials).as_ref())
                .unwrap_or(false);
        if writeback {
            tracing::warn!("热切换后登录态被回写，建议改用完整切换");
        }
        if !repaired.is_empty() {
            tracing::info!(target: "zs::switcher", repaired = ?repaired, "写入前修复了目标登录态的凭据格式");
        }
        Ok(HotSwitchOutcome { hot: true, killed, respawned, writeback, reason: None, repaired })
    }

    /// 回滚到上次切换前的登录态。
    pub async fn rollback(&self, restart: bool) -> Result<SwitchOutcome> {
        self.check_allowed()?;
        if !self.has_last_backup() {
            return Err(ZsError::msg("没有可回滚的备份（.last 不存在）"));
        }
        let was_running = self.backend.is_zcode_running();
        if was_running && !self.kill_all_and_wait(8000) {
            return Err(ZsError::msg("关闭 ZCode 超时"));
        }
        self.restore_last()?;
        let mut restarted = false;
        if restart {
            restarted = self.launch();
        }
        Ok(SwitchOutcome { was_running, restarted, already_active: false, repaired: Vec::new() })
    }

    /// .last 备份的账号指纹（用于「切回上次账号」）。
    pub fn read_last_backup_fingerprint(&self, decryptor: &CredentialDecryptor) -> Option<Fingerprint> {
        let dir = self.paths.last_backup_dir();
        let credentials = serde_json::from_str::<serde_json::Value>(&read_text_file(&dir.join("credentials.json"))?).ok()?;
        let config = read_text_file(&dir.join("config.json")).and_then(|t| serde_json::from_str(&t).ok());
        extract_from(decryptor, &credentials, config.as_ref())
    }
}

// ---------------------------------------------------------------------------
// Windows 实现：tasklist / taskkill / powershell，全部带超时（WMI 拥塞防挂起）
// ---------------------------------------------------------------------------

#[cfg(windows)]
pub struct WindowsBackend;

#[cfg(windows)]
const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(windows)]
impl WindowsBackend {
    /// 同步运行外部命令并捕获 stdout；超时返回 None。
    fn run(program: &str, args: &[&str], timeout: Duration) -> Option<String> {
        use std::io::Read;
        use std::process::{Command, Stdio};
        use std::os::windows::process::CommandExt;

        let mut child = Command::new(program)
            .args(args)
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .stdin(Stdio::null())
            .spawn()
            .ok()?;
        let mut stdout = child.stdout.take()?;
        let reader = std::thread::spawn(move || {
            let mut buffer = String::new();
            let _ = stdout.read_to_string(&mut buffer);
            buffer
        });
        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(_) => return None,
            }
        }
        let _ = child.wait();
        let output = reader.join().ok()?;
        Some(output)
    }

    /// 当前所有 `ZCode.exe` 进程的 PID（Electron 是多进程同名，返回全部）。
    fn zcode_pids(&self) -> Vec<u32> {
        WindowsBackend::run(
            "tasklist",
            &["/FI", "IMAGENAME eq ZCode.exe", "/NH", "/FO", "CSV"],
            COMMAND_TIMEOUT,
        )
        .map(|out| crate::procutil::parse_tasklist_pids(&out))
        .unwrap_or_default()
    }
}

#[cfg(windows)]
impl ProcessBackend for WindowsBackend {
    fn is_zcode_running(&self) -> bool {
        // 查询失败时保守认为「在运行」：在 ZCode 活着时改凭据会被它退出回写覆盖，
        // 更糟的是可能让它判为无效登录态而清空文件。宁可直接拒绝切换。
        match WindowsBackend::run(
            "tasklist",
            &["/FI", "IMAGENAME eq ZCode.exe", "/NH", "/FO", "CSV"],
            COMMAND_TIMEOUT,
        ) {
            Some(out) => !crate::procutil::parse_tasklist_pids(&out).is_empty(),
            None => true,
        }
    }

    fn kill_tree(&self, pid: u32) -> bool {
        WindowsBackend::run("taskkill", &["/F", "/T", "/PID", &pid.to_string()], COMMAND_TIMEOUT).is_some()
    }

    /// 强杀全部 ZCode 进程。**必须先摘托盘图标再杀**：`taskkill /F` 走 TerminateProcess，
    /// 进程来不及 `NIM_DELETE`，图标所有权随进程死亡丢失，通知区域会残留点不动的幽灵图标，
    /// 且每强杀一次累加一个。摘除逻辑见 `trayicon` 模块。
    fn kill_all_zcode(&self) -> bool {
        let pids = self.zcode_pids();
        if !pids.is_empty() {
            let removed = crate::trayicon::remove_tray_icons(&pids);
            if removed == 0 {
                tracing::warn!(target: "zs::switcher", "未摘到 ZCode 托盘图标（窗口类或注册方式可能变化），继续强制结束");
            } else {
                tracing::debug!(target: "zs::switcher", removed, "已摘除 ZCode 托盘图标，避免幽灵图标");
            }
        }
        WindowsBackend::run("taskkill", &["/F", "/T", "/IM", "ZCode.exe"], COMMAND_TIMEOUT).is_some()
    }

    fn list_agents(&self) -> Option<Vec<AgentProc>> {
        let script = format!(
            "Get-CimInstance Win32_Process | Where-Object {{ $_.Name -eq 'ZCode.exe' -and $_.CommandLine -like '*{AGENT_SIGNATURE}*' }} | ForEach-Object {{ [string]$_.ProcessId + [char]9 + $_.CommandLine }}"
        );
        let output = WindowsBackend::run("powershell", &["-NoProfile", "-Command", &script], COMMAND_TIMEOUT)?;
        Some(parse_agent_output(&output))
    }

    fn launch_zcode(&self, exe: &Path) -> Result<()> {
        use std::os::windows::process::CommandExt;
        use std::process::Command;
        let exe_str = exe.to_string_lossy().to_string();
        Command::new("cmd")
            .args(["/C", "start", "", &exe_str])
            // Electron 应用一旦继承 ELECTRON_RUN_AS_NODE，就会以纯 Node 模式启动：
            // 不开窗口、不写日志、立刻以退出码 0 结束——表现为「启动了但进程不存在」。
            // NODE_OPTIONS 里的 --require 也会被 ZCode 的 Node 子进程继承，一并清掉。
            .env_remove("ELECTRON_RUN_AS_NODE")
            .env_remove("NODE_OPTIONS")
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map(|_| ())
            .map_err(ZsError::Io)
    }
}

// 跨平台占位实现（首发 Windows；macOS/Linux 的热切换不在本期范围）
#[cfg(not(windows))]
pub struct StubBackend;
#[cfg(not(windows))]
impl ProcessBackend for StubBackend {
    fn is_zcode_running(&self) -> bool { false }
    fn kill_tree(&self, _pid: u32) -> bool { false }
    fn kill_all_zcode(&self) -> bool { false }
    fn list_agents(&self) -> Option<Vec<AgentProc>> { None }
    fn launch_zcode(&self, _exe: &Path) -> Result<()> { Err(ZsError::msg("当前平台暂不支持拉起 ZCode")) }
}

pub fn default_backend() -> Arc<dyn ProcessBackend> {
    #[cfg(windows)]
    {
        Arc::new(WindowsBackend)
    }
    #[cfg(not(windows))]
    {
        Arc::new(StubBackend)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{encrypt_payload, seal_v2, Envelope, V2_OS_PREFIX};
    use base64::Engine as _;
    use std::sync::Mutex;

    #[derive(Default)]
    struct FakeBackendInner {
        running: bool,
        agents: Option<Vec<AgentProc>>,
        killed: Vec<u32>,
        launched: usize,
    }

    struct FakeBackend {
        inner: Mutex<FakeBackendInner>,
    }

    impl FakeBackend {
        fn new(running: bool, agents: Option<Vec<AgentProc>>) -> Arc<Self> {
            Arc::new(Self { inner: Mutex::new(FakeBackendInner { running, agents, ..Default::default() }) })
        }
    }

    impl ProcessBackend for FakeBackend {
        fn is_zcode_running(&self) -> bool {
            self.inner.lock().unwrap().running
        }
        fn kill_tree(&self, pid: u32) -> bool {
            let mut inner = self.inner.lock().unwrap();
            inner.killed.push(pid);
            // 模拟父进程 respawn：杀掉 agent 后出现一个新 pid
            inner.agents = Some(vec![AgentProc { pid: pid + 1, cmdline: "respawned".into() }]);
            true
        }
        fn kill_all_zcode(&self) -> bool {
            self.inner.lock().unwrap().running = false;
            true
        }
        fn list_agents(&self) -> Option<Vec<AgentProc>> {
            self.inner.lock().unwrap().agents.clone()
        }
        fn launch_zcode(&self, _exe: &Path) -> Result<()> {
            self.inner.lock().unwrap().launched += 1;
            Ok(())
        }
    }

    const KEY: [u8; 32] = [7u8; 32];
    const OTHER_KEY: [u8; 32] = [9u8; 32];
    const REVISION_KEY: &str = "oauth:session_revision";

    /// 固定主密钥的 Switcher（不碰凭据管理器），ZCode 目录指向临时目录
    fn test_switcher(backend: Arc<dyn ProcessBackend>) -> (Switcher, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut paths = Paths::resolve();
        paths.data_dir = dir.path().to_path_buf();
        paths.credentials_file = dir.path().join("credentials.json");
        paths.config_file = dir.path().join("config.json");
        paths.credential_source_file = dir.path().join("credential-source");
        paths.zcode_setting_file = dir.path().join("setting.json");
        // 测试目录里不存在 provider_config.json → 走旧代际分支（会写 config.json）
        paths.provider_config_file = dir.path().join("provider_config.json");
        paths.plan_cache_file = dir.path().join("coding-plan-cache.json");
        paths.telemetry_state_file = dir.path().join("telemetry-state.json");
        std::fs::write(&paths.credentials_file, "{\"old\":true}").unwrap();
        (Switcher::new(backend, paths).with_test_os_key(KEY), dir)
    }

    fn jwt_for(user_id: &str) -> String {
        let payload = serde_json::json!({ "user_id": user_id });
        format!(
            "h.{}.s",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.to_string())
        )
    }

    /// 带 exp 的 JWT（exp = 现在 + 偏移毫秒）
    fn expiring_jwt_for(user_id: &str, exp_offset_ms: i64) -> String {
        let payload = serde_json::json!({
            "user_id": user_id,
            "exp": (crate::store::now_ms() + exp_offset_ms) / 1000,
        });
        format!(
            "h.{}.s",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.to_string())
        )
    }

    /// 一份 ZCode 会接受的明文登录态；access_token 带 user_id 标记，便于断言「写进去的就是它」
    fn session_for(user_id: &str) -> Value {
        serde_json::json!({
            "oauth:active_provider": "zai",
            REVISION_KEY: "revision-of-target",
            "zcodejwttoken": jwt_for(user_id),
            "oauth:zai:access_token": format!("access-token-of-{user_id}"),
            "oauth:zai:user_info": serde_json::json!({ "id": user_id, "username": "tester", "displayName": "tester" })
                .to_string(),
        })
    }

    fn target_state() -> SnapshotState {
        SnapshotState::new(session_for("1234000055556666").to_string(), None)
    }

    fn read_credentials(switcher: &Switcher) -> Value {
        serde_json::from_str(&std::fs::read_to_string(&switcher.paths.credentials_file).unwrap()).unwrap()
    }

    fn read_live(switcher: &Switcher) -> String {
        std::fs::read_to_string(&switcher.paths.credentials_file).unwrap()
    }

    /// 会话代号每次切换都换新 uuid（ZCode 自己每次提交会话也换）
    fn assert_fresh_revision(revision: &str) {
        assert!(uuid::Uuid::parse_str(revision).is_ok(), "会话代号应换成新的 uuid：{revision}");
    }

    #[test]
    fn parse_agent_output_lines() {
        let text = "123\tD:\\ZCode\\ZCode.exe D:\\ZCode\\resources\\glm\\zcode.cjs app-server --stdio\r\nnot-a-line\r\n\r\n456\tfoo\r\n0\tzero\r\nabc\tnan\r\n";
        let agents = parse_agent_output(text);
        assert_eq!(agents.len(), 2);
        assert_eq!(agents[0].pid, 123);
        assert!(agents[0].cmdline.contains("app-server"));
        assert_eq!(agents[1].pid, 456);
    }

    #[tokio::test]
    async fn apply_state_writes_and_backups() {
        let backend = FakeBackend::new(false, None);
        let (switcher, dir) = test_switcher(backend);
        let target = target_state();
        let outcome = switcher.apply_state(&target, false).await.unwrap();
        assert!(!outcome.was_running);
        assert!(!outcome.restarted);
        assert!(outcome.repaired.is_empty());
        let written = read_credentials(&switcher);
        for (key, value) in session_for("1234000055556666").as_object().unwrap() {
            if key == REVISION_KEY {
                assert_ne!(written[key], *value, "会话代号不该照抄快照里的旧值");
                continue;
            }
            assert_eq!(written[key], *value, "键 {key} 应原样写入");
        }
        assert_fresh_revision(written[REVISION_KEY].as_str().unwrap());
        let last = std::fs::read_to_string(dir.path().join(".last").join("credentials.json")).unwrap();
        assert!(last.contains("\"old\""));
        // 回滚恢复
        switcher.rollback(false).await.unwrap();
        let restored = read_live(&switcher);
        assert!(restored.contains("\"old\""));
    }

    #[tokio::test]
    async fn hot_switch_kills_agents_and_detects_respawn() {
        let backend = FakeBackend::new(true, Some(vec![AgentProc { pid: 100, cmdline: "a".into() }]));
        let (switcher, _dir) = test_switcher(backend.clone());
        let outcome = switcher.hot_switch_state(&target_state(), 2000).await.unwrap();
        assert!(outcome.hot);
        assert_eq!(outcome.killed, vec![100]);
        assert!(outcome.respawned); // FakeBackend 在 kill 后模拟出 pid 101
        assert!(outcome.repaired.is_empty());
        let credentials = read_live(&switcher);
        assert!(credentials.contains("access-token-of-1234000055556666"));
    }

    #[tokio::test]
    async fn hot_switch_falls_back_when_no_agents() {
        let backend = FakeBackend::new(true, Some(vec![]));
        let (switcher, _dir) = test_switcher(backend);
        let outcome = switcher.hot_switch_state(&target_state(), 1000).await.unwrap();
        assert!(!outcome.hot);
        assert!(outcome.reason.as_deref().unwrap().contains("没有 agent"));
        // 快照未被写入（未进入备份/写入阶段）
        assert!(read_live(&switcher).contains("\"old\""));
    }

    #[tokio::test]
    async fn hot_switch_falls_back_when_enumeration_fails() {
        let backend = FakeBackend::new(true, None);
        let (switcher, _dir) = test_switcher(backend);
        let outcome = switcher.hot_switch_state(&target_state(), 1000).await.unwrap();
        assert!(!outcome.hot);
        assert!(outcome.reason.as_deref().unwrap().contains("枚举"));
    }

    #[tokio::test]
    async fn switch_guard_rejects_when_disabled() {
        // 用实例级护栏，避免并行测试互相污染全局环境变量
        let backend = FakeBackend::new(false, None);
        let (switcher, _dir) = test_switcher(backend);
        let guarded = Switcher::new(default_backend(), switcher.paths.clone()).with_guard(true);
        let err = guarded.apply_state(&target_state(), false).await.unwrap_err();
        assert!(matches!(err, ZsError::SwitchDisabled));
        let err = guarded.hot_switch_state(&target_state(), 100).await.unwrap_err();
        assert!(matches!(err, ZsError::SwitchDisabled));
        let err = guarded.rollback(false).await.unwrap_err();
        assert!(matches!(err, ZsError::SwitchDisabled));
    }

    #[tokio::test]
    async fn apply_state_rejects_incomplete_snapshot() {
        let backend = FakeBackend::new(false, None);
        let (switcher, _dir) = test_switcher(backend);
        let err = switcher
            .apply_state(&SnapshotState::new("  ", None), false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("不完整"));
        let err = switcher
            .apply_state(&SnapshotState::new("not json", None), false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("不是有效 JSON"), "{err}");
    }

    #[test]
    fn last_backup_fingerprint() {
        let backend = FakeBackend::new(false, None);
        let (switcher, dir) = test_switcher(backend);
        let payload = serde_json::json!({ "user_id": "9999000011112222" });
        let jwt = format!(
            "h.{}.s",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.to_string())
        );
        let credentials = serde_json::json!({ "zcodejwttoken": jwt, "oauth:active_provider": "zai" });
        std::fs::create_dir_all(dir.path().join(".last")).unwrap();
        std::fs::write(
            dir.path().join(".last").join("credentials.json"),
            serde_json::to_string(&credentials).unwrap(),
        )
        .unwrap();
        let fp = switcher
            .read_last_backup_fingerprint(&CredentialDecryptor::new(dir.path().join("credentials.json")))
            .unwrap();
        assert_eq!(fp.short_id, "99990000");
    }

    /// 已经登录的就是目标账号 → 不杀进程、不写文件（避免无谓的杀进程风险）。
    #[tokio::test]
    async fn apply_state_skips_when_already_active() {
        let backend = FakeBackend::new(true, None);
        let (switcher, _dir) = test_switcher(backend.clone());
        let live =
            serde_json::json!({ "zcodejwttoken": jwt_for("8888000011112222"), "oauth:active_provider": "zai" }).to_string();
        std::fs::write(&switcher.paths.credentials_file, &live).unwrap();
        // 同一账号、但字节不同（token 刷新过）也要认成「已是当前账号」
        let mut session = session_for("8888000011112222");
        session["extra"] = serde_json::json!("marker");
        let target = SnapshotState::new(session.to_string(), None);
        assert!(switcher.is_same_login(&target));
        let outcome = switcher.apply_state(&target, true).await.unwrap();
        assert!(outcome.already_active);
        assert!(!outcome.restarted);
        assert!(outcome.repaired.is_empty());
        // 文件没被覆盖，进程也没被杀
        assert_eq!(read_live(&switcher), live);
        assert!(backend.inner.lock().unwrap().running);
    }

    /// 跨 family 切换后必须把 setting.json 的 providerFamilyDomain 对齐到新账号。
    #[tokio::test]
    async fn apply_state_aligns_family_domain() {
        let backend = FakeBackend::new(false, None);
        let (switcher, dir) = test_switcher(backend);
        std::fs::write(
            dir.path().join("setting.json"),
            "{\"providerFamilyDomain\":\"bigmodel\",\"theme\":\"dark\"}",
        )
        .unwrap();
        let target = SnapshotState::new(session_for("1111000022223333").to_string(), None);
        switcher.apply_state(&target, false).await.unwrap();
        let setting: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join("setting.json")).unwrap()).unwrap();
        assert_eq!(setting["providerFamilyDomain"], "zai");
        assert!(setting["providerFamilyDomainUpdatedAt"].as_i64().unwrap() > 0);
        // 原有其它键不能被冲掉
        assert_eq!(setting["theme"], "dark");
    }

    /// credential-source 的内容必须是 `os` + 换行（ZCode 精确比较、不 trim）。
    /// 留着 `os `（尾空格）或 `env` 都会让 ZCode 冷启动取不到主密钥、把凭据清空。
    #[tokio::test]
    async fn apply_state_repairs_credential_source() {
        let backend = FakeBackend::new(false, None);
        let (switcher, dir) = test_switcher(backend);
        let sealed_session = |user_id: &str| {
            let mut session = session_for(user_id);
            session["oauth:zai:access_token"] = serde_json::json!(seal_v2("os", &KEY, "access-token").unwrap());
            SnapshotState::new(session.to_string(), None)
        };
        // 每次换一个账号：同一个账号会被判「已是当前账号」而提前返回，走不到写入这一步
        let cases = [("os ", "aaaa000011112222"), ("env\n", "bbbb000011112222"), ("OS\n", "cccc000011112222")];
        for (wrong, user_id) in cases {
            std::fs::write(dir.path().join("credential-source"), wrong).unwrap();
            switcher.apply_state(&sealed_session(user_id), false).await.unwrap();
            let source = std::fs::read_to_string(dir.path().join("credential-source")).unwrap();
            assert_eq!(source, "os\n", "应由 {wrong:?} 修正");
        }
        // 内容已经正确时保持原样
        switcher.apply_state(&sealed_session("dddd000011112222"), false).await.unwrap();
        assert_eq!(std::fs::read_to_string(dir.path().join("credential-source")).unwrap(), "os\n");
    }

    /// 切换后清套餐缓存 + 写设备标识（保留 telemetry 里的其它字段）。
    #[tokio::test]
    async fn apply_state_resets_plan_cache_and_device_mid() {
        let backend = FakeBackend::new(false, None);
        let (switcher, dir) = test_switcher(backend);
        std::fs::write(dir.path().join("coding-plan-cache.json"), "{\"stale\":true}").unwrap();
        std::fs::write(
            dir.path().join("telemetry-state.json"),
            "{\"deviceMid\":\"old-mid\",\"lastDailyActiveDate\":\"2026-12-01\"}",
        )
        .unwrap();
        let mut target = SnapshotState::new(session_for("7777000088889999").to_string(), None);
        target.device_mid = Some("new-mid".into());
        switcher.apply_state(&target, false).await.unwrap();
        assert!(!dir.path().join("coding-plan-cache.json").exists());
        let telemetry: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join("telemetry-state.json")).unwrap()).unwrap();
        assert_eq!(telemetry["deviceMid"], "new-mid");
        assert_eq!(telemetry["lastDailyActiveDate"], "2026-12-01");
    }

    /// 新代际（存在 provider_config.json）不再写 config.json：写了也不会被读，还可能被当脏数据。
    #[tokio::test]
    async fn new_gen_skips_config_json() {
        let backend = FakeBackend::new(false, None);
        let (switcher, dir) = test_switcher(backend);
        std::fs::write(dir.path().join("provider_config.json"), "{}").unwrap();
        let target = SnapshotState::new(session_for("9999000011112222").to_string(), Some("{\"legacy\":true}".into()));
        switcher.apply_state(&target, false).await.unwrap();
        assert!(!dir.path().join("config.json").exists());
    }

    // ---------------- 写入前的 ZCode 验收预检 ----------------

    /// ZCode 不认的登录态写进去只会被它清空会话（= 把账号登出）——必须在动任何东西之前拒绝。
    #[tokio::test]
    async fn apply_state_refuses_session_zcode_would_clear() {
        let backend = FakeBackend::new(true, None);
        let (switcher, _dir) = test_switcher(backend.clone());
        let before = read_live(&switcher);
        let mut session = session_for("2222000033334444");
        session["oauth:active_provider"] = serde_json::json!("openai");
        let error = switcher
            .apply_state(&SnapshotState::new(session.to_string(), None), true)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("未做任何改动") && error.contains("openai"), "{error}");
        // 文件没动、进程没杀、没备份、也没拉起 ZCode
        assert_eq!(read_live(&switcher), before);
        let inner = backend.inner.lock().unwrap();
        assert!(inner.running);
        assert_eq!(inner.launched, 0);
        drop(inner);
        assert!(!switcher.paths.last_backup_dir().exists());
    }

    #[tokio::test]
    async fn hot_switch_refuses_broken_session_without_killing_agents() {
        let backend = FakeBackend::new(true, Some(vec![AgentProc { pid: 100, cmdline: "a".into() }]));
        let (switcher, _dir) = test_switcher(backend.clone());
        let before = read_live(&switcher);
        let mut session = session_for("7777000088889999");
        session["oauth:zai:user_info"] = serde_json::json!(5);
        assert!(switcher.hot_switch_state(&SnapshotState::new(session.to_string(), None), 1000).await.is_err());
        assert!(backend.inner.lock().unwrap().killed.is_empty(), "预检没过就不该杀 agent");
        assert_eq!(read_live(&switcher), before);
    }

    /// 早期版本给网关账号写的是漏指纹的 enc:v2（ZCode 判损坏）：切换前自动修成完整格式
    #[tokio::test]
    async fn apply_state_repairs_legacy_envelopes_before_writing() {
        let backend = FakeBackend::new(false, None);
        let (switcher, _dir) = test_switcher(backend);
        let plain = session_for("5555000066667777");
        let legacy: Value = Value::Object(
            plain
                .as_object()
                .unwrap()
                .iter()
                .map(|(key, value)| {
                    let payload = encrypt_payload(&KEY, value.as_str().unwrap()).unwrap();
                    (key.clone(), serde_json::json!(format!("{V2_OS_PREFIX}{payload}")))
                })
                .collect(),
        );
        let outcome = switcher
            .apply_state(&SnapshotState::new(legacy.to_string(), None), false)
            .await
            .unwrap();
        assert_eq!(outcome.repaired.len(), plain.as_object().unwrap().len());
        let written = read_credentials(&switcher);
        assert_fresh_revision(&switcher.decryptor.decrypt(written[REVISION_KEY].as_str().unwrap()).unwrap());
        for (key, value) in plain.as_object().unwrap() {
            let sealed = written[key].as_str().unwrap();
            assert!(matches!(crate::crypto::envelope_of(sealed), Envelope::V2), "{key} 仍是 ZCode 不认的形状");
            if key == REVISION_KEY {
                continue; // 会话代号已换成新 uuid，上面单独断言过
            }
            assert_eq!(switcher.decryptor.decrypt(sealed).unwrap(), value.as_str().unwrap());
        }
    }

    /// 另一把主密钥加密的值（换过机器 / Windows 账号的快照）：ZCode 解不开，拒绝
    #[tokio::test]
    async fn apply_state_rejects_values_zcode_cannot_decrypt() {
        let backend = FakeBackend::new(false, None);
        let (switcher, _dir) = test_switcher(backend);
        let mut session = session_for("3333000044445555");
        session["oauth:zai:access_token"] = serde_json::json!(seal_v2("os", &OTHER_KEY, "token").unwrap());
        let error = switcher
            .apply_state(&SnapshotState::new(session.to_string(), None), false)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("oauth:zai:access_token") && error.contains("无法解密"), "{error}");
    }

    /// JWT 已过期：ZCode 冷启动会判「login JWT expired」并清会话，拒绝
    #[tokio::test]
    async fn apply_state_rejects_expired_login() {
        let backend = FakeBackend::new(false, None);
        let (switcher, _dir) = test_switcher(backend);
        let mut session = session_for("4444000055556666");
        session["zcodejwttoken"] = serde_json::json!(expiring_jwt_for("4444000055556666", -3_600_000));
        let error = switcher
            .apply_state(&SnapshotState::new(session.to_string(), None), false)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("过期"), "{error}");
    }

    /// bigmodel 账号的 user_info 不能是 zai 原始资料形状（ZCode 只对 zai 系认）：切换前改写成通用形状
    #[tokio::test]
    async fn apply_state_rewrites_profile_shape_zcode_cannot_parse() {
        let backend = FakeBackend::new(false, None);
        let (switcher, _dir) = test_switcher(backend);
        let mut session = session_for("6666000077778888");
        session["oauth:active_provider"] = serde_json::json!("bigmodel");
        let entries = session.as_object_mut().unwrap();
        entries.remove("oauth:zai:access_token");
        entries.remove("oauth:zai:user_info");
        entries.insert("oauth:bigmodel:access_token".into(), serde_json::json!("access-token-of-bigmodel"));
        entries.insert(
            "oauth:bigmodel:user_info".into(),
            serde_json::json!(serde_json::json!({ "user_id": "6666000077778888", "name": "x" }).to_string()),
        );
        let outcome = switcher
            .apply_state(&SnapshotState::new(session.to_string(), None), false)
            .await
            .unwrap();
        assert_eq!(outcome.repaired, vec!["oauth:bigmodel:user_info".to_string()]);
        let written = read_credentials(&switcher);
        let expected = serde_json::json!({
            "id": "6666000077778888",
            "username": "x",
            "displayName": "x",
            "email": "",
            "avatarUrl": "",
        })
        .to_string();
        assert_eq!(written["oauth:bigmodel:user_info"], serde_json::json!(expected));
    }

    /// ZCode 自己写的快照（完整 enc:v2）原样写入，只有会话代号换新（同样加密）
    #[tokio::test]
    async fn apply_state_accepts_fully_encrypted_session() {
        let backend = FakeBackend::new(false, None);
        let (switcher, _dir) = test_switcher(backend);
        let plain = session_for("8888000099990000");
        let sealed: Value = Value::Object(
            plain
                .as_object()
                .unwrap()
                .iter()
                .map(|(key, value)| {
                    (key.clone(), serde_json::json!(seal_v2("os", &KEY, value.as_str().unwrap()).unwrap()))
                })
                .collect(),
        );
        let outcome = switcher.apply_state(&SnapshotState::new(sealed.to_string(), None), false).await.unwrap();
        assert!(outcome.repaired.is_empty());
        let written = read_credentials(&switcher);
        assert_fresh_revision(
            &switcher
                .decryptor
                .decrypt(written[REVISION_KEY].as_str().unwrap())
                .unwrap(),
        );
        for (key, value) in sealed.as_object().unwrap() {
            if key == REVISION_KEY {
                continue;
            }
            assert_eq!(written.get(key), Some(value), "键 {key} 应原样写入");
        }
    }

    #[tokio::test]
    async fn switch_carries_the_device_relay_pass_hash_into_the_target() {
        // 中继口令哈希跟设备走：当前登录态里的这份要覆盖目标快照里存旧了的那份
        let backend = FakeBackend::new(false, None);
        let (switcher, _dir) = test_switcher(backend);
        let mut live = session_for("9999000011112222");
        live[RELAY_PASS_KEY] = serde_json::json!("relay-hash-of-this-device");
        std::fs::write(&switcher.paths.credentials_file, live.to_string()).unwrap();
        let mut stale = session_for("1234000055556666");
        stale[RELAY_PASS_KEY] = serde_json::json!("stale-hash-saved-with-the-snapshot");

        switcher.apply_state(&SnapshotState::new(stale.to_string(), None), false).await.unwrap();

        assert_eq!(read_credentials(&switcher)[RELAY_PASS_KEY], serde_json::json!("relay-hash-of-this-device"));
    }

    #[tokio::test]
    async fn switch_without_relay_pass_hash_writes_the_target_as_is() {
        // 本机没用远程控制：不凭空造键
        let backend = FakeBackend::new(false, None);
        let (switcher, _dir) = test_switcher(backend);

        switcher.apply_state(&target_state(), false).await.unwrap();

        assert!(read_credentials(&switcher).get(RELAY_PASS_KEY).is_none());
    }

    #[test]
    fn relay_pass_hash_is_skipped_when_live_login_is_unreadable() {
        let backend = FakeBackend::new(false, None);
        let (switcher, _dir) = test_switcher(backend);
        let mut target = session_for("1234000055556666");
        std::fs::write(&switcher.paths.credentials_file, "not json").unwrap();

        switcher.preserve_relay_pass_hash(&mut target);

        assert!(target.get(RELAY_PASS_KEY).is_none());
    }
}
