//! 调用方一侧：起 `miaocr-cli` 子进程、把结果读回来。问 AI 的 `app_<id>` 工具用它，
//! 和别的 agent 走同一条路径。

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use crate::args::{argv_of, Global, Invocation, Stdin};
use crate::protocol::CommandResult;

/// 调用被中止时 [`run`] 返回的错误文字。
pub const CANCELLED: &str = "已取消";

/// Windows 上起子进程不弹控制台窗口。
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 正在跑的那次调用的进程号，0 表示没有。中止时按它结束进程。
static RUNNING: AtomicU32 = AtomicU32::new(0);
/// 这次调用被要求中止了。
static ABORTED: AtomicBool = AtomicBool::new(false);

/// 命令行程序在哪：环境变量 `MIAOCR_CLI` 指定的，否则和本程序同目录的 `miaocr-cli`。
pub fn cli_path() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("MIAOCR_CLI").filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    let exe = std::env::current_exe().map_err(|e| format!("不知道自己在哪里：{e}"))?;
    let dir = exe
        .parent()
        .ok_or_else(|| format!("{} 没有上级目录", exe.display()))?;
    Ok(dir.join(if cfg!(windows) { "miaocr-cli.exe" } else { "miaocr-cli" }))
}

/// 有没有一次调用正在跑。
pub fn is_running() -> bool {
    RUNNING.load(Ordering::SeqCst) != 0
}

/// 中止正在跑的那次调用（没有在跑就只做标记）。之后 `run` 以 [`CANCELLED`] 结束。
///
/// 安全性：调用线程还握着子进程的句柄，进程号在这期间不会被别的进程复用。
pub fn abort_running() {
    ABORTED.store(true, Ordering::SeqCst);
    let pid = RUNNING.swap(0, Ordering::SeqCst);
    if pid != 0 {
        kill(pid);
    }
}

/// 起一次调用，等它结束。结果一律按 JSON 读回。
pub fn run(invocation: &Invocation, global: &Global) -> Result<CommandResult, String> {
    let exe = cli_path()?;
    if !exe.is_file() {
        return Err(format!(
            "找不到命令行程序 {}：它要和喵Agent放在同一个目录里",
            exe.display()
        ));
    }
    let global = Global {
        json: true,
        ..global.clone()
    };
    let (argv, stdin) = argv_of(invocation, &global);
    let piped_stdin = matches!(stdin, Stdin::Text(_));
    let mut command = Command::new(&exe);
    command
        .args(&argv)
        .stdin(if piped_stdin {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    ABORTED.store(false, Ordering::SeqCst);
    let mut child = command
        .spawn()
        .map_err(|e| format!("启动 {} 失败：{e}", exe.display()))?;
    let pid = child.id();
    RUNNING.store(pid, Ordering::SeqCst);
    // 登记进程号之前可能已经有人要求中止了：补查一遍
    if ABORTED.load(Ordering::SeqCst) {
        kill(pid);
    }
    if let Stdin::Text(text) = stdin {
        // 管道缓冲区有限，要边写边等才不会卡住：放到另一条线程上写
        let mut pipe = child.stdin.take();
        std::thread::spawn(move || {
            if let Some(pipe) = pipe.as_mut() {
                let _ = pipe.write_all(text.as_bytes());
            }
        });
    }
    let output = child.wait_with_output();
    RUNNING.store(0, Ordering::SeqCst);
    let output = output.map_err(|e| format!("等 {} 结束时出错：{e}", exe.display()))?;
    if ABORTED.load(Ordering::SeqCst) {
        return Err(CANCELLED.to_string());
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(stdout.trim()).map_err(|_| {
        // 不是 JSON：多半是程序自己崩了。把 stderr 的末尾带回去
        let stderr = String::from_utf8_lossy(&output.stderr);
        let code = output
            .status
            .code()
            .map(|code| code.to_string())
            .unwrap_or_else(|| "被信号终止".into());
        format!("命令行程序没有正常返回（退出码 {code}）：{}", tail(&stderr))
    })
}

/// stderr 的末尾几百个字，报错时带上。
fn tail(text: &str) -> String {
    let chars: Vec<char> = text.trim().chars().collect();
    let start = chars.len().saturating_sub(400);
    chars[start..].iter().collect()
}

#[cfg(windows)]
fn kill(pid: u32) {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};
    // SAFETY: 就是结束我们自己起的那个进程；句柄用完就关
    unsafe {
        if let Ok(process) = OpenProcess(PROCESS_TERMINATE, false, pid) {
            let _ = TerminateProcess(process, 1);
            let _ = CloseHandle(process);
        }
    }
}

#[cfg(not(windows))]
fn kill(pid: u32) {
    let _ = Command::new("kill")
        .args(["-9", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stderr_tails_are_short_and_trimmed() {
        let long = "0123456789".repeat(100);
        assert_eq!(tail(&long), &long[600..], "只留最后 400 个字");
        assert_eq!(tail("  hello  \n"), "hello");
    }

    #[test]
    fn the_cli_is_looked_up_beside_the_program_unless_overridden() {
        let path = cli_path().unwrap();
        if let Some(set) = std::env::var_os("MIAOCR_CLI").filter(|value| !value.is_empty()) {
            assert_eq!(path, PathBuf::from(set));
            return;
        }
        // 测试进程自己旁边没有 miaocr-cli，所以要的是「没有指定时按同目录找」这条规则
        assert_eq!(
            path.file_name().and_then(|n| n.to_str()),
            Some(if cfg!(windows) { "miaocr-cli.exe" } else { "miaocr-cli" })
        );
        let exe = std::env::current_exe().unwrap();
        assert_eq!(path.parent(), exe.parent());
    }
}
