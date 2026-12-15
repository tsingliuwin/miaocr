//! 模型包的落盘状态与下载安装。
//!
//! 下载在后台线程里跑，状态变化时递增 [`Store::version`]；调用方轮询这个计数器，
//! 发现变化再重绘即可，不需要跨线程回调。

use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::catalog::{catalog, ModelFile, ModelPack};

pub type LogFn = Arc<dyn Fn(&str) + Send + Sync>;

/// 控制标志：安装线程每次轮询看到它就停手。
const STOPPED: u8 = 1;

const PART_SUFFIX: &str = ".part";

#[derive(Debug, Clone, PartialEq)]
pub enum PackStatus {
    Unknown,
    /// 未安装；`partial` 是上次暂停后留在 `.part` 里的字节数。
    Missing {
        partial: u64,
    },
    Ready,
    Downloading {
        done: u64,
        total: u64,
        file: String,
        speed_bps: u64,
    },
    Failed(String),
}

impl PackStatus {
    pub fn is_ready(&self) -> bool {
        matches!(self, PackStatus::Ready)
    }

    pub fn is_downloading(&self) -> bool {
        matches!(self, PackStatus::Downloading { .. })
    }
}

#[derive(Debug, Clone)]
pub struct PackSnapshot {
    pub pack: &'static ModelPack,
    pub status: PackStatus,
    /// 已落盘的字节数（完整文件 + 未完成的 `.part`）。
    pub used_bytes: u64,
}

/// 安装线程中途停下的原因。
#[derive(Debug)]
enum Stop {
    Paused,
    Failed(String),
}

#[derive(Debug, Default, Clone)]
struct Entry {
    status: Option<PackStatus>,
    control: Option<Arc<AtomicU8>>,
}

#[derive(Default)]
struct Inner {
    entries: HashMap<&'static str, Entry>,
    version: u64,
}

pub struct Store {
    models_dir: PathBuf,
    log: Option<LogFn>,
    inner: Mutex<Inner>,
}

impl Store {
    pub fn new(models_dir: PathBuf) -> Self {
        Self {
            models_dir,
            log: None,
            inner: Mutex::new(Inner::default()),
        }
    }

    pub fn with_log(mut self, log: LogFn) -> Self {
        self.log = Some(log);
        self
    }

    pub fn models_dir(&self) -> &Path {
        &self.models_dir
    }

    /// 每次状态变化加一，供界面轮询。
    pub fn version(&self) -> u64 {
        self.lock().version
    }

    pub fn status(&self, id: &str) -> PackStatus {
        self.lock()
            .entries
            .get(id)
            .and_then(|e| e.status.clone())
            .unwrap_or(PackStatus::Unknown)
    }

    pub fn is_ready(&self, id: &str) -> bool {
        self.status(id).is_ready()
    }

    pub fn snapshots(&self) -> Vec<PackSnapshot> {
        let guard = self.lock();
        catalog()
            .iter()
            .map(|p| {
                let status = guard
                    .entries
                    .get(p.id)
                    .and_then(|e| e.status.clone())
                    .unwrap_or(PackStatus::Unknown);
                PackSnapshot {
                    pack: p,
                    status,
                    used_bytes: self.used_bytes_on_disk(p),
                }
            })
            .collect()
    }

    /// 按磁盘上的实际情况刷新所有未在下载中的模型包状态。只查文件体积，很快。
    pub fn refresh_all(&self) {
        let mut guard = self.lock();
        for p in catalog() {
            let entry = guard.entries.entry(p.id).or_default();
            if entry.status.as_ref().is_some_and(|s| s.is_downloading()) {
                continue;
            }
            let disk = self.status_on_disk(p);
            // 已经是就绪且磁盘没变时不必重复登记。
            if entry.status.as_ref() != Some(&disk) {
                entry.status = Some(disk);
                guard.version += 1;
            }
        }
    }

    /// 模型目录下某个文件的完整路径。调用方只应传入清单里登记过的相对路径。
    pub fn file_path(&self, rel: &str) -> PathBuf {
        self.models_dir.join(rel)
    }

    /// 后台下载安装。已在下载时直接返回，不重复启动。
    pub fn install(&'static self, id: &str) -> Result<(), String> {
        let pack = catalog()
            .iter()
            .find(|p| p.id == id)
            .ok_or_else(|| format!("未知的模型包: {id}"))?;
        let control = {
            let mut guard = self.lock();
            let entry = guard.entries.entry(pack.id).or_default();
            if let Some(status) = entry.status.as_ref() {
                if status.is_downloading() {
                    // 正在收尾的暂停：等安装线程退出后再点继续即可。
                    let pausing = entry
                        .control
                        .as_ref()
                        .is_some_and(|c| c.load(Ordering::SeqCst) == STOPPED);
                    return if pausing {
                        Err("正在暂停，请稍候再继续".into())
                    } else {
                        Ok(())
                    };
                }
            }
            let control = Arc::new(AtomicU8::new(0));
            entry.control = Some(control.clone());
            entry.status = Some(PackStatus::Downloading {
                done: self.partial_bytes(pack),
                total: pack.total_bytes,
                file: String::new(),
                speed_bps: 0,
            });
            guard.version += 1;
            control
        };
        self.log(&format!("[modelhub] 开始安装 {}", pack.name));
        std::thread::Builder::new()
            .name(format!("modelhub-{}", pack.id))
            .spawn(move || self.install_worker(pack, control))
            .map_err(|e| format!("无法启动下载线程: {e}"))?;
        Ok(())
    }

    /// 暂停下载。已下载的部分留在 `.part` 里，下次 [`Store::install`] 会续传。
    pub fn pause(&self, id: &str) {
        let control = self
            .lock()
            .entries
            .get(id)
            .and_then(|e| e.control.clone());
        if let Some(c) = control {
            c.store(STOPPED, Ordering::SeqCst);
        }
    }

    /// 删除模型包的全部文件（含未下完的 `.part`）。正在下载时先暂停再删。
    pub fn remove(&'static self, id: &str) -> Result<(), String> {
        let pack = catalog()
            .iter()
            .find(|p| p.id == id)
            .ok_or_else(|| format!("未知的模型包: {id}"))?;
        self.pause(pack.id);
        std::thread::Builder::new()
            .name(format!("modelhub-rm-{}", pack.id))
            .spawn(move || {
                // 等安装线程把 curl 收掉，避免和它抢同一个文件。
                for _ in 0..50 {
                    let busy = self
                        .lock()
                        .entries
                        .get(pack.id)
                        .and_then(|e| e.status.clone())
                        .is_some_and(|s| s.is_downloading());
                    if !busy {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                for f in &pack.files {
                    let final_path = self.models_dir.join(&f.path);
                    let _ = fs::remove_file(part_of(&final_path));
                    let _ = fs::remove_file(&final_path);
                    // 压缩包解压出来的文件（连同它所在的目录）一并清掉。
                    if let Some(archive) = &f.archive {
                        let _ = fs::remove_dir_all(self.models_dir.join(&archive.dir));
                    }
                }
                self.log(&format!("[modelhub] 已删除 {}", pack.name));
                self.set_status(pack.id, PackStatus::Missing { partial: 0 });
            })
            .map_err(|e| format!("无法启动删除线程: {e}"))?;
        Ok(())
    }

    /// 逐文件做体积 + SHA-256 校验。会读完整个文件，调用方应放到后台执行。
    /// 压缩包在下载时已经校验过，落盘后只看解压出来的文件在不在。
    pub fn verify(&self, id: &str) -> Result<(), String> {
        let pack = catalog()
            .iter()
            .find(|p| p.id == id)
            .ok_or_else(|| format!("未知的模型包: {id}"))?;
        for f in &pack.files {
            if let Some(archive) = &f.archive {
                for member in &archive.members {
                    let path = self.models_dir.join(&archive.dir).join(member);
                    if !path.is_file() {
                        return Err(format!("{} 不存在: {}", member, path.display()));
                    }
                }
                continue;
            }
            let path = self.models_dir.join(&f.path);
            match fs::metadata(&path) {
                Ok(m) if m.len() >= f.min_bytes => {}
                Ok(m) => return Err(format!("{} 体积不完整（{} 字节）", f.path, m.len())),
                Err(e) => return Err(format!("{} 不存在: {e}", f.path)),
            }
            if f.sha256.is_empty() {
                continue;
            }
            let actual = sha256_file(&path)?;
            if !actual.eq_ignore_ascii_case(&f.sha256) {
                return Err(format!(
                    "{} 校验和不匹配（期望 {}…，实际 {}…）",
                    f.path,
                    short(&f.sha256),
                    short(&actual)
                ));
            }
        }
        Ok(())
    }

    /// 所有模型包已落盘的总字节数。
    pub fn total_used_bytes(&self) -> u64 {
        catalog().iter().map(|p| self.used_bytes_on_disk(p)).sum()
    }

    // ── 内部实现 ────────────────────────────────────────────────

    fn install_worker(&self, pack: &'static ModelPack, control: Arc<AtomicU8>) {
        for file in &pack.files {
            match self.ensure_file(pack.id, file, &control) {
                Ok(()) => {}
                Err(Stop::Paused) => {
                    self.log(&format!("[modelhub] {} 已暂停", pack.name));
                    let partial = self.partial_bytes(pack);
                    self.set_status(pack.id, PackStatus::Missing { partial });
                    return;
                }
                Err(Stop::Failed(msg)) => {
                    self.log(&format!("[modelhub] {} 安装失败: {msg}", pack.name));
                    self.set_status(pack.id, PackStatus::Failed(msg));
                    return;
                }
            }
        }
        self.log(&format!("[modelhub] {} 安装完成", pack.name));
        self.set_status(pack.id, PackStatus::Ready);
    }

    /// 确保单个文件就位：已完整则直接返回，否则逐个镜像续传。
    fn ensure_file(
        &self,
        pack_id: &'static str,
        file: &ModelFile,
        control: &AtomicU8,
    ) -> Result<(), Stop> {
        let final_path = self.models_dir.join(&file.path);        let part_path = part_of(&final_path);
        if let Some(parent) = final_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| Stop::Failed(format!("无法创建目录 {}: {e}", parent.display())))?;
        }

        let finalize = || -> Result<bool, Stop> {
            if !file_is_valid(&part_path, file.min_bytes) {
                return Ok(false);
            }
            if !file.sha256.is_empty() {
                match sha256_file(&part_path) {
                    Ok(h) if h.eq_ignore_ascii_case(&file.sha256) => {}
                    Ok(_) => return Ok(false),
                    Err(e) => return Err(Stop::Failed(format!("{} 读取失败: {e}", file.path))),
                }
            }
            // Windows 上 rename 不会覆盖已有文件，先移走旧的。
            if final_path.exists() {
                let _ = fs::remove_file(&final_path);
            }
            fs::rename(&part_path, &final_path)
                .map_err(|e| Stop::Failed(format!("无法写入 {}: {e}", file.path)))?;
            Ok(true)
        };

        if self.file_ready(file) {
            return Ok(());
        }
        // 上次续传到末尾时 curl 会报「range 无法满足」，所以先看 .part 是否已经完整。
        if finalize()? {
            return self.unpack_if_archive(file, &final_path);
        }

        let mut last_err = String::new();
        for (i, url) in file.urls.iter().enumerate() {
            if control.load(Ordering::SeqCst) == STOPPED {
                return Err(Stop::Paused);
            }
            self.set_progress(
                pack_id,
                PackStatus::Downloading {
                    done: size_of(&part_path),
                    total: file.bytes,
                    file: file.path.clone(),
                    speed_bps: 0,
                },
            );
            self.log(&format!(
                "[modelhub] 下载 {} (源 {}/{})",
                file.path,
                i + 1,
                file.urls.len()
            ));

            let mut cmd = Command::new("curl");
            cmd.args([
                "-f",
                "-k",
                "-L",
                "--connect-timeout",
                "20",
                "--retry",
                "2",
                "-C",
                "-",
                "-o",
            ])
            .arg(&part_path)
            .arg(url)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
            #[cfg(target_os = "windows")]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x08000000);
            }

            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
                    last_err = format!("无法启动 curl: {e}");
                    continue;
                }
            };
            let status = match self.wait_with_progress(pack_id, &mut child, &part_path, file, control)
            {
                Ok(s) => s,
                Err(stop) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(stop);
                }
            };
            if !status.success() {
                last_err = format!("curl 退出码 {}", status.code().unwrap_or(-1));
                self.log(&format!(
                    "[modelhub] {} 自源 {} 下载失败: {last_err}",
                    file.path,
                    i + 1
                ));
                if finalize()? {
                    return self.unpack_if_archive(file, &final_path);
                }
                continue;
            }

            match finalize() {
                Ok(true) => return self.unpack_if_archive(file, &final_path),
                Ok(false) => {
                    last_err = format!("{} 下载不完整（校验未通过）", file.path);
                    let _ = fs::remove_file(&part_path);
                    continue;
                }
                Err(e) => return Err(e),
            }
        }

        Err(Stop::Failed(if last_err.is_empty() {
            format!("{} 没有可用的下载地址", file.path)
        } else {
            format!("{} 下载失败: {last_err}", file.path)
        }))
    }

    /// 文件是否已经就位：普通文件看体积，压缩包看解压出来的文件。
    fn file_ready(&self, file: &ModelFile) -> bool {
        match &file.archive {
            Some(archive) => archive
                .members
                .iter()
                .all(|m| self.models_dir.join(&archive.dir).join(m).is_file()),
            None => file_is_valid(&self.models_dir.join(&file.path), file.min_bytes),
        }
    }

    /// 下载并校验完之后：普通文件到此为止；压缩包再解压到目标目录，成功后删掉压缩包。
    fn unpack_if_archive(&self, file: &ModelFile, archive_path: &Path) -> Result<(), Stop> {
        let Some(archive) = &file.archive else {
            return Ok(());
        };
        let dir = self.models_dir.join(&archive.dir);
        fs::create_dir_all(&dir)
            .map_err(|e| Stop::Failed(format!("无法创建目录 {}: {e}", dir.display())))?;
        // 先清掉旧文件再解压，否则解压会覆盖到一半才失败。正在运行的引擎占着 exe，
        // 删不掉时下面的解压会报错，提示用户先关掉音频功能。
        for member in &archive.members {
            let _ = fs::remove_file(dir.join(member));
        }
        let extracted = extract_zip(archive_path, &dir);
        let _ = fs::remove_file(archive_path);
        extracted.map_err(|e| Stop::Failed(format!("{} 解压失败: {e}", file.path)))?;
        for member in &archive.members {
            if !dir.join(member).is_file() {
                return Err(Stop::Failed(format!(
                    "{} 解压后缺少 {member}",
                    file.path
                )));
            }
        }
        self.log(&format!(
            "[modelhub] {} 已解压到 {}",
            file.path,
            dir.display()
        ));
        Ok(())
    }

    /// 等子进程结束，期间每 200ms 刷新一次进度，并响应暂停。
    fn wait_with_progress(
        &self,
        pack_id: &'static str,
        child: &mut Child,
        part: &Path,
        file: &ModelFile,
        control: &AtomicU8,
    ) -> Result<std::process::ExitStatus, Stop> {
        let mut last_size = size_of(part);
        let mut last_tick = Instant::now();
        let mut speed = 0u64;
        loop {
            if control.load(Ordering::SeqCst) == STOPPED {
                return Err(Stop::Paused);
            }
            std::thread::sleep(Duration::from_millis(200));
            match child.try_wait() {
                Ok(Some(status)) => return Ok(status),
                Ok(None) => {}
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(Stop::Failed(format!("无法获取 curl 状态: {e}")));
                }
            }
            let now_size = size_of(part);
            let now = Instant::now();
            let dt = now.duration_since(last_tick).as_secs_f64();
            if dt >= 0.4 {
                let instant = (now_size.saturating_sub(last_size) as f64 / dt) as u64;
                speed = if speed == 0 { instant } else { (speed * 3 + instant) / 4 };
                last_size = now_size;
                last_tick = now;
            }
            self.set_progress(
                pack_id,
                PackStatus::Downloading {
                    done: now_size,
                    total: file.bytes,
                    file: file.path.clone(),
                    speed_bps: speed,
                },
            );
        }
    }

    fn status_on_disk(&self, pack: &ModelPack) -> PackStatus {
        let complete = pack.files.iter().all(|f| self.file_ready(f));
        if complete {
            PackStatus::Ready
        } else {
            PackStatus::Missing {
                partial: self.partial_bytes(pack),
            }
        }
    }

    fn partial_bytes(&self, pack: &ModelPack) -> u64 {
        pack.files
            .iter()
            .map(|f| size_of(&part_of(&self.models_dir.join(&f.path))))
            .sum()
    }

    fn used_bytes_on_disk(&self, pack: &ModelPack) -> u64 {
        pack.files
            .iter()
            .map(|f| {
                let final_path = self.models_dir.join(&f.path);
                let downloaded = size_of(&final_path) + size_of(&part_of(&final_path));
                match &f.archive {
                    // 解压后压缩包就删了，占用按解压出来的文件算。
                    Some(archive) => archive
                        .members
                        .iter()
                        .map(|m| size_of(&self.models_dir.join(&archive.dir).join(m)))
                        .sum::<u64>()
                        + downloaded,
                    None => downloaded,
                }
            })
            .sum()
    }

    /// 安装线程结束（完成 / 暂停 / 失败）时登记最终状态，并撤下控制标志。
    fn set_status(&self, id: &'static str, status: PackStatus) {
        let mut guard = self.lock();
        let entry = guard.entries.entry(id).or_default();
        entry.status = Some(status);
        entry.control = None;
        guard.version += 1;
    }

    /// 下载途中的进度刷新：只更新状态，保留控制标志以便随时暂停。
    fn set_progress(&self, id: &'static str, status: PackStatus) {
        let mut guard = self.lock();
        let entry = guard.entries.entry(id).or_default();
        entry.status = Some(status);
        guard.version += 1;
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // 持锁期间只做内存操作，不会 panic；真被毒化时数据仍然可用。
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn log(&self, msg: &str) {
        if let Some(log) = &self.log {
            log(msg);
        }
    }
}

fn part_of(final_path: &Path) -> PathBuf {
    let mut name = final_path.file_name().unwrap_or_default().to_os_string();
    name.push(PART_SUFFIX);
    final_path.with_file_name(name)
}

fn size_of(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn file_is_valid(path: &Path, min_bytes: u64) -> bool {
    size_of(path) >= min_bytes && path.is_file()
}

/// 把 zip 解压到 `dir`。`ZipArchive::extract` 自带路径穿越保护（成员含 `..` 会报错）。
fn extract_zip(archive: &Path, dir: &Path) -> Result<(), String> {
    let file = fs::File::open(archive).map_err(|e| e.to_string())?;
    let mut zip = zip::ZipArchive::new(file).map_err(|e| e.to_string())?;
    zip.extract(dir).map_err(|e| e.to_string())
}

fn sha256_file(path: &Path) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    let mut f = fs::File::open(path).map_err(|e| e.to_string())?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex(&hasher.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn short(s: &str) -> &str {
    &s[..s.len().min(8)]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store_in(dir: &Path) -> Store {
        Store::new(dir.to_path_buf())
    }

    fn make_all_files(dir: &Path, pack: &ModelPack) {
        for f in &pack.files {
            let path = dir.join(&f.path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let data = vec![0u8; f.bytes as usize];
            fs::write(&path, data).unwrap();
        }
    }

    #[test]
    fn empty_dir_reports_missing_then_ready_after_files_appear() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(dir.path());
        assert_eq!(store.status("ocr-ppocrv6"), PackStatus::Unknown);

        store.refresh_all();
        assert_eq!(store.version() as usize, catalog().len(), "每个模型包各登记一次状态");
        assert_eq!(store.status("ocr-ppocrv6"), PackStatus::Missing { partial: 0 });
        assert!(!store.is_ready("ocr-ppocrv6"));

        let pack = catalog()[0].clone();
        make_all_files(dir.path(), &pack);
        store.refresh_all();
        assert!(store.is_ready(pack.id));
        assert_eq!(store.total_used_bytes(), pack.total_bytes);
    }

    #[test]
    fn verify_rejects_wrong_hash_and_truncated_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(dir.path());
        let pack = catalog()[0].clone();
        make_all_files(dir.path(), &pack);
        let err = store.verify(pack.id).unwrap_err();
        assert!(err.contains("校验和不匹配"), "{err}");

        let first = &pack.files[0];
        fs::write(dir.path().join(&first.path), vec![0u8; (first.min_bytes / 2) as usize]).unwrap();
        let err = store.verify(pack.id).unwrap_err();
        assert!(err.contains("体积不完整"), "{err}");
    }

    #[test]
    fn partial_file_counts_toward_used_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(dir.path());
        let pack = catalog()[0].clone();
        let final_path = dir.path().join(&pack.files[0].path);
        fs::write(part_of(&final_path), vec![0u8; 4096]).unwrap();

        store.refresh_all();
        assert_eq!(store.status(pack.id), PackStatus::Missing { partial: 4096 });
        assert_eq!(store.total_used_bytes(), 4096);
    }

    #[test]
    fn install_reports_failure_when_no_url_works() {
        // 用一个必然连不上的地址把「换源 → 校验 → 失败」的完整流程走一遍。
        let dir = tempfile::tempdir().unwrap();
        let log: LogFn = Arc::new(|_| {});
        let store = store_in(dir.path()).with_log(log);
        let pack = catalog()[0].clone();
        let file = ModelFile {
            path: pack.files[0].path.clone(),
            urls: vec!["http://127.0.0.1:9/nothing.onnx".into()],
            sha256: String::new(),
            min_bytes: 1024,
            bytes: 4096,
            archive: None,
        };
        let result = store.ensure_file(pack.id, &file, &AtomicU8::new(0));
        assert!(matches!(result, Err(Stop::Failed(_))), "{result:?}");
        assert!(!dir.path().join(&file.path).exists());
    }

    fn make_zip(path: &Path, members: &[(&str, &[u8])]) {
        use std::io::Write as _;

        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut writer = zip::ZipWriter::new(fs::File::create(path).unwrap());
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, data) in members {
            writer.start_file(*name, options).unwrap();
            writer.write_all(data).unwrap();
        }
    }

    fn archive_file(members: &[&str]) -> ModelFile {
        use crate::catalog::Archive;

        ModelFile {
            path: "engine/download.zip".into(),
            urls: vec![],
            sha256: String::new(),
            min_bytes: 100,
            bytes: 100,
            archive: Some(Archive {
                dir: "engine/audio".into(),
                members: members.iter().map(|m| m.to_string()).collect(),
            }),
        }
    }

    /// 压缩包解压到位后：成员就绪、压缩包被删、占用按成员算；缺成员时明确报错。
    #[test]
    fn archive_is_extracted_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_in(dir.path());
        let zip_path = dir.path().join("engine/download.zip");
        make_zip(
            &zip_path,
            &[("a.exe", b"engine"), ("b.dll", b"library")],
        );
        let file = archive_file(&["a.exe", "b.dll"]);

        assert!(!store.file_ready(&file), "还没解压时不算就绪");
        store.unpack_if_archive(&file, &zip_path).unwrap();
        assert!(store.file_ready(&file));
        assert_eq!(
            fs::read(dir.path().join("engine/audio/a.exe")).unwrap(),
            b"engine"
        );
        assert!(!zip_path.exists(), "解压后压缩包被删除");
        let pack = ModelPack {
            id: "t",
            name: String::new(),
            category: crate::catalog::PackCategory::Engine,
            version: "",
            description: String::new(),
            license: String::new(),
            license_note: String::new(),
            gpu_recommended: false,
            files: vec![file],
            total_bytes: 0,
        };
        assert_eq!(store.used_bytes_on_disk(&pack), 13, "engine(6) + library(7)");

        let file = archive_file(&["a.exe", "c.dll"]);
        make_zip(&zip_path, &[("a.exe", b"engine")]);
        let err = store.unpack_if_archive(&file, &zip_path).unwrap_err();
        assert!(matches!(err, Stop::Failed(ref m) if m.contains("缺少 c.dll")), "{err:?}");
    }
}
