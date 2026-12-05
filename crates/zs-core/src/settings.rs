//! 设置持久化（版本化 + 原子写 + JSON patch 合并）。

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Result, ZsError};
use crate::paths::{atomic_write, read_json_file, Paths};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct GatewaySettings {
    /// sidecar 安装根目录（含 zcode2api.exe）；空 = 自动探测
    pub root_dir: Option<String>,
    /// 控制台管理密码（data/admin-password.txt 的值）
    pub admin_password: String,
    /// /v1 网关调用密钥（控制台「密钥」创建）
    pub gateway_key: String,
    /// 应用启动时自动拉起网关
    pub auto_start: bool,
    /// 切换/回滚完成后自动把当前登录态导入网关账号池（网关在运行才生效）
    pub sync_on_switch: bool,
}

impl Default for GatewaySettings {
    fn default() -> Self {
        Self {
            root_dir: None,
            admin_password: String::new(),
            gateway_key: String::new(),
            auto_start: false,
            sync_on_switch: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    pub version: u32,
    /// 低额度阈值（剩余比例 %）
    pub low_quota_threshold_pct: f64,
    /// 轮询间隔（分钟）
    pub poll_interval_minutes: u32,
    pub auto_poll: bool,
    /// dark | light | system
    pub theme: String,
    /// 热切换（默认开；关闭则完整重启 ZCode）
    pub hot_switch: bool,
    /// 登录态变化时自动捕捉快照
    pub auto_capture_login_state: bool,
    /// 额度不足自动切换
    pub auto_switch: bool,
    /// 窗口透明度 0-30（%）
    pub transparency: f64,
    pub notifications_enabled: bool,
    /// 同账号通知冷却（分钟）
    pub notify_cooldown_minutes: u32,
    /// 点关闭按钮时：true = 收进托盘继续驻留，false = 直接退出
    pub close_to_tray: bool,
    /// 切换账号后自动拉起 ZCode
    pub launch_after_switch: bool,
    /// 界面语言：system | zh | en（只管界面；CLI 的文案由 `zs-cli --lang` 决定，默认中文）
    pub language: String,
    /// 活动探测：后台定期查可领活动，发现新活动时托盘提醒（默认关，省上游请求）
    pub activity_probe: bool,
    /// 自动领取：探测到可领活动就立即尝试领取（验证码仍需人完成）
    pub auto_claim: bool,
    /// 到点自动领取：只在权益生效时间到了以后尝试领取（比自动领取保守）
    pub claim_at_effective: bool,
    /// billing 身份头版本（跟随 ZCode 客户端，接口失效时可改）
    pub client_app_version: String,
    /// ZCode.exe 路径。留空 = 自动探测；探测到后会自动写回这里作为缓存，
    /// 这样 ZCode 没在运行时也能拉起 / 切换（旧版只能从运行中的进程取路径）。
    pub zcode_exe: Option<String>,
    pub gateway: GatewaySettings,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            version: 1,
            low_quota_threshold_pct: 20.0,
            poll_interval_minutes: 5,
            auto_poll: true,
            theme: "dark".into(),
            hot_switch: true,
            auto_capture_login_state: true,
            auto_switch: false,
            transparency: 0.0,
            notifications_enabled: true,
            notify_cooldown_minutes: 60,
            close_to_tray: false,
            launch_after_switch: true,
            language: "system".into(),
            activity_probe: false,
            auto_claim: false,
            claim_at_effective: false,
            client_app_version: "4.1.2".into(),
            zcode_exe: None,
            gateway: GatewaySettings::default(),
        }
    }
}

impl Settings {
    pub fn load(paths: &Paths) -> Settings {
        read_json_file(&paths.settings_file())
            .and_then(|value| serde_json::from_value(value).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, paths: &Paths) -> Result<()> {
        atomic_write(&paths.settings_file(), &serde_json::to_string_pretty(self)?)
    }

    /// 深合并 patch 后重载；patch 中的未知字段被忽略。
    /// patch 里出现类型/取值非法的字段时返回错误，而不是悄悄回退成旧值——
    /// 否则界面提示「已保存」，实际一项都没存上。
    pub fn update(paths: &Paths, patch: &Value) -> Result<Settings> {
        let current = Self::load(paths);
        let mut merged = serde_json::to_value(&current)?;
        merge_json(&mut merged, patch);
        let mut next: Settings = serde_json::from_value(merged)
            .map_err(|e| ZsError::msg(format!("设置项取值非法，未保存：{e}")))?;
        next.version = 1;
        next.save(paths)?;
        Ok(next)
    }
}

fn merge_json(target: &mut Value, patch: &Value) {
    match (target, patch) {
        (Value::Object(target), Value::Object(patch)) => {
            for (key, value) in patch {
                match target.get_mut(key) {
                    Some(slot) if slot.is_object() && value.is_object() => merge_json(slot, value),
                    _ => {
                        target.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        (target, patch) => *target = patch.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_paths() -> (Paths, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut paths = Paths::resolve();
        paths.data_dir = dir.path().to_path_buf();
        (paths, dir)
    }

    #[test]
    fn defaults_and_round_trip() {
        let (paths, _dir) = temp_paths();
        let mut settings = Settings::load(&paths);
        assert_eq!(settings, Settings::default());
        settings.low_quota_threshold_pct = 15.0;
        settings.save(&paths).unwrap();
        let reloaded = Settings::load(&paths);
        assert_eq!(reloaded.low_quota_threshold_pct, 15.0);
        assert_eq!(reloaded.poll_interval_minutes, 5);
    }

    #[test]
    fn patch_update_merges_nested() {
        let (paths, _dir) = temp_paths();
        let updated = Settings::update(
            &paths,
            &serde_json::json!({ "gateway": { "adminPassword": "pw" }, "theme": "light" }),
        )
        .unwrap();
        assert_eq!(updated.theme, "light");
        assert_eq!(updated.gateway.admin_password, "pw");
        assert!(!updated.gateway.auto_start);
        assert_eq!(updated.poll_interval_minutes, 5);
    }

    #[test]
    fn patch_ignores_unknown_fields() {
        let (paths, _dir) = temp_paths();
        let updated = Settings::update(
            &paths,
            &serde_json::json!({ "unknownKey": 1, "pollIntervalMinutes": 3, "version": 99 }),
        )
        .unwrap();
        assert_eq!(updated.poll_interval_minutes, 3);
        assert_eq!(updated.version, 1);
    }

    #[test]
    fn claim_switches_default_off_and_survive_a_patch() {
        let (paths, _dir) = temp_paths();
        let updated = Settings::update(
            &paths,
            &serde_json::json!({ "activityProbe": true, "autoClaim": true }),
        )
        .unwrap();
        assert!(updated.activity_probe);
        assert!(updated.auto_claim);
        assert!(!updated.claim_at_effective, "没提到的开关保持默认关");
        assert!(Settings::load(&paths).activity_probe);
    }

    #[test]
    fn gateway_sync_on_switch_defaults_on_and_can_be_turned_off() {
        let (paths, _dir) = temp_paths();
        // 旧 settings.json 没有该字段时按默认 true 读回（serde default 走结构体 Default）
        assert!(Settings::load(&paths).gateway.sync_on_switch);
        let updated = Settings::update(
            &paths,
            &serde_json::json!({ "gateway": { "syncOnSwitch": false } }),
        )
        .unwrap();
        assert!(!updated.gateway.sync_on_switch);
        assert!(!Settings::load(&paths).gateway.sync_on_switch, "关掉后要落盘");
        // 只改 syncOnSwitch 不应连累其他网关设置
        assert!(Settings::load(&paths).gateway.sync_on_switch == false);
        let round_trip = Settings::update(&paths, &serde_json::json!({})).unwrap();
        assert!(!round_trip.gateway.sync_on_switch, "空 patch 不恢复默认");
    }

    /// 表单里把数字框清空再保存，patch 会带 `""`：必须报错，不能回退成旧值还让界面提示「已保存」。
    #[test]
    fn patch_with_invalid_value_is_rejected_and_nothing_is_written() {
        let (paths, _dir) = temp_paths();
        let error = Settings::update(
            &paths,
            &serde_json::json!({ "theme": "light", "pollIntervalMinutes": "" }),
        )
        .unwrap_err();
        assert!(error.to_string().contains("取值非法"), "{error}");
        assert_eq!(
            Settings::load(&paths),
            Settings::default(),
            "非法 patch 不应写入任何字段"
        );
    }
}
