//! ONNX Runtime 会话缓存：同一份模型文件只加载一份，按内存预算自动卸载最久没用的。

use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Instant;

use anyhow::{anyhow, Context, Result};
use ort::session::builder::GraphOptimizationLevel;
use ort::session::Session;

/// 默认内存预算。模型文件有多大，加载后占的内存就大致按这个数估。
const DEFAULT_BUDGET_BYTES: u64 = 3 * 1024 * 1024 * 1024;

static CACHE: OnceLock<SessionCache> = OnceLock::new();
static THREADS: AtomicUsize = AtomicUsize::new(0);

/// 推理线程数：逻辑核数，限制在 1 到 8 之间，给界面留出余量。
pub fn default_threads() -> usize {
    let logical = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    logical.clamp(1, 8)
}

/// 当前生效的推理线程数。
pub fn threads() -> usize {
    match THREADS.load(Ordering::SeqCst) {
        0 => default_threads(),
        n => n,
    }
}

/// 初始化 ONNX Runtime。重复调用无害；线程数在每次调用后更新，
/// 对之后新加载的模型生效。
pub fn init(threads: usize) {
    THREADS.store(threads.max(1), Ordering::SeqCst);
    // 返回 false 只表示之前已经初始化过。
    let _ = ort::init().with_name("miaocr").commit();
}

fn ensure_init() {
    if THREADS.load(Ordering::SeqCst) == 0 {
        init(default_threads());
    }
}

struct Entry {
    session: Session,
    bytes: u64,
    last_used: Instant,
}

/// 已加载模型的概要，供状态栏和模型管理页显示。
#[derive(Debug, Clone)]
pub struct ModelInfo {
    pub name: String,
    pub bytes: u64,
}

pub struct SessionCache {
    budget_bytes: AtomicU64,
    inner: Mutex<HashMap<PathBuf, Entry>>,
}

/// 持有一个已加载会话的句柄。存活期间会话不会被卸载，也不会被别的线程同时使用。
pub struct LoadedModel<'a> {
    map: MutexGuard<'a, HashMap<PathBuf, Entry>>,
    key: PathBuf,
}

impl Deref for LoadedModel<'_> {
    type Target = Session;

    fn deref(&self) -> &Session {
        &self
            .map
            .get(&self.key)
            .expect("句柄存活期间条目必然存在")
            .session
    }
}

impl DerefMut for LoadedModel<'_> {
    fn deref_mut(&mut self) -> &mut Session {
        &mut self
            .map
            .get_mut(&self.key)
            .expect("句柄存活期间条目必然存在")
            .session
    }
}

impl LoadedModel<'_> {
    /// 模型文件名。
    pub fn name(&self) -> String {
        self.key
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// 模型文件体积，用作内存占用的估计值。
    pub fn bytes(&self) -> u64 {
        self.map.get(&self.key).map(|e| e.bytes).unwrap_or(0)
    }
}

impl SessionCache {
    /// 全局缓存。
    pub fn global() -> &'static SessionCache {
        CACHE.get_or_init(|| SessionCache {
            budget_bytes: AtomicU64::new(DEFAULT_BUDGET_BYTES),
            inner: Mutex::new(HashMap::new()),
        })
    }

    pub fn budget_bytes(&self) -> u64 {
        self.budget_bytes.load(Ordering::SeqCst)
    }

    /// 设置内存预算。调小后会立即卸载最久没用的模型，直到不超预算。
    pub fn set_budget_bytes(&self, bytes: u64) {
        self.budget_bytes.store(bytes, Ordering::SeqCst);
        let mut map = self.lock();
        self.evict_if_needed(&mut map, None);
    }

    /// 加载（或复用）一份模型。调用方持有返回的句柄期间独占这份会话。
    ///
    /// 整个缓存共用一把锁，句柄存活期间锁不释放：同一线程必须先放下一个句柄
    /// 再加载下一个模型，否则会自己等自己。
    pub fn load(&self, path: &Path) -> Result<LoadedModel<'_>> {
        ensure_init();
        let key = std::fs::canonicalize(path)
            .with_context(|| format!("模型文件不存在: {}", path.display()))?;
        let mut map = self.lock();
        if !map.contains_key(&key) {
            let session = build_session(&key, threads())?;
            let bytes = std::fs::metadata(&key).map(|m| m.len()).unwrap_or(0);
            map.insert(
                key.clone(),
                Entry {
                    session,
                    bytes,
                    last_used: Instant::now(),
                },
            );
            self.evict_if_needed(&mut map, Some(&key));
        }
        if let Some(entry) = map.get_mut(&key) {
            entry.last_used = Instant::now();
        }
        Ok(LoadedModel { map, key })
    }

    /// 卸载一份模型。正在被使用时留到下次淘汰检查再处理。
    pub fn unload(&self, path: &Path) {
        let key = std::fs::canonicalize(path).ok();
        if let Some(key) = key {
            self.lock().remove(&key);
        }
    }

    pub fn unload_all(&self) {
        self.lock().clear();
    }

    pub fn loaded(&self) -> Vec<ModelInfo> {
        self.lock()
            .iter()
            .map(|(path, entry)| ModelInfo {
                name: path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                bytes: entry.bytes,
            })
            .collect()
    }

    pub fn loaded_bytes(&self) -> u64 {
        self.lock().values().map(|e| e.bytes).sum()
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<PathBuf, Entry>> {
        // 持锁期间只做内存操作，不会 panic；真被毒化时数据仍然可用。
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 超出预算时按「最久没用」依次卸载，`keep` 指定的那份不动。
    fn evict_if_needed(&self, map: &mut HashMap<PathBuf, Entry>, keep: Option<&Path>) {
        let budget = self.budget_bytes();
        loop {
            let total: u64 = map.values().map(|e| e.bytes).sum();
            if total <= budget {
                break;
            }
            let victim = map
                .iter()
                .filter(|(k, _)| Some(k.as_path()) != keep)
                .min_by_key(|(_, e)| e.last_used)
                .map(|(k, _)| k.clone());
            match victim {
                Some(k) => {
                    map.remove(&k);
                }
                None => break,
            }
        }
    }
}

fn build_session(path: &Path, threads: usize) -> Result<Session> {
    let mut builder = Session::builder()
        .map_err(|e| anyhow!("初始化 ONNX Runtime 失败: {e}"))?
        .with_intra_threads(threads)
        .map_err(|e| anyhow!("设置推理线程数失败: {e}"))?
        .with_optimization_level(GraphOptimizationLevel::Level3)
        .map_err(|e| anyhow!("设置图优化级别失败: {e}"))?
        .with_execution_providers([ort::ep::CPU::default().build()])
        .map_err(|e| anyhow!("注册 CPU 执行提供器失败: {e}"))?;
    builder
        .commit_from_file(path)
        .map_err(|e| anyhow!("加载模型失败 {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thread_count_stays_within_bounds() {
        assert!(default_threads() >= 1);
        assert!(default_threads() <= 8);
        init(0);
        assert_eq!(threads(), 1);
        init(16);
        assert_eq!(threads(), 16);
        init(default_threads());
    }

    /// 真实加载一份已安装的模型。设置 MIAOCR_TEST_MODELS=1 且本机装有
    /// PP-OCRv6 时才跑，用来确认运行时能正常起来。
    #[test]
    fn loads_installed_model_when_available() {
        if std::env::var_os("MIAOCR_TEST_MODELS").is_none() {
            return;
        }
        let path = modelhub_dir().join("ppocrv6_small_det.onnx");
        if !path.exists() {
            return;
        }
        let cache = SessionCache::new_for_test();
        let model = cache.load(&path).expect("应能加载 PP-OCRv6 检测模型");
        assert!(!model.inputs().is_empty());
        assert!(model.bytes() > 1_000_000);
        assert!(model.name().ends_with(".onnx"));
    }

    fn modelhub_dir() -> PathBuf {
        PathBuf::from(
            std::env::var_os("USERPROFILE")
                .or_else(|| std::env::var_os("HOME"))
                .unwrap_or_default(),
        )
        .join(".miaocr")
        .join("models")
    }

    impl SessionCache {
        fn new_for_test() -> &'static SessionCache {
            static TEST_CACHE: OnceLock<SessionCache> = OnceLock::new();
            TEST_CACHE.get_or_init(|| SessionCache {
                budget_bytes: AtomicU64::new(DEFAULT_BUDGET_BYTES),
                inner: Mutex::new(HashMap::new()),
            })
        }
    }
}
