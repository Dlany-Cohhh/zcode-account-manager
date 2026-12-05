// 薄外壳入口：命令与事件在 commands.rs / state.rs，本文件只做装配。
// 前端 dist 未构建时会编译失败——先 `npm run --prefix ../ui build`（见 AGENTS.md 验证基线）。
//
// 始终按 GUI 子系统编译：debug 版也是双击就用的日常版本，不能带控制台窗口。
// 运行日志因此看不到 stdout，统一落到数据目录的 logs/app.log（见 setup_log）。

#![windows_subsystem = "windows"]

use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use tauri::image::Image;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{Emitter, Manager, WindowEvent};

mod commands;
mod scheduler;
mod state;

/// 单份运行日志的上限，超过就在下次启动时转存为 `app.old.log`
const LOG_MAX_BYTES: u64 = 1024 * 1024;

/// 运行日志落到数据目录 `logs/app.log`：GUI 子系统没有控制台，写到 stdout 是看不见的。
struct LogFile {
    path: PathBuf,
    file: Mutex<Option<std::fs::File>>,
}

impl LogFile {
    fn new(path: PathBuf) -> Self {
        if std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0) > LOG_MAX_BYTES {
            let _ = std::fs::rename(&path, path.with_file_name("app.old.log"));
        }
        Self { path, file: Mutex::new(None) }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<std::fs::File>> {
        // 写日志途中 panic 不该让之后的日志全部丢失，污染的锁照样可用
        self.file.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogFile {
    type Writer = LogWriter<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        LogWriter(self)
    }
}

struct LogWriter<'a>(&'a LogFile);

impl io::Write for LogWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut slot = self.0.lock();
        let file = match slot.as_mut() {
            Some(file) => file,
            None => slot.insert(
                std::fs::OpenOptions::new().create(true).append(true).open(&self.0.path)?,
            ),
        };
        file.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        match self.0.lock().as_mut() {
            Some(file) => file.flush(),
            None => Ok(()),
        }
    }
}

/// 初始化日志：数据目录建不出来（只读盘、权限不足）就退回 stdout，不能因为日志启动失败。
fn setup_log() {
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,zs_core=info")),
        )
        .with_target(false)
        // 日志写文件，不需要终端颜色；ANSI 码会污染诊断导出和文本检索
        .with_ansi(false);
    let log_dir = zs_core::paths::Paths::resolve().data_dir.join("logs");
    match std::fs::create_dir_all(&log_dir) {
        Ok(()) => subscriber.with_writer(LogFile::new(log_dir.join("app.log"))).init(),
        Err(e) => {
            // 先装订阅器再记这条，否则它自己也会丢
            subscriber.init();
            tracing::warn!("日志目录 {} 创建失败，日志改写到标准输出：{e}", log_dir.display());
        }
    }
}

/// 把主窗口从托盘叫回来（已隐藏/最小化都能恢复）。
pub(crate) fn show_main(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

/// 托盘文案的语言：设置里选 zh/en 就直接用；选 system 时问 Windows 的 UI 语言。
fn tray_is_zh(language: &str) -> bool {
    match language {
        "zh" => true,
        "en" => false,
        _ => {
            #[cfg(windows)]
            {
                // LANGID 低 10 位是主语言 ID，0x04 = 中文（简繁都算）
                unsafe {
                    windows_sys::Win32::Globalization::GetUserDefaultUILanguage() & 0x3FF == 0x04
                }
            }
            #[cfg(not(windows))]
            {
                true
            }
        }
    }
}

/// 「新活动」提示（None = 无）：挂在托盘菜单顶部与 tooltip 前面。
/// 便携 / 未安装的 Windows 应用拿不到系统 Toast，托盘是最可靠的可见通道。
static ACTIVITY_TIP: Mutex<Option<String>> = Mutex::new(None);
/// 托盘闪烁线程的代数：每次启动 / 停止都加一，旧线程看到代数变了就自己退出。
static TRAY_FLASH_GENERATION: AtomicU64 = AtomicU64::new(0);
/// 红点出现与消失各持续这么久
const TRAY_FLASH_INTERVAL_MS: u64 = 600;

fn activity_tip_guard() -> MutexGuard<'static, Option<String>> {
    ACTIVITY_TIP.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 托盘菜单与 tooltip 用的语言：设置里选 zh/en 就直接用；选 system 时问 Windows 的 UI 语言。
fn tray_language(app: &tauri::AppHandle) -> String {
    app.try_state::<state::AppState>()
        .map(|state| state.settings().language)
        .unwrap_or_else(|| zs_core::settings::Settings::load(&zs_core::paths::Paths::resolve()).language)
}

/// 按语言生成托盘菜单（语言切换、提示变化时整体重建，避免逐项 set_text 的时序问题）。
/// 有新活动时菜单顶部给一个醒目入口——tooltip 小字太弱，菜单更不容易被忽略。
fn tray_menu(app: &tauri::AppHandle, language: &str) -> tauri::Result<Menu<tauri::Wry>> {
    let zh = tray_is_zh(language);
    let (show, capture, refresh, launch, kill, quit) = if zh {
        ("显示主窗口", "保存当前账号", "刷新额度", "启动 ZCode", "强制关闭 ZCode", "退出 zcode-switch")
    } else {
        ("Show window", "Save current account", "Refresh quota", "Launch ZCode", "Force quit ZCode", "Quit zcode-switch")
    };
    let menu = Menu::new(app)?;
    if let Some(tip) = activity_tip_guard().clone().filter(|tip| !tip.trim().is_empty()) {
        let label = if zh { format!("【新活动】{tip}") } else { format!("【New activity】{tip}") };
        menu.append(&MenuItem::with_id(app, "activity", &label, true, None::<&str>)?)?;
        menu.append(&PredefinedMenuItem::separator(app)?)?;
    }
    menu.append(&MenuItem::with_id(app, "show", show, true, None::<&str>)?)?;
    menu.append(&MenuItem::with_id(app, "capture", capture, true, None::<&str>)?)?;
    menu.append(&MenuItem::with_id(app, "refresh_quota", refresh, true, None::<&str>)?)?;
    menu.append(&PredefinedMenuItem::separator(app)?)?;
    menu.append(&MenuItem::with_id(app, "launch_zcode", launch, true, None::<&str>)?)?;
    menu.append(&MenuItem::with_id(app, "kill_zcode", kill, true, None::<&str>)?)?;
    menu.append(&PredefinedMenuItem::separator(app)?)?;
    menu.append(&MenuItem::with_id(app, "quit", quit, true, None::<&str>)?)?;
    Ok(menu)
}

/// 重建托盘菜单与 tooltip（在主线程上做）。失败只留痕，不影响主流程。
fn rebuild_tray(app: &tauri::AppHandle) {
    let handle = app.clone();
    let queued = app.run_on_main_thread(move || {
        let Some(tray) = handle.tray_by_id("main") else { return };
        let language = tray_language(&handle);
        match tray_menu(&handle, &language) {
            Ok(menu) => {
                if let Err(e) = tray.set_menu(Some(menu)) {
                    tracing::warn!("托盘菜单重建失败: {e}");
                }
            }
            Err(e) => tracing::warn!("托盘菜单生成失败: {e}"),
        }
        let tip = activity_tip_guard().clone().filter(|tip| !tip.trim().is_empty());
        let tooltip = match tip {
            Some(tip) if tray_is_zh(&language) => format!("【新活动】{tip} · zcode-switch"),
            Some(tip) => format!("【New activity】{tip} · zcode-switch"),
            None => "zcode-switch".to_string(),
        };
        if let Err(e) = tray.set_tooltip(Some(&tooltip)) {
            tracing::warn!("托盘提示更新失败: {e}");
        }
    });
    if let Err(e) = queued {
        tracing::warn!("托盘重建任务没能排进主线程: {e}");
    }
}

/// 语言变更后重建托盘菜单；返回是否真的找到了托盘（托盘未创建时前端可据此跳过）。
pub(crate) fn set_tray_language(app: &tauri::AppHandle, language: &str) -> bool {
    let Some(tray) = app.tray_by_id("main") else { return false };
    match tray_menu(app, language) {
        Ok(menu) => match tray.set_menu(Some(menu)) {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!("托盘菜单重建失败: {e}");
                false
            }
        },
        Err(e) => {
            tracing::warn!("托盘菜单生成失败: {e}");
            false
        }
    }
}

/// 设置 / 撤掉「新活动」提示：菜单顶部加一项醒目入口，图标带红点闪烁，直到用户看过。
/// 提示没变就什么都不做——探测每一轮都会调用，不能每次都重建菜单。
pub(crate) fn set_activity_tip(app: &tauri::AppHandle, tip: Option<&str>) {
    let cleaned = tip.map(str::trim).filter(|tip| !tip.is_empty()).map(str::to_string);
    let changed = {
        let mut current = activity_tip_guard();
        let changed = *current != cleaned;
        *current = cleaned;
        changed
    };
    if !changed {
        return;
    }
    rebuild_tray(app);
    if tip.is_some_and(|tip| !tip.trim().is_empty()) {
        start_flash(app);
    } else {
        stop_flash(app);
    }
}

/// 原图标 + 右下角红点徽标：红点出现 / 消失交替，比整个图标染色自然。
fn badged_icon(base: &Image<'_>) -> Image<'static> {
    let (width, height) = (base.width(), base.height());
    let mut rgba = base.rgba().to_vec();
    let center_x = width as f32 * 0.76;
    let center_y = height as f32 * 0.76;
    let radius = (height as f32 * 0.2).max(3.0);
    for y in 0..height {
        for x in 0..width {
            let dx = x as f32 - center_x;
            let dy = y as f32 - center_y;
            if (dx * dx + dy * dy).sqrt() > radius {
                continue;
            }
            let offset = ((y * width + x) * 4) as usize;
            rgba[offset..offset + 4].copy_from_slice(&[235, 64, 56, 255]);
        }
    }
    Image::new_owned(rgba, width, height)
}

/// 把托盘图标换回应用自带的原图标
fn restore_tray_icon(app: &tauri::AppHandle) {
    let Some(icon) = app.default_window_icon() else { return };
    let base = Image::new_owned(icon.rgba().to_vec(), icon.width(), icon.height());
    let handle = app.clone();
    // 托盘图标只能在主线程上改
    let _ = app.run_on_main_thread(move || {
        if let Some(tray) = handle.tray_by_id("main") {
            if let Err(e) = tray.set_icon(Some(base)) {
                tracing::warn!("托盘图标恢复失败: {e}");
            }
        }
    });
}

/// 托盘图标交替闪烁（Windows 托盘没有闪烁 API，用图标交替模拟），直到 `set_activity_tip(None)` 叫停。
fn start_flash(app: &tauri::AppHandle) {
    let Some(icon) = app.default_window_icon() else { return };
    let base = Image::new_owned(icon.rgba().to_vec(), icon.width(), icon.height());
    let badged = badged_icon(&base);
    let generation = TRAY_FLASH_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    // 闪到用户看过为止，可能很久：线程里拿自己的句柄，不借用调用方
    let app = app.clone();
    let spawned = thread::Builder::new().spawn(move || {
        let mut show_badge = true;
        while TRAY_FLASH_GENERATION.load(Ordering::SeqCst) == generation {
            let image = if show_badge { badged.clone() } else { base.clone() };
            let handle = app.clone();
            let _ = app.run_on_main_thread(move || {
                if let Some(tray) = handle.tray_by_id("main") {
                    if let Err(e) = tray.set_icon(Some(image)) {
                        tracing::warn!("托盘图标切换失败: {e}");
                    }
                }
            });
            show_badge = !show_badge;
            thread::sleep(Duration::from_millis(TRAY_FLASH_INTERVAL_MS));
        }
    });
    if let Err(e) = spawned {
        tracing::warn!("托盘闪烁线程启动失败: {e}");
    }
}

fn stop_flash(app: &tauri::AppHandle) {
    TRAY_FLASH_GENERATION.fetch_add(1, Ordering::SeqCst);
    restore_tray_icon(app);
}

/// 托盘：左键单击唤回窗口，右键菜单给「新活动（有时）/ 显示 / 保存当前账号 / 刷新额度 / 启动 ZCode / 关闭 ZCode / 退出」。
/// 菜单项一律可点：不具备条件时（没登录、ZCode 已在运行）由处理方报错，经事件交给主窗口按界面语言提示。
fn build_tray(app: &tauri::App) -> tauri::Result<()> {
    let handle = app.handle().clone();
    // 直接读设置文件，不依赖 AppState 的注册时序
    let language = zs_core::settings::Settings::load(&zs_core::paths::Paths::resolve()).language;
    let menu = tray_menu(&handle, &language)?;

    let mut builder = TrayIconBuilder::with_id("main")
        .tooltip("zcode-switch")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            // 点开新活动 = 用户看过了：撤提示、停闪烁，再由前端跳到活动面板
            "activity" => {
                set_activity_tip(app, None);
                let _ = app.emit("activity:open", ());
                show_main(app);
            }
            "show" => show_main(app),
            // 保存当前登录态走前端：和账号页是同一个入口，成功/失败提示都按界面语言出
            "capture" => {
                let _ = app.emit("tray:capture", ());
                show_main(app);
            }
            "refresh_quota" => {
                let _ = app.emit("tray:refresh", ());
                show_main(app);
            }
            "launch_zcode" => {
                let launched = app.state::<state::AppState>().switcher.launch_zcode();
                if let Err(e) = launched {
                    // 托盘没有界面可报错：经事件交给主窗口，由前端弹提示
                    let _ = app.emit("app:error", serde_json::json!({ "code": "launchZcodeFailed", "message": e.to_string() }));
                }
            }
            // 关闭 ZCode 走统一入口：先摘托盘图标再强杀，避免幽灵图标
            "kill_zcode" => {
                // 返回 false 只在 taskkill 拉不起来或超时的时候（ZCode 没在运行不算失败）
                if !zs_core::switcher::default_backend().kill_all_zcode() {
                    // 托盘没有界面可报错：经事件交给主窗口，由前端按语言弹提示
                    let _ = app.emit("app:error", serde_json::json!({ "code": "killZcodeFailed" }));
                }
            }
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main(tray.app_handle());
            }
        });

    // 图标来自 tauri.conf.json 的 bundle.icon（codegen 内嵌），单文件拷走也能显示
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    builder.build(app)?;
    Ok(())
}

fn main() {
    // WebView2 在部分受管/虚拟化环境下沙箱初始化失败，渲染进程无法启动导致窗口白屏。
    // 此处默认追加 --no-sandbox 作为兜底；本应用只加载内嵌本地页面，不加载外部站点。
    // 如需覆盖，请显式设置 WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS 环境变量。
    if std::env::var_os("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS").is_none() {
        std::env::set_var("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS", "--no-sandbox");
    }

    setup_log();
    // 启动先记一行：正常情况下应用很安静，没这一行日志文件要到第一次出错才出现，
    // 「导出诊断日志」里的日志片段也会是空的
    tracing::info!(
        target: "zcode-switch",
        "启动 v{}，数据目录 {}",
        env!("CARGO_PKG_VERSION"),
        zs_core::paths::Paths::resolve().data_dir.display()
    );

    tauri::Builder::default()
        // 系统「另存为 / 打开文件」对话框（备份导出、选 ZCode.exe）
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            // 强制主窗口导航到内嵌前端，避免 WebView2 在部分环境下默认导航失效导致白屏
            if let Some(win) = app.get_webview_window("main") {
                if let Ok(url) = tauri::Url::parse("http://tauri.localhost/") {
                    let _ = win.navigate(url);
                }

                // 关闭按钮语义：「收进托盘」还是「真退出」，每次点都重新读设置，改设置即时生效。
                let handle = app.handle().clone();
                let window = win.clone();
                win.on_window_event(move |event| {
                    if let WindowEvent::CloseRequested { api, .. } = event {
                        let to_tray = handle.state::<state::AppState>().settings().close_to_tray;
                        if to_tray {
                            api.prevent_close();
                            let _ = window.hide();
                        }
                    }
                });
            }

            build_tray(app)?;
            // 活动探测 / 自动领取 / 到点领取的后台循环（开关全关时只是定时看设置，不发请求）
            scheduler::spawn(app.handle().clone());
            Ok(())
        })
        .manage(state::AppState::new())
        .invoke_handler(tauri::generate_handler![
            commands::app_info,
            commands::accounts_list,
            commands::account_adopt_current,
            commands::account_capture,
            commands::account_rename,
            commands::account_remove,
            commands::account_switch,
            commands::account_rollback,
            commands::login_state_fingerprint,
            commands::quota_refresh,
            commands::quota_overview,
            commands::usage_daily,
            commands::settings_get,
            commands::settings_update,
            commands::tray_refresh_language,
            commands::autostart_status,
            commands::autostart_set,
            commands::claim_preview,
            commands::claim_refresh,
            commands::claim_current,
            commands::claim_start,
            commands::claim_captcha_config,
            commands::claim_captcha_submit,
            commands::claim_cancel,
            commands::activity_tip_clear,
            commands::activity_list,
            commands::diag_version_check,
            commands::diag_export,
            commands::gateway_status,
            commands::gateway_start,
            commands::gateway_restart,
            commands::gateway_stop,
            commands::gateway_log_tail,
            commands::gateway_login,
            commands::gateway_models,
            commands::gateway_accounts,
            commands::gateway_import_local,
            commands::gateway_keys,
            commands::gateway_key_create,
            commands::gateway_key_delete,
            commands::gateway_usage,
            commands::gateway_import_accounts,
            commands::gateway_oauth_login,
            commands::gateway_db_snapshot,
            commands::backup_pick_path,
            commands::backup_export,
            commands::buddy_import,
            commands::zcode_pick_path,
            commands::zcode_set_path,
            commands::launch_zcode,
            commands::login_browser_add,
            commands::window_minimize,
            commands::window_toggle_maximize,
            commands::window_close,
            commands::open_data_dir,
            commands::open_external,
        ])
        .run(tauri::generate_context!())
        .expect("zcode-switch 启动失败");
}
