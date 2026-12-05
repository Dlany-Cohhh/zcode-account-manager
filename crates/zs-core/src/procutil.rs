//! 进程工具：带超时的外部命令、进程可执行路径查询。
//! Windows 下所有外部命令（tasklist/taskkill/powershell）必须带超时——WMI 拥塞时会无限挂起。

use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Windows：子进程不弹控制台窗口
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 同步运行外部命令并捕获 stdout；超时或启动失败返回 None（调用方按「失败」处理）。
pub fn run_capture(program: &str, args: &[&str], timeout: Duration) -> Option<String> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command.spawn().ok()?;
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
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(40)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    reader.join().ok()
}

/// 进程可执行文件路径；进程不存在时为 None。
pub fn process_exe(pid: u32) -> Option<PathBuf> {
    let pid = sysinfo::Pid::from_u32(pid);
    let mut system = sysinfo::System::new();
    system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[pid]), true);
    system.process(pid).and_then(|process| process.exe().map(PathBuf::from))
}

/// 进程是否仍在运行。
pub fn process_alive(pid: u32) -> bool {
    let pid = sysinfo::Pid::from_u32(pid);
    let mut system = sysinfo::System::new();
    system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[pid]), true);
    system.process(pid).is_some()
}

/// 解析 `tasklist /FO CSV /NH` 输出里的 PID（第二列）。
///
/// 本地化版本的「没有运行的任务…」提示行没有引号分列，会自然被跳过；
/// PID 解析失败的行同样跳过，因此函数不会因为输出格式差异而误伤。
pub fn parse_tasklist_pids(csv: &str) -> Vec<u32> {
    csv.lines()
        .filter_map(|line| {
            let mut columns = line.split("\",\"");
            columns.next()?; // 映像名
            columns.next()?.trim_matches('"').trim().parse::<u32>().ok()
        })
        .collect()
}

/// Windows 路径比较：大小写不敏感，忽略 `\\?\` 前缀。
pub fn same_path(a: &std::path::Path, b: &std::path::Path) -> bool {
    let normalize = |p: &std::path::Path| {
        let text = p.to_string_lossy();
        let text = text.strip_prefix(r"\\?\").unwrap_or(&text);
        text.replace('/', "\\").trim_end_matches('\\').to_lowercase()
    };
    normalize(a) == normalize(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_capture_returns_output() {
        let program = if cfg!(windows) { "cmd" } else { "echo" };
        let args: Vec<&str> = if cfg!(windows) { vec!["/C", "echo hello-zs"] } else { vec!["hello-zs"] };
        let output = run_capture(program, &args, Duration::from_secs(10)).unwrap();
        assert!(output.contains("hello-zs"));
    }

    #[test]
    fn run_capture_times_out_on_hanging_command() {
        let started = Instant::now();
        #[cfg(windows)]
        let output = run_capture("powershell", &["-NoProfile", "-Command", "Start-Sleep -Seconds 30"], Duration::from_millis(800));
        #[cfg(not(windows))]
        let output = run_capture("sleep", &["30"], Duration::from_millis(800));
        assert!(output.is_none());
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn current_process_exe_is_found() {
        let exe = process_exe(std::process::id()).unwrap();
        assert!(exe.is_file());
        assert!(process_alive(std::process::id()));
    }

    #[test]
    fn same_path_ignores_case_and_slashes() {
        assert!(same_path(
            std::path::Path::new(r"D:\zcode2api\zcode2api.exe"),
            std::path::Path::new("d:/ZCODE2API/zcode2api.exe")
        ));
    }

    #[test]
    fn parses_tasklist_csv_pids() {
        let csv = "\"ZCode.exe\",\"1234\",\"Console\",\"1\",\"123,456 K\"\r\n\
                   \"ZCode.exe\",\"5678\",\"Console\",\"1\",\"1,024 K\"\r\n";
        assert_eq!(parse_tasklist_pids(csv), vec![1234, 5678]);
    }

    #[test]
    fn skips_non_csv_tasklist_output() {
        // 本地化提示行、空行、坏行都不应产出 PID
        let output = "信息: 没有运行的任务匹配指定标准。\r\n\r\n\"ZCode.exe\",\"nope\",\"Console\"\r\n";
        assert!(parse_tasklist_pids(output).is_empty());
    }
}
