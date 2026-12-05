//! 开机自启登记（Windows：`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`）。
//!
//! 不引入 `tauri-plugin-autostart`：本应用只需要「当前用户、登录时启动一次」这一种语义，
//! 直接写用户级 Run 键即可，免掉一个依赖与它带来的权限/路径差异。
//! 非 Windows 平台返回「不支持」，调用方按禁用态处理。

use crate::error::{Result, ZsError};

/// Run 键下使用的值名；与应用标识一致，便于用户自己在「任务管理器 → 启动」里识别。
pub const VALUE_NAME: &str = "zcode-switch";

/// 当前是否已登记开机自启（只判存在，不校验路径是否仍有效）。
pub fn is_enabled() -> bool {
    imp::read_command().is_some()
}

/// 登记 / 取消开机自启。启用时写入**当前可执行文件的绝对路径**（带引号，容忍空格）。
pub fn set_enabled(enable: bool) -> Result<()> {
    if enable {
        let exe = std::env::current_exe()
            .map_err(|e| ZsError::msg(format!("无法定位当前程序路径：{e}")))?;
        imp::write_command(Some(&format!("\"{}\"", exe.display())))
    } else {
        imp::write_command(None)
    }
}

#[cfg(windows)]
mod imp {
    use std::ptr::null_mut;

    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
        HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ,
    };

    use crate::error::{Result, ZsError};

    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn open(sam: u32) -> Option<HKEY> {
        let sub = wide(RUN_KEY);
        let mut key: HKEY = null_mut();
        let status = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, sub.as_ptr(), 0, sam, &mut key) };
        (status == ERROR_SUCCESS).then_some(key)
    }

    pub fn read_command() -> Option<String> {
        let key = open(KEY_QUERY_VALUE)?;
        let name = wide(super::VALUE_NAME);
        let mut kind: u32 = 0;
        let mut size: u32 = 0;
        let first = unsafe {
            RegQueryValueExW(key, name.as_ptr(), null_mut(), &mut kind, null_mut(), &mut size)
        };
        if first != ERROR_SUCCESS || size == 0 {
            unsafe { RegCloseKey(key) };
            return None;
        }
        let mut buffer = vec![0u16; (size as usize).div_ceil(2)];
        let status = unsafe {
            RegQueryValueExW(
                key,
                name.as_ptr(),
                null_mut(),
                &mut kind,
                buffer.as_mut_ptr().cast::<u8>(),
                &mut size,
            )
        };
        unsafe { RegCloseKey(key) };
        if status != ERROR_SUCCESS {
            return None;
        }
        while buffer.last() == Some(&0) {
            buffer.pop();
        }
        String::from_utf16(&buffer).ok()
    }

    pub fn write_command(command: Option<&str>) -> Result<()> {
        let key = open(KEY_SET_VALUE)
            .ok_or_else(|| ZsError::msg("无法打开注册表 Run 键"))?;
        let name = wide(super::VALUE_NAME);
        let status = match command {
            Some(command) => {
                let data = wide(command);
                unsafe {
                    RegSetValueExW(
                        key,
                        name.as_ptr(),
                        0,
                        REG_SZ,
                        data.as_ptr().cast::<u8>(),
                        (data.len() * 2) as u32,
                    )
                }
            }
            None => unsafe { RegDeleteValueW(key, name.as_ptr()) },
        };
        unsafe { RegCloseKey(key) };
        // 删除不存在的值视为成功（幂等）：ERROR_FILE_NOT_FOUND = 2
        if status == ERROR_SUCCESS || (command.is_none() && status == 2) {
            Ok(())
        } else {
            Err(ZsError::msg(format!("注册表写入失败（错误码 {status}）")))
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use crate::error::{Result, ZsError};

    pub fn read_command() -> Option<String> {
        None
    }

    pub fn write_command(_command: Option<&str>) -> Result<()> {
        Err(ZsError::msg("当前平台暂不支持开机自启"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn value_name_is_stable() {
        // 值名变化会让老用户的自启项变成孤儿，锁住它
        assert_eq!(VALUE_NAME, "zcode-switch");
    }

    /// 真机往返自检：写入 → 读回 → **还原原值**（无论断言是否失败都还原）。
    /// 会临时改动当前用户的 Run 键，故标记 ignored，仅手动执行。
    #[cfg(windows)]
    #[test]
    #[ignore = "会临时写入并还原 HKCU Run 键"]
    fn live_enable_then_restore() {
        let before = imp::read_command();
        set_enabled(true).expect("启用应成功");
        let written = imp::read_command().expect("启用后应能读回");
        assert!(written.starts_with('"') && written.ends_with('"'), "路径应带引号：{written}");
        assert!(is_enabled());

        match before {
            Some(previous) => imp::write_command(Some(&previous)).expect("还原原值"),
            None => {
                imp::write_command(None).expect("删除测试值");
                assert!(!is_enabled(), "删除后不应再判定为已启用");
            }
        }
    }
}
