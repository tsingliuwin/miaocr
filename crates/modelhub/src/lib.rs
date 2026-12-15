//! 模型中心：模型包清单、下载安装与状态查询。
//!
//! 对 UI 框架零依赖。应用启动时调用 [`init`] 注入模型目录与日志回调，
//! 之后通过全局函数查询和操作；耗时操作都在后台线程里执行，
//! 状态变化用 [`version`] 计数器表示，调用方轮询即可。

mod catalog;
mod store;

use std::path::PathBuf;
use std::sync::OnceLock;

pub use catalog::{
    catalog, categories, github_mirrors, hf_mirrors, modelscope, pack, Archive, ModelFile,
    ModelPack, PackCategory,
};
pub use store::{LogFn, PackSnapshot, PackStatus, Store};

static STORE: OnceLock<Store> = OnceLock::new();

/// 初始化全局模型中心并扫描磁盘上已有的模型。
pub fn init(models_dir: PathBuf, log: LogFn) -> &'static Store {
    let store = STORE.get_or_init(|| Store::new(models_dir).with_log(log));
    store.refresh_all();
    store
}

/// 全局模型中心；没调用过 [`init`] 时使用默认目录 `~/.miaocr/models`。
pub fn store() -> &'static Store {
    STORE.get_or_init(|| {
        let store = Store::new(default_models_dir());
        store.refresh_all();
        store
    })
}

pub fn models_dir() -> PathBuf {
    store().models_dir().to_path_buf()
}

/// 每次状态变化加一。
pub fn version() -> u64 {
    store().version()
}

pub fn status(id: &str) -> PackStatus {
    store().status(id)
}

pub fn is_ready(id: &str) -> bool {
    store().is_ready(id)
}

pub fn snapshots() -> Vec<PackSnapshot> {
    store().snapshots()
}

pub fn refresh() {
    store().refresh_all();
}

pub fn install(id: &str) -> Result<(), String> {
    store().install(id)
}

pub fn pause(id: &str) {
    store().pause(id)
}

pub fn remove(id: &str) -> Result<(), String> {
    store().remove(id)
}

pub fn verify(id: &str) -> Result<(), String> {
    store().verify(id)
}

/// 模型目录下某个文件的完整路径（`rel` 应来自清单）。
pub fn file_path(rel: &str) -> PathBuf {
    store().file_path(rel)
}

pub fn total_used_bytes() -> u64 {
    store().total_used_bytes()
}

/// 把字节数格式化成界面用的简短字符串，例如 `1.8 GB`、`21.2 MB`、`74 KB`。
pub fn format_bytes(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;
    if bytes >= GB {
        format!("{:.1} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.1} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{} KB", bytes / KB)
    } else {
        format!("{bytes} B")
    }
}

/// 把速率格式化成界面用的字符串，例如 `3.4 MB/s`。
pub fn format_speed(bps: u64) -> String {
    format!("{}/s", format_bytes(bps))
}

fn default_models_dir() -> PathBuf {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".miaocr").join("models")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_formatting_uses_readable_units() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(74_947), "73 KB");
        assert_eq!(format_bytes(21_159_378), "20.2 MB");
        assert_eq!(format_bytes(1_610_612_736), "1.5 GB");
        assert_eq!(format_speed(3_500_000), "3.3 MB/s");
    }
}
