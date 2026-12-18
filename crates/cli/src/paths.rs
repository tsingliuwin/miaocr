//! 数据目录的布局：`~/.miaocr` 下有什么、叫什么。界面和命令行共用这一份，
//! 两边写出来的东西才在同一个地方。
//!
//! ```text
//! ~/.miaocr/
//! ├── settings.json   设置（含大模型接口）
//! ├── logs/           run.log、panic.log
//! ├── sessions/       <会话id>.jsonl，一个会话一个文件
//! ├── attachments/   对话里发出去的附件和选区截图，按会话分目录：<会话id>/<名字>.<扩展名>
//! ├── output/         产出，按日期分目录：<日期>/<会话id->模块-时分秒[-序号].<扩展名>
//! ├── tmp/            临时文件（问 AI 截的整屏图、命令行从 stdin 读进来的输入、还没发出去的附件）
//! └── models/         模型包
//! ```
//!
//! 自动产出的文件名是 `会话id-模块-唯一串`：会话 id 是会话开始的时刻（`20261217-154102`），
//! 不在会话里产生的没有这一段；唯一串是产出的时分秒，同一秒里同一个模块再产出一个就加 `-2`、`-3`。
//! 这样顺着文件名就能找回是哪个会话、哪个能力生成的。

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// 应用数据目录（`~/.miaocr`）：用户目录下的 `.miaocr`，建不了也不报错，用到的时候再说。
pub fn data_dir() -> PathBuf {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let dir = home.join(".miaocr");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// 日志目录：`<数据目录>/logs`（`run.log`、`panic.log`）。不建目录。
pub fn logs_dir_in(data_dir: &Path) -> PathBuf {
    data_dir.join("logs")
}

/// 会话记录目录 `<数据目录>/sessions`，一个会话一个 `.jsonl`。不建目录。
pub fn sessions_dir_in(data_dir: &Path) -> PathBuf {
    data_dir.join("sessions")
}

/// 产出的根目录 `<数据目录>/output`；下面按日期再分。
pub fn output_root_in(data_dir: &Path) -> PathBuf {
    data_dir.join("output")
}

/// 临时文件目录 `<数据目录>/tmp`。不建目录。
pub fn tmp_dir_in(data_dir: &Path) -> PathBuf {
    data_dir.join("tmp")
}

/// 临时文件目录（按默认的数据目录），建出来。
pub fn tmp_dir() -> PathBuf {
    let dir = tmp_dir_in(&data_dir());
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// 这个时长之内改过的临时文件不动：界面启动时可能正好有别的命令行进程在用它的临时文件。
const TMP_KEPT: std::time::Duration = std::time::Duration::from_secs(600);

/// 清掉临时目录里上次留下的文件（界面启动时调一次）。只删文件，不进子目录、不碰链接。
pub fn clear_tmp_in(data_dir: &Path) {
    let cutoff = SystemTime::now().checked_sub(TMP_KEPT).unwrap_or(UNIX_EPOCH);
    let Ok(entries) = std::fs::read_dir(tmp_dir_in(data_dir)) else {
        return;
    };
    for entry in entries.flatten() {
        // 目录（包括指向别处的联接）和链接都不动：临时文件都是直接放在这一层的普通文件
        if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        // 改不了时间的也删；最近改过的留着
        if entry.metadata().is_ok_and(|meta| meta.modified().is_ok_and(|at| at > cutoff)) {
            continue;
        }
        let _ = std::fs::remove_file(entry.path());
    }
}

/// 某个数据目录下，某一刻的产出该放进哪一天：`<数据目录>/output/2026-12-17`（本地日期）。不建目录。
pub fn output_dir_in(data_dir: &Path, at: SystemTime) -> PathBuf {
    output_root_in(data_dir).join(local_time(at).date())
}

/// 日志文件：`<数据目录>/logs/<名字>`，目录不存在就建。
pub fn log_file_in(data_dir: &Path, name: &str) -> PathBuf {
    let dir = logs_dir_in(data_dir);
    let _ = std::fs::create_dir_all(&dir);
    dir.join(name)
}

/// 会话文件：`<数据目录>/sessions/<会话id>.jsonl`。不建目录。
pub fn session_file_in(data_dir: &Path, id: &str) -> PathBuf {
    sessions_dir_in(data_dir).join(format!("{id}.jsonl"))
}

/// 附件目录 `<数据目录>/attachments/<会话id>`：对话里发出去的附件和选区截图都挪到这里，
/// 一个会话一个文件夹（会话 id 来自程序自己，不含路径分隔符）。不建目录。
pub fn attachment_dir_in(data_dir: &Path, session: &str) -> PathBuf {
    data_dir.join("attachments").join(session)
}

/// 还没发出去的附件先放临时目录：`<数据目录>/tmp/miaocr-attach-<进程号>-<序号>.<扩展名>`。
/// 目录建出来；`extension` 不带点。序号是进程内的计数，同一个进程里不会重名。
pub fn staged_attachment_path(data_dir: &Path, extension: &str) -> std::io::Result<PathBuf> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQUENCE: AtomicU64 = AtomicU64::new(1);
    let dir = tmp_dir_in(data_dir);
    std::fs::create_dir_all(&dir)?;
    let n = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    Ok(dir.join(format!(
        "miaocr-attach-{}-{n}.{}",
        std::process::id(),
        extension.trim_start_matches('.')
    )))
}

/// 本地时间里的一个时刻。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalTime {
    pub year: i32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
}

impl LocalTime {
    /// `2026-12-17`
    pub fn date(&self) -> String {
        format!("{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }

    /// `20261217-154102`：会话 id 的写法。
    pub fn stamp(&self) -> String {
        format!(
            "{:04}{:02}{:02}-{:02}{:02}{:02}",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )
    }

    /// `154105`：产出文件名里的唯一串。
    pub fn clock(&self) -> String {
        format!("{:02}{:02}{:02}", self.hour, self.minute, self.second)
    }

    /// `2026-12-17 15:41:05`，给人看的。
    pub fn display(&self) -> String {
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )
    }
}

/// 某一刻的本地时间。Windows 上按系统时区换算，其它平台先按 UTC。
pub fn local_time(at: SystemTime) -> LocalTime {
    let utc = utc_time(at);
    #[cfg(windows)]
    {
        let offset = windows_local_offset_seconds();
        if offset == 0 {
            return utc;
        }
        let secs = at
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
            + offset;
        utc_time(UNIX_EPOCH + std::time::Duration::from_secs(secs.max(0) as u64))
    }
    #[cfg(not(windows))]
    {
        utc
    }
}

/// 现在的本地时间。
pub fn now_local() -> LocalTime {
    local_time(SystemTime::now())
}

/// UTC 时刻 → 年月日时分秒（1970 年起算，之前的不认）。
pub fn utc_time(at: SystemTime) -> LocalTime {
    let secs = at
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let clock = secs.rem_euclid(86_400);
    LocalTime {
        year,
        month,
        day,
        hour: (clock / 3600) as u32,
        minute: (clock % 3600 / 60) as u32,
        second: (clock % 60) as u32,
    }
}

/// 1970-01-01 起第 `days` 天是哪一年哪一月哪一日（Howard Hinnant 的算法）。
fn civil_from_days(days: i64) -> (i32, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (
        if month <= 2 { y + 1 } else { y } as i32,
        month as u32,
        day as u32,
    )
}

/// 本地时间比 UTC 快多少秒（按现在这一刻算；产出和会话都是「现在」生成的，够用）。
#[cfg(windows)]
fn windows_local_offset_seconds() -> i64 {
    use windows::Win32::Foundation::SYSTEMTIME;
    use windows::Win32::System::SystemInformation::GetLocalTime;
    // SAFETY: 只是读系统时间，不碰任何指针
    let local: SYSTEMTIME = unsafe { GetLocalTime() };
    let local_secs = i64::from(local.wHour) * 3600 + i64::from(local.wMinute) * 60 + i64::from(local.wSecond);
    let utc = utc_time(SystemTime::now());
    let utc_secs = i64::from(utc.hour) * 3600 + i64::from(utc.minute) * 60 + i64::from(utc.second);
    let mut diff = local_secs - utc_secs;
    // 只比钟点，跨了日界要拨回来
    if diff < -12 * 3600 {
        diff += 86_400;
    } else if diff > 12 * 3600 {
        diff -= 86_400;
    }
    diff
}

/// 会话 id 里能进文件名的字符：字母、数字、连字符、下划线；别的换成 `_`，最多 64 个字符。
/// 命令行的 `--session` 是调用方给的，不能让它带出路径分隔符。
fn file_name_part(text: &str) -> String {
    let cleaned: String = text
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if cleaned.is_empty() {
        "_".to_string()
    } else {
        cleaned
    }
}

/// 自动产出的文件名（不带扩展名）：`<会话id->模块-时分秒`。
pub fn output_file_name(session: Option<&str>, module: &str, at: SystemTime) -> String {
    let head = match session.map(str::trim).filter(|id| !id.is_empty()) {
        Some(id) => format!("{}-{}", file_name_part(id), file_name_part(module)),
        None => file_name_part(module),
    };
    format!("{head}-{}", local_time(at).clock())
}

/// 下一个能用的产出路径：`<数据目录>/output/<日期>/<文件名>.<扩展名>`，同一秒里重名就加 `-2`、`-3`。
/// 目录不存在会建出来。`extension` 不带点。
pub fn next_output_path(
    data_dir: &Path,
    session: Option<&str>,
    module: &str,
    extension: &str,
    at: SystemTime,
) -> std::io::Result<PathBuf> {
    unused_path_in(
        &output_dir_in(data_dir, at),
        &output_file_name(session, module, at),
        extension,
    )
}

/// 目录里还没有人用的路径：`<目录>/<文件名>.<扩展名>`，重名就给文件名加 `-2`、`-3`。目录不存在会建出来。
pub fn unused_path_in(dir: &Path, file_name: &str, extension: &str) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let extension = extension.trim_start_matches('.');
    let mut candidate = dir.join(format!("{file_name}.{extension}"));
    let mut n = 2;
    while candidate.exists() {
        candidate = dir.join(format!("{file_name}-{n}.{extension}"));
        n += 1;
    }
    Ok(candidate)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + std::time::Duration::from_secs(secs)
    }

    #[test]
    fn utc_dates_match_the_calendar() {
        assert_eq!(utc_time(at(0)).date(), "1970-01-01");
        assert_eq!(utc_time(at(946_684_800)).date(), "2000-01-01");
        assert_eq!(utc_time(at(1_709_164_800)).date(), "2024-02-29");
        // 1_797_465_600 是 2026-12-17 00:00:00 UTC
        let t = utc_time(at(1_797_465_600 + 15 * 3600 + 41 * 60 + 2));
        assert_eq!(t.stamp(), "20261217-154102");
        assert_eq!(t.clock(), "154102");
        assert_eq!(t.display(), "2026-12-17 15:41:02");
    }

    #[test]
    fn local_time_is_a_calendar_time() {
        let now = now_local();
        assert!((2020..=2100).contains(&now.year));
        assert!(now.hour < 24 && now.minute < 60 && now.second < 60);
    }

    #[test]
    fn output_names_carry_the_session_the_module_and_the_time() {
        let t = at(1_797_465_600 + 15 * 3600 + 41 * 60 + 5);
        assert_eq!(utc_time(t).display(), "2026-12-17 15:41:05");
        assert_eq!(
            output_file_name(Some("20261217-154102"), "tts", t),
            format!("20261217-154102-tts-{}", local_time(t).clock())
        );
        assert_eq!(
            output_file_name(None, "snap-translate", t),
            format!("snap-translate-{}", local_time(t).clock())
        );
        assert_eq!(
            output_file_name(Some("  "), "tts", t),
            format!("tts-{}", local_time(t).clock())
        );
        // 调用方给的会话 id 不能带出路径分隔符
        assert_eq!(
            output_file_name(Some(r"..\evil/id"), "tts", t),
            format!("___evil_id-tts-{}", local_time(t).clock())
        );
    }

    #[test]
    fn same_second_outputs_get_a_number() {
        let dir = std::env::temp_dir().join(format!("miaocr-paths-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let t = SystemTime::now();
        let first = next_output_path(&dir, Some("20261217-154102"), "tts", "wav", t).unwrap();
        std::fs::write(&first, b"RIFF").unwrap();
        let second = next_output_path(&dir, Some("20261217-154102"), "tts", "wav", t).unwrap();
        std::fs::write(&second, b"RIFF").unwrap();
        let other = next_output_path(&dir, Some("20261217-154102"), "asr", "txt", t).unwrap();
        let name = |p: &Path| {
            p.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_string()
        };
        assert_eq!(name(&first), format!("20261217-154102-tts-{}.wav", local_time(t).clock()));
        assert_eq!(name(&second), format!("20261217-154102-tts-{}-2.wav", local_time(t).clock()));
        assert_eq!(name(&other), format!("20261217-154102-asr-{}.txt", local_time(t).clock()));
        assert!(first.starts_with(dir.join("output")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_and_log_files_sit_in_their_folders() {
        let root = Path::new("C:/Users/x/.miaocr");
        assert_eq!(
            session_file_in(root, "20261217-154102"),
            root.join("sessions").join("20261217-154102.jsonl")
        );
        assert_eq!(
            logs_dir_in(root),
            root.join("logs")
        );
        assert_eq!(
            output_root_in(root),
            root.join("output")
        );
        // log_file_in 会顺手把 logs 目录建出来
        let dir = std::env::temp_dir().join(format!("miaocr-paths-logs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            log_file_in(&dir, "run.log"),
            dir.join("logs").join("run.log")
        );
        assert!(dir.join("logs").is_dir());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 清临时目录：只删放了有一阵子的文件，刚写的和子目录里的不碰；目录不存在也不报错
    #[test]
    fn clearing_tmp_leaves_recent_files_and_subfolders_alone() {
        let dir = std::env::temp_dir().join(format!("miaocr-paths-tmp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let tmp = tmp_dir_in(&dir);
        std::fs::create_dir_all(tmp.join("sub")).unwrap();
        std::fs::write(tmp.join("old.txt"), b"x").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(tmp.join("old.txt"))
            .unwrap()
            .set_modified(SystemTime::now() - std::time::Duration::from_secs(3600))
            .unwrap();
        std::fs::write(tmp.join("new.txt"), b"x").unwrap();
        std::fs::write(tmp.join("sub").join("inner.txt"), b"x").unwrap();

        clear_tmp_in(&dir);
        assert!(!tmp.join("old.txt").exists(), "放了一小时的了，删掉");
        assert!(tmp.join("new.txt").exists(), "刚写的可能正有人在用");
        assert!(tmp.join("sub").join("inner.txt").exists(), "不进子目录");
        clear_tmp_in(&dir.join("nowhere"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn attachments_sit_in_a_folder_per_session() {
        let root = Path::new("C:/Users/x/.miaocr");
        assert_eq!(
            attachment_dir_in(root, "20261217-154102"),
            root.join("attachments").join("20261217-154102")
        );
    }

    /// 暂存的附件放临时目录，同一个进程里连续要两个不会重名；扩展名前的点会去掉
    #[test]
    fn staged_attachments_are_unique_and_in_tmp() {
        let dir = std::env::temp_dir().join(format!("miaocr-paths-staged-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let first = staged_attachment_path(&dir, ".png").unwrap();
        let second = staged_attachment_path(&dir, "png").unwrap();
        assert!(first.starts_with(tmp_dir_in(&dir)));
        assert!(first.is_dir() == false && !first.exists(), "只给路径，不建文件");
        assert_ne!(first, second);
        assert_eq!(first.extension().and_then(|e| e.to_str()), Some("png"));
        assert!(first
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with(&format!("miaocr-attach-{}-", std::process::id()))));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
