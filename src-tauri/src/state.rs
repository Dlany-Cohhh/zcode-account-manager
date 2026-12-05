//! 全局状态：zs-core 服务。网关 supervisor 按命令临时发现（进程由 ports.json+taskkill 管理，
//! 不依赖常驻句柄）；控制台会话每次命令独立登录（本地回环，代价一次 HTTP）。

use std::sync::Mutex;

use serde_json::Value;

use zs_core::activity::{ActivityBoard, ProbeState};
use zs_core::switcher::Switcher;
use zs_core::{Paths, Settings, Store};

/// 一次「已选定套餐、等待人机验证」的领取上下文。
///
/// 验证码浮层在前端，不持有凭据，所以上下文必须在这里暂存；
/// 提交成功后立即取走（`take`），避免同一份凭据被重复用于第二次领取。
pub struct PendingClaim {
    pub account_id: String,
    pub account_name: String,
    pub plan_id: String,
    pub plan_name: String,
    pub user_id: Option<String>,
    pub credentials: Value,
    pub config: Option<Value>,
    pub device_mid: Option<String>,
}

pub struct AppState {
    pub paths: Paths,
    pub store: Store,
    pub settings: std::sync::RwLock<Settings>,
    pub switcher: Switcher,
    pending_claim: Mutex<Option<PendingClaim>>,
    /// 活动看板（探测到的可领活动 / 提醒去重 / 自动领取冷却）。内存态，重启后由第一轮探测重建
    activity: Mutex<ActivityBoard>,
    /// 探测节奏（上次探测时间 / 当日次数 / 静默期）。每次改动都落盘，重启后接着算
    probe: Mutex<ProbeState>,
}

impl AppState {
    pub fn new() -> Self {
        let paths = Paths::resolve();
        let settings = Settings::load(&paths);
        let store = Store::new(paths.clone());
        Self {
            probe: Mutex::new(store.read_probe_state()),
            store,
            settings: std::sync::RwLock::new(settings),
            switcher: Switcher::new(zs_core::switcher::default_backend(), paths.clone()),
            paths,
            pending_claim: Mutex::new(None),
            activity: Mutex::new(ActivityBoard::default()),
        }
    }

    pub fn settings(&self) -> Settings {
        self.settings.read().expect("settings lock").clone()
    }

    pub fn update_settings(&self, patch: &serde_json::Value) -> Result<Settings, zs_core::ZsError> {
        let next = Settings::update(&self.paths, patch)?;
        *self.settings.write().expect("settings lock") = next.clone();
        Ok(next)
    }

    pub fn set_pending_claim(&self, pending: Option<PendingClaim>) {
        *self.pending_claim.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = pending;
    }

    /// 是否有一笔「等验证码」的领取正在进行（自动领取看到就跳过本轮，不跟用户抢）。
    pub fn has_pending_claim(&self) -> bool {
        self.pending_claim
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some()
    }

    pub fn take_pending_claim(&self) -> Option<PendingClaim> {
        self.pending_claim
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }

    /// 对活动看板做一次改动并取回结果。锁被污染也照常用：看板只是缓存，内容重建得出来。
    pub fn with_activity<T>(&self, update: impl FnOnce(&mut ActivityBoard) -> T) -> T {
        let mut board = self.activity.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        update(&mut board)
    }

    /// 改动探测节奏并落盘。看板、静默期这类状态只在内存里改是不够的：重启后要接着算。
    pub fn with_probe<T>(&self, update: impl FnOnce(&mut ProbeState) -> T) -> T {
        let mut probe = self.probe.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let result = update(&mut probe);
        self.store.write_probe_state(&probe);
        result
    }
}
