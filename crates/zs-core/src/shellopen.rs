//! 用系统默认程序打开链接 / 目录。
//!
//! 不能走 `cmd /C start`：cmd 把 `&` 当命令分隔符，而 Rust 只在参数含空格时才加引号，
//! 带查询串的链接（OAuth 授权链接 `?client_id=…&redirect_uri=…&state=…` 就是）会在第一个
//! `&` 处被截断——浏览器打开的是残缺链接，上游必然拒绝。这里直接调 `ShellExecuteW`，
//! 目标串不经任何 shell 解析。

use std::path::Path;

use crate::error::{Result, ZsError};

/// 只放行 http(s) 链接：杜绝 `javascript:` / `file:` / 可执行文件被当成「链接」打开。
pub fn validate_url(url: &str) -> Result<()> {
    let lower = url.trim().to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return Ok(());
    }
    Err(ZsError::msg("仅支持打开 http(s) 链接"))
}

/// 在系统默认浏览器里打开链接。
pub fn open_url(url: &str) -> Result<()> {
    let url = url.trim();
    validate_url(url)?;
    open_with_default_handler(url, "打开链接失败")
}

/// 在资源管理器里打开目录，或用默认程序打开文件（目标必须存在）。
pub fn open_path(path: &Path) -> Result<()> {
    let absolute = std::path::absolute(path).map_err(|e| ZsError::msg(format!("路径无效：{e}")))?;
    if !absolute.exists() {
        return Err(ZsError::msg(format!("路径不存在：{}", absolute.display())));
    }
    open_with_default_handler(&absolute.to_string_lossy(), "打开路径失败")
}

#[cfg(windows)]
fn open_with_default_handler(target: &str, what: &str) -> Result<()> {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let wide = |text: &str| {
        text.encode_utf16()
            .chain(std::iter::once(0))
            .collect::<Vec<u16>>()
    };
    let verb = wide("open");
    let target = wide(target);
    // 返回值不是句柄而是状态码：<= 32 即失败（0 内存不足、31 没有关联程序、115 没有默认浏览器…）
    let code = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    } as isize;
    if code > 32 {
        Ok(())
    } else {
        Err(ZsError::msg(format!(
            "{what}（ShellExecuteW 错误码 {code}）"
        )))
    }
}

#[cfg(not(windows))]
fn open_with_default_handler(target: &str, what: &str) -> Result<()> {
    std::process::Command::new("xdg-open")
        .arg(target)
        .spawn()
        .map(|_| ())
        .map_err(|e| ZsError::msg(format!("{what}：{e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_validation_only_allows_http_schemes() {
        assert!(validate_url("https://chat.z.ai/api/oauth/authorize?client_id=a&state=b").is_ok());
        assert!(validate_url("HTTP://EXAMPLE.COM/").is_ok());
        assert!(
            validate_url("  https://example.com  ").is_ok(),
            "首尾空白应被容忍"
        );
        for bad in [
            "javascript:alert(1)",
            "file:///C:/Windows/System32/cmd.exe",
            "zcode://oauth/callback",
            "cmd.exe /C calc",
            "example.com",
            "",
        ] {
            let error = validate_url(bad).unwrap_err().to_string();
            assert!(error.contains("http"), "{bad:?} 应被拒绝：{error}");
        }
    }

    #[test]
    fn open_path_refuses_missing_target_without_launching_anything() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist");
        let error = open_path(&missing).unwrap_err().to_string();
        assert!(error.contains("路径不存在"), "{error}");
    }
}
