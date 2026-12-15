//! 日志与 panic 钩子。
//!
//! 程序是无终端的 GUI 子系统（debug 构建也是），日志同时写 stderr 和
//! `~/.miaocr/run.log`，开发时 `tail -f ~/.miaocr/run.log` 即可看实时输出。

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use crate::settings::data_dir;

/// 安装 panic 钩子：panic 信息追加写进 `~/.miaocr/panic.log`。
pub fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let msg = format!("PANIC: {info}");
        let path = data_dir().join("panic.log");
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            use std::io::Write;
            let _ = writeln!(f, "{msg}");
        }
    }));
}

/// 日志落盘路径：优先 `~/.miaocr/run.log`；不可写时回退到系统临时目录并告警一次。
pub fn log_file_path() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        let primary = data_dir().join("run.log");
        if std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&primary)
            .is_ok()
        {
            return primary;
        }
        let fallback = std::env::temp_dir().join("miaocr_run.log");
        eprintln!(
            "[log] {} 不可写（权限被拒绝），回退到 {}",
            primary.display(),
            fallback.display()
        );
        fallback
    })
    .clone()
}

/// 原样写一行日志（不带时间戳）。
pub fn safe_eprint(msg: &str) {
    use std::io::Write;
    let mut err = std::io::stderr().lock();
    let _ = err.write_all(msg.as_bytes());
    let _ = err.write_all(b"\n");
    // stderr 管道会随启动会话断开，文件写入才能持续保存。
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_file_path())
    {
        let _ = writeln!(f, "{msg}");
    }
}

/// 界面模块的日志：打印相对启动时刻的毫秒时间戳。
pub fn tlog(msg: &str) {
    static T0: OnceLock<std::time::Instant> = OnceLock::new();
    let t0 = T0.get_or_init(std::time::Instant::now);
    safe_eprint(&format!("[ui +{:?}ms] {msg}", t0.elapsed().as_millis()));
}

/// 给非界面 crate 用的日志回调。
pub fn app_logger() -> Arc<dyn Fn(&str) + Send + Sync> {
    Arc::new(|msg: &str| safe_eprint(msg))
}
