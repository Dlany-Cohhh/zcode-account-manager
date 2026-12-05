//! Windows 托盘图标摘除：强杀 ZCode 之前先 `NIM_DELETE`，避免通知区域残留「幽灵图标」。
//!
//! 逻辑参考 wjsqqj/zcode-switch 的
//! `.trellis/spec/backend/process-and-tray-control.md`：
//!
//! - ZCode 是 Electron 应用，托盘图标由主进程通过 `Shell_NotifyIcon` 注册；
//! - `taskkill /F` 走 `TerminateProcess`，进程没有机会调用 `NIM_DELETE`，图标所有权随进程
//!   死亡丢失 → 通知区域留下点不动的图标，且每强杀一次累加一个；
//! - 实测 ZCode 没有可外部触发的优雅退出通道（`WM_CLOSE` 只是最小化到托盘），
//!   所以不做「优雅关闭 + 超时回退」，直接「先摘图标、再强杀」。
//!
//! `Shell_NotifyIcon(NIM_DELETE)` 允许跨进程删除，因此可以替 ZCode 摘除图标。
//! 探测不要按窗口类名筛选（Electron 窗口类实测为单字符），按 PID + uID 即可。

/// 探测 uID 的上界。Electron 实测为 3，但不同版本可能变化，按区间探测而不是写死。
#[cfg(windows)]
const UID_PROBE_MAX: u32 = 64;

/// 摘除属于给定 PID 的托盘图标，返回成功摘除的数量。
///
/// 非 Windows 平台直接返回 0：SIGTERM 是真正的退出信号，Electron 会走 `will-quit`
/// 自行销毁图标，无需代劳。
pub fn remove_tray_icons(pids: &[u32]) -> usize {
    #[cfg(windows)]
    {
        imp::remove(pids)
    }
    #[cfg(not(windows))]
    {
        let _ = pids;
        0
    }
}

/// 只读探测：统计这些 PID 名下能解析到的托盘图标数量（**不删除**），用于诊断。
pub fn count_tray_icons(pids: &[u32]) -> usize {
    #[cfg(windows)]
    {
        imp::count(pids)
    }
    #[cfg(not(windows))]
    {
        let _ = pids;
        0
    }
}

#[cfg(windows)]
mod imp {
    use std::cell::RefCell;
    use std::mem::{size_of, zeroed};

    use windows_sys::core::GUID;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, RECT};
    use windows_sys::Win32::UI::Shell::{
        Shell_NotifyIconGetRect, Shell_NotifyIconW, NIM_DELETE, NOTIFYICONDATAW,
        NOTIFYICONIDENTIFIER,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{EnumWindows, GetWindowThreadProcessId};

    use super::UID_PROBE_MAX;

    thread_local! {
        /// `EnumWindows` 的回调只能拿到一个 `LPARAM`，用线程局部收集命中窗口最省事
        /// （回调与 `EnumWindows` 调用在同一线程同步执行）。
        static HITS: RefCell<Vec<isize>> = const { RefCell::new(Vec::new()) };
    }

    unsafe extern "system" fn collect_by_pid(hwnd: HWND, lparam: LPARAM) -> i32 {
        // SAFETY: lparam 由 `windows_of` 传入，指向调用栈上的 `Vec<u32>`，生命周期覆盖整个枚举过程。
        let pids = unsafe { &*(lparam as *const Vec<u32>) };
        let mut pid: u32 = 0;
        unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
        if pid != 0 && pids.contains(&pid) {
            HITS.with(|hits| hits.borrow_mut().push(hwnd as isize));
        }
        1 // TRUE：继续枚举
    }

    /// 枚举属于给定 PID 的全部顶层窗口（不看窗口类名）。
    fn windows_of(pids: &[u32]) -> Vec<HWND> {
        if pids.is_empty() {
            return Vec::new();
        }
        HITS.with(|hits| hits.borrow_mut().clear());

        // LPARAM 只能塞一个机器字，胖指针塞不下；把 PID 列表搬到可寻址的 Vec 上再传指针。
        let owned: Vec<u32> = pids.to_vec();
        let lparam = &owned as *const Vec<u32> as LPARAM;
        // SAFETY: 回调签名与 WNDENUMPROC 一致，lparam 生命周期覆盖调用。
        unsafe { EnumWindows(Some(collect_by_pid), lparam) };

        HITS.with(|hits| hits.borrow().iter().map(|raw| *raw as HWND).collect())
    }

    /// 该窗口在该 uID 下是否注册了托盘图标（`S_OK` 即命中）。
    fn probe(hwnd: HWND, uid: u32) -> bool {
        // SAFETY: 结构体是 POD，全零是合法初值；cbSize 必须填真实大小。
        let id = NOTIFYICONIDENTIFIER {
            cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
            hWnd: hwnd,
            uID: uid,
            guidItem: unsafe { zeroed::<GUID>() },
        };
        let mut rect = unsafe { zeroed::<RECT>() };
        (unsafe { Shell_NotifyIconGetRect(&id, &mut rect) }) == 0
    }

    pub fn remove(pids: &[u32]) -> usize {
        let mut removed = 0usize;
        for hwnd in windows_of(pids) {
            for uid in 0..=UID_PROBE_MAX {
                if !probe(hwnd, uid) {
                    continue;
                }
                // SAFETY: 同一个 POD 结构，全零 + 必要的三字段即可用于 NIM_DELETE。
                let mut data = unsafe { zeroed::<NOTIFYICONDATAW>() };
                data.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
                data.hWnd = hwnd;
                data.uID = uid;
                if unsafe { Shell_NotifyIconW(NIM_DELETE, &data) } != 0 {
                    removed += 1;
                }
            }
        }
        removed
    }

    pub fn count(pids: &[u32]) -> usize {
        windows_of(pids)
            .iter()
            .map(|hwnd| (0..=UID_PROBE_MAX).filter(|uid| probe(*hwnd, *uid)).count())
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_pid_list_is_a_noop() {
        assert_eq!(remove_tray_icons(&[]), 0);
        assert_eq!(count_tray_icons(&[]), 0);
    }

    /// 真机只读探针：ZCode 运行时应当能探到至少一个托盘图标。
    /// 只统计、不删除，因此不会影响正在使用的 ZCode。
    #[test]
    #[ignore = "需要本机 ZCode 正在运行；只读探测"]
    fn live_probe_finds_zcode_tray_icon() {
        use std::time::Duration;
        let csv = crate::procutil::run_capture(
            "tasklist",
            &["/FI", "IMAGENAME eq ZCode.exe", "/NH", "/FO", "CSV"],
            Duration::from_secs(5),
        )
        .expect("tasklist 应可用");
        let pids = crate::procutil::parse_tasklist_pids(&csv);
        assert!(!pids.is_empty(), "ZCode 未运行，无法验证托盘探测");

        let icons = count_tray_icons(&pids);
        eprintln!("ZCode 进程 {} 个，探到托盘图标 {} 个", pids.len(), icons);
        assert!(icons >= 1, "运行中的 ZCode 应至少注册一个托盘图标");
    }
}
