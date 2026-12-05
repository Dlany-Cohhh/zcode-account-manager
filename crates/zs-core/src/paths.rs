//! 路径解析：ZCode 登录态、客户端可执行文件、本应用数据目录。
//! ZCode 更新导致文件位置变化时只需要改这里。

use std::path::{Path, PathBuf};

use crate::error::{Result, ZsError};

#[derive(Debug, Clone)]
pub struct Paths {
    pub home: PathBuf,
    /// %APPDATA%\zcode-switch（或 ZCODE_SWITCH_DATA_DIR）
    pub data_dir: PathBuf,
    pub zcode_v2_dir: PathBuf,
    pub credentials_file: PathBuf,
    /// 4.1.2 已不存在，仅为旧快照兼容保留
    pub config_file: PathBuf,
    /// `credential-source`：告诉 ZCode 主密钥从哪来。内容必须**恰为 `os` + 换行**（ZCode 精确比较、
    /// 不 trim）。写 os 加密的内容却留错这个文件，冷启动会取不到主密钥、把凭据清空。
    pub credential_source_file: PathBuf,
    /// 真实设置文件（4.1.x）。`providerFamilyDomain` 在这里，跨 family 切换必须对齐。
    pub zcode_setting_file: PathBuf,
    /// 新代际 provider 配置：存在即表示 config.json 已不被读取（ZCode ≥ 4.1）。
    pub provider_config_file: PathBuf,
    /// 账号套餐缓存；切换后必须删，否则新账号看到上一个账号的套餐
    pub plan_cache_file: PathBuf,
    pub telemetry_state_file: PathBuf,
    pub logs_dir: PathBuf,
}

impl Paths {
    pub fn resolve() -> Self {
        let home = home_dir();
        let data_dir = std::env::var("ZCODE_SWITCH_DATA_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| {
                dirs::data_dir()
                    .map(|d| d.join("zcode-switch"))
                    .unwrap_or_else(|| home.join(".zcode-switch"))
            });
        let zcode_v2_dir = home.join(".zcode").join("v2");
        Self {
            home,
            data_dir,
            credentials_file: zcode_v2_dir.join("credentials.json"),
            config_file: zcode_v2_dir.join("config.json"),
            credential_source_file: zcode_v2_dir.join("credential-source"),
            zcode_setting_file: zcode_v2_dir.join("setting.json"),
            provider_config_file: zcode_v2_dir.join("provider_config.json"),
            plan_cache_file: zcode_v2_dir.join("coding-plan-cache.json"),
            telemetry_state_file: zcode_v2_dir.join("telemetry-state.json"),
            logs_dir: zcode_v2_dir.join("logs"),
            zcode_v2_dir,
        }
    }

    pub fn store_dir(&self) -> PathBuf {
        self.data_dir.join("accounts")
    }
    pub fn daily_file(&self) -> PathBuf {
        self.data_dir.join("daily.json")
    }
    pub fn settings_file(&self) -> PathBuf {
        self.data_dir.join("settings.json")
    }
    /// 切换前备份目录（与 accounts/ 同级）
    pub fn last_backup_dir(&self) -> PathBuf {
        self.data_dir.join(".last")
    }
    /// 官方最新客户端版本的缓存（版本诊断用，见 `diag`）
    pub fn version_cache_file(&self) -> PathBuf {
        self.data_dir.join("version-cache.json")
    }
    /// 应用运行日志（GUI 子系统没有控制台，tracing 统一落在这里）
    pub fn app_log_file(&self) -> PathBuf {
        self.data_dir.join("logs").join("app.log")
    }

    /// ZCode ≥ 4.1：provider 配置已迁到 `v2/provider_config.json`，
    /// 此时 `config.json` 不再被读取，写了反而可能被当成脏数据。
    pub fn is_new_gen_provider_config(&self) -> bool {
        self.provider_config_file.is_file()
    }
}

/// 用户主目录（探测失败时退回 "."，保证不 panic）。
pub fn home_dir() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

/// ZCode.exe 定位：env > 常见安装目录 > 运行中的进程 > 各盘根目录扫描。
pub fn find_zcode_exe() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("ZCODE_EXE") {
        if Path::new(&p).is_file() {
            return Some(PathBuf::from(p));
        }
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(pf) = std::env::var_os("ProgramFiles") {
        candidates.push(PathBuf::from(pf).join("ZCode").join("ZCode.exe"));
    }
    if let Some(pf) = std::env::var_os("ProgramFiles(x86)") {
        candidates.push(PathBuf::from(pf).join("ZCode").join("ZCode.exe"));
    }
    if let Some(la) = std::env::var_os("LOCALAPPDATA") {
        candidates.push(PathBuf::from(la).join("Programs").join("ZCode").join("ZCode.exe"));
    }
    if let Some(found) = candidates.into_iter().find(|p| p.is_file()) {
        return Some(found);
    }
    zcode_from_running_process().or_else(zcode_from_drives)
}

/// 带缓存的定位：设置里记过的路径优先（ZCode 没运行时也成立），探测到新路径就写回设置。
///
/// 这是应用侧应当调用的入口。`find_zcode_exe` 只做一次性探测，适合 CLI / 测试。
pub fn resolve_zcode_exe(paths: &Paths) -> Option<PathBuf> {
    let settings = crate::settings::Settings::load(paths);
    if let Some(cached) = settings.zcode_exe.as_deref() {
        let cached = Path::new(cached);
        if cached.is_file() {
            return Some(cached.to_path_buf());
        }
    }
    let found = find_zcode_exe()?;
    // 写回缓存失败不影响本次返回（磁盘只读 / 并发写都只是少一次加速）
    if settings.zcode_exe.as_deref() != Some(found.to_string_lossy().as_ref()) {
        let mut next = settings;
        next.zcode_exe = Some(found.display().to_string());
        let _ = next.save(paths);
    }
    Some(found)
}

/// 在各盘根目录找 ZCode（`D:\ZCode`、`E:\Apps\ZCode` 这类自定义安装位置）。
///
/// 只 stat 固定几个候选（盘根 + 一层子目录），不递归遍历：整套扫描通常 <50 ms，
/// 放最后是因为它比前面几步贵。
#[cfg(windows)]
fn zcode_from_drives() -> Option<PathBuf> {
    for letter in b'A'..=b'Z' {
        let root = PathBuf::from(format!("{}:\\", letter as char));
        if !root.is_dir() {
            continue;
        }
        if let Some(found) = zcode_under(&root) {
            return Some(found);
        }
        let Ok(entries) = std::fs::read_dir(&root) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if let Some(found) = zcode_under(&path) {
                    return Some(found);
                }
            }
        }
    }
    None
}

/// `dir` 本身就是 ZCode 目录，或 `dir/ZCode` 是。
fn zcode_under(dir: &Path) -> Option<PathBuf> {
    let direct = dir.join("ZCode.exe");
    if direct.is_file() {
        return Some(direct);
    }
    let nested = dir.join("ZCode").join("ZCode.exe");
    if nested.is_file() {
        return Some(nested);
    }
    None
}

#[cfg(not(windows))]
fn zcode_from_drives() -> Option<PathBuf> {
    None
}

/// 从正在运行的 ZCode 进程取可执行路径（覆盖装在 `D:\ZCode` 这类自定义目录的情况）。
/// 只用 tasklist 枚举 pid + QueryFullProcessImageNameW，不启动任何外部程序。
#[cfg(windows)]
fn zcode_from_running_process() -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    let out = crate::procutil::run_capture(
        "tasklist",
        &["/FI", "IMAGENAME eq ZCode.exe", "/NH", "/FO", "CSV"],
        std::time::Duration::from_secs(3),
    )?;
    for pid in crate::procutil::parse_tasklist_pids(&out) {
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            continue;
        }
        let mut buffer = [0u16; 1024];
        let mut len = buffer.len() as u32;
        let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &mut len) };
        unsafe { CloseHandle(handle) };
        if ok == 0 || len == 0 {
            continue;
        }
        let path = PathBuf::from(std::ffi::OsString::from_wide(&buffer[..len as usize]));
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

#[cfg(not(windows))]
fn zcode_from_running_process() -> Option<PathBuf> {
    None
}

/// CLI 脚本路径（ZCode.exe 同目录 resources/glm/zcode.cjs）
pub fn cli_path_from_exe(zcode_exe: &Path) -> PathBuf {
    zcode_exe
        .parent()
        .unwrap_or(Path::new("."))
        .join("resources")
        .join("glm")
        .join("zcode.cjs")
}

pub fn read_json_file(path: &Path) -> Option<serde_json::Value> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn read_text_file(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

/// 原子写：先写同目录 .tmp 再 rename（Windows std::fs::rename 自带替换语义）。
pub fn atomic_write(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("zs.tmp");
    std::fs::write(&tmp, content)?;
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(ZsError::Io(e))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Settings;

    fn touch(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"stub").unwrap();
    }

    #[test]
    fn zcode_under_finds_direct_and_nested_layout() {
        let dir = tempfile::tempdir().unwrap();
        assert!(zcode_under(dir.path()).is_none());
        // 安装目录本身就是 ZCode 目录（D:/ZCode/ZCode.exe）
        touch(&dir.path().join("ZCode.exe"));
        assert_eq!(zcode_under(dir.path()), Some(dir.path().join("ZCode.exe")));
        // 父目录形态（D:/Apps/ZCode/ZCode.exe）
        let parent = tempfile::tempdir().unwrap();
        touch(&parent.path().join("ZCode").join("ZCode.exe"));
        assert_eq!(
            zcode_under(parent.path()),
            Some(parent.path().join("ZCode").join("ZCode.exe"))
        );
    }

    #[test]
    fn resolve_prefers_cached_path_from_settings() {
        let dir = tempfile::tempdir().unwrap();
        let mut paths = Paths::resolve();
        paths.data_dir = dir.path().to_path_buf();
        // 缓存的路径存在 → 直接命中，不做任何磁盘扫描
        let exe = dir.path().join("FakeZCode.exe");
        touch(&exe);
        let mut settings = Settings::load(&paths);
        settings.zcode_exe = Some(exe.display().to_string());
        settings.save(&paths).unwrap();
        assert_eq!(resolve_zcode_exe(&paths), Some(exe));
    }

    #[test]
    fn resolve_ignores_stale_cached_path() {
        let dir = tempfile::tempdir().unwrap();
        let mut paths = Paths::resolve();
        paths.data_dir = dir.path().to_path_buf();
        let mut settings = Settings::load(&paths);
        // 记过的路径已被卸载/删除 → 不能被当成有效结果
        settings.zcode_exe = Some(dir.path().join("gone").join("ZCode.exe").display().to_string());
        settings.save(&paths).unwrap();
        let resolved = resolve_zcode_exe(&paths);
        assert!(resolved.as_deref() != Some(dir.path().join("gone").join("ZCode.exe").as_path()));
    }
}
