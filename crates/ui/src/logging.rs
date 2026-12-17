//! 日志与 panic 钩子。
//!
//! 程序是无终端的 GUI 子系统（debug 构建也是）。**默认不记日志**：每条日志都是一次写文件，
//! 平时用不着，还会把日志越撑越大。要排查问题时再打开，三种方式任选：
//! 启动参数 `--log`、环境变量 `MIAOCR_LOG=1`，或者设置页「关于」里的「记录调试日志」。
//! 打开后日志同时写 stderr 和 `~/.miaocr/logs/run.log`，`tail -f` 即可看实时输出；
//! gpui 等依赖经 `log` 门面打的 Info 及以上日志也会一起记进来。
//! panic 不受开关影响：崩溃信息始终追加到 `~/.miaocr/logs/panic.log`。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use crate::settings::data_dir;

/// 启动参数：这次运行打开调试日志。
pub const LOG_FLAG: &str = "--log";

/// 调试日志是否打开。默认关着，见 [`set_enabled`]。
static ENABLED: AtomicBool = AtomicBool::new(false);

pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// 打开或关闭调试日志，对之后的每条日志立刻生效。
pub fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::Relaxed);
}

/// `MIAOCR_LOG` 的值算不算「开」：设了就以它为准，空、`0`、`false`、`off`、`no` 算关。
fn switch_is_on(value: &str) -> bool {
    !matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "" | "0" | "false" | "off" | "no"
    )
}

/// 这次运行要不要记日志。启动时在第一条日志之前调一次：
/// 启动参数 `--log` 优先；其次是环境变量 `MIAOCR_LOG`（设了就以它为准，方便脚本临时打开或压掉）；
/// 都没有就看设置里的「记录调试日志」。
pub fn requested(args: &[String]) -> bool {
    if args.iter().any(|a| a == LOG_FLAG) {
        return true;
    }
    if let Some(value) = std::env::var_os("MIAOCR_LOG") {
        return switch_is_on(&value.to_string_lossy());
    }
    crate::settings::AppSettings::load().debug_log
}

/// 安装 panic 钩子：panic 信息追加写进 `~/.miaocr/logs/panic.log`。
///
/// 不看调试日志的开关：平时不记日志，出了崩溃至少得留下一条线索。
pub fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let msg = format!("PANIC: {info}");
        let path = miaocr_cli::paths::log_file_in(&data_dir(), "panic.log");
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

/// 调试日志应该写到的地方：`~/.miaocr/logs/run.log`。不碰磁盘，给设置页显示路径用。
pub fn log_file_target() -> PathBuf {
    miaocr_cli::paths::logs_dir_in(&data_dir()).join("run.log")
}

/// 日志落盘路径：优先 `~/.miaocr/logs/run.log`；不可写时回退到系统临时目录并告警一次。
///
/// 会顺手把日志目录和文件建出来（试一下能不能写），所以只在调试日志打开时才调。
pub fn log_file_path() -> PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        let primary = miaocr_cli::paths::log_file_in(&data_dir(), "run.log");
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

/// 原样写一行日志（不带时间戳）。调试日志关着时什么都不做，也不碰磁盘。
pub fn safe_eprint(msg: &str) {
    if !enabled() {
        return;
    }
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

/// 把 gpui 这些依赖经 `log` 门面打的日志也接进调试日志（Info 及以上），格式 `[级别 模块] 内容`。
///
/// gpui 内部出错只走 `log`，没有日志器就无声无息——比如「窗口更新途中平台回调要求画一帧、
/// 借不到 App」，排查从托盘恢复后关闭图标不显示时就靠它定位的。进程里只能装一次，所以启动时
/// 无条件装上；它仍然受 [`enabled`] 控制，开关关着时一条都不格式化。Debug 级别是 gpui 每帧的
/// 琐碎输出，不要。
pub fn install_dependency_logger() {
    static LOGGER: DependencyLogger = DependencyLogger;
    if log::set_logger(&LOGGER).is_ok() {
        log::set_max_level(log::LevelFilter::Info);
    }
}

struct DependencyLogger;

impl log::Log for DependencyLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::LevelFilter::Info && enabled()
    }

    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            safe_eprint(&format!(
                "[{} {}] {}",
                record.level(),
                record.target(),
                record.args()
            ));
        }
    }

    fn flush(&self) {}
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

#[cfg(test)]
mod tests {
    // 这个模块没有 glob 引入 gpui_kit，`use super::*` 不会把 gpui 的 `test` 宏带进来
    use super::switch_is_on;

    #[test]
    fn log_switch_reads_the_usual_truthy_and_falsy_values() {
        assert!(switch_is_on("1"));
        assert!(switch_is_on("true"));
        assert!(switch_is_on(" YES "));
        assert!(!switch_is_on(""));
        assert!(!switch_is_on("0"));
        assert!(!switch_is_on("False"));
        assert!(!switch_is_on("off"));
        assert!(!switch_is_on("no"));
    }
}
