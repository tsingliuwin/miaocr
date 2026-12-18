//! 应用设置与数据目录，持久化到 `~/.miaocr/`（目录里有什么见 `miaocr_cli::paths`）。
//!
//! [`AppSettings`] 在界面里只有一份内存副本（`Entity<AppSettings>`），
//! 各页面都读写它，改完立即落盘。「问 AI」和「截图翻译朗读」用的大模型接口（[`AgentConfig`]）
//! 也在这个文件里（`agent` 一项）；旧版本把它单独放在 `agent_config.json`，
//! 启动时由 [`AppSettings::migrate`] 并进来。

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

pub use miaocr_cli::paths::data_dir;

/// 模型目录（`~/.miaocr/models`）。
pub fn models_dir() -> PathBuf {
    data_dir().join("models")
}

/// 今天（本地日期）的产出目录 `~/.miaocr/output/<日期>`，各页「另存为」的对话框从这里开始。
/// 目录不存在就建出来。
pub fn output_dir_today() -> PathBuf {
    output_dir_in_today(&data_dir())
}

fn output_dir_in_today(data_dir: &Path) -> PathBuf {
    let dir = miaocr_cli::paths::output_dir_in(data_dir, SystemTime::now());
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn settings_path() -> PathBuf {
    settings_path_in(&data_dir())
}

fn settings_path_in(data_dir: &Path) -> PathBuf {
    data_dir.join("settings.json")
}

/// 界面主题。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ThemeSetting {
    /// 跟随系统。
    #[default]
    System,
    Light,
    Dark,
}

impl ThemeSetting {
    pub fn label(self) -> &'static str {
        match self {
            Self::System => "跟随系统",
            Self::Light => "浅色",
            Self::Dark => "深色",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    pub fn from_key(key: &str) -> Self {
        match key {
            "light" => Self::Light,
            "dark" => Self::Dark,
            _ => Self::System,
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_hotkey() -> String {
    crate::tray::DEFAULT_HOTKEY.to_string()
}

/// 引擎与界面设置，持久化到 `~/.miaocr/settings.json`。
/// 新增字段一律带 `#[serde(default)]`，旧配置文件可以直接读。
#[derive(Clone, Serialize, Deserialize)]
pub struct AppSettings {
    #[serde(default)]
    pub selected_backend: Option<String>,

    /// 主题：`system` / `light` / `dark`。
    #[serde(default)]
    pub theme: Option<String>,
    /// 推理线程数，0 表示自动。
    #[serde(default)]
    pub threads: usize,
    #[serde(default)]
    pub sidebar_collapsed: bool,
    /// 点右上角的关闭时缩到托盘，而不是退出。
    #[serde(default = "default_true")]
    pub close_to_tray: bool,
    /// 截图识别的全局快捷键（`Ctrl+Alt+Q` 这样的写法），`off` 表示不启用。
    #[serde(default = "default_hotkey")]
    pub hotkey: String,
    /// 记录调试日志到 `~/.miaocr/logs/run.log`（见 `logging.rs`）。平时关着，排查问题时才打开。
    #[serde(default)]
    pub debug_log: bool,
    /// 「问 AI」和「截图翻译朗读」用的大模型接口。旧版本的设置文件里没有这一项，
    /// 那时它单独放在 `agent_config.json`，读取时见 [`AgentConfig::load`]。
    #[serde(default)]
    pub agent: Option<AgentConfig>,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            selected_backend: None,
            theme: None,
            threads: 0,
            sidebar_collapsed: false,
            close_to_tray: default_true(),
            hotkey: default_hotkey(),
            debug_log: false,
            agent: None,
        }
    }
}

fn read_settings_in(data_dir: &Path) -> Option<AppSettings> {
    std::fs::read_to_string(settings_path_in(data_dir))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
}

impl AppSettings {
    pub fn load() -> Self {
        read_settings_in(&data_dir()).unwrap_or_default()
    }

    pub fn save(&self) {
        self.write_to(&settings_path());
    }

    /// 写成 JSON 存到 `path`，返回写没写成功。
    fn write_to(&self, path: &Path) -> bool {
        let content = match serde_json::to_string_pretty(self) {
            Ok(content) => content,
            Err(e) => {
                crate::logging::safe_eprint(&format!("[config] 序列化 settings 失败: {e}"));
                return false;
            }
        };
        match std::fs::write(path, content) {
            Ok(()) => true,
            Err(e) => {
                crate::logging::safe_eprint(&format!(
                    "[config] 写入 {} 失败: {e}",
                    path.display()
                ));
                false
            }
        }
    }

    /// 把旧版本单独放的 `agent_config.json`（大模型接口）并进 `settings.json` 的 `agent`。启动时调一次。
    ///
    /// 设置里已经有 `agent`、或者旧文件已经不在：什么都不做。旧文件读不懂、或者 `settings.json`
    /// 读不懂（并进去会把它原来的内容冲掉）：也不动，两个文件都留着。导入之后写回 `settings.json`，
    /// 写成功了才删掉旧文件——里面有 API Key，不留第二份。
    pub fn migrate() {
        migrate_in(&data_dir());
    }

    /// 解析后的截图识别快捷键；不启用或写法不认识时是 `None`。
    /// 空串（旧配置）回落到默认快捷键。
    pub fn hotkey(&self) -> Option<crate::tray::Hotkey> {
        let text = self.hotkey.trim();
        if text.is_empty() {
            return crate::tray::parse_hotkey(crate::tray::DEFAULT_HOTKEY);
        }
        crate::tray::parse_hotkey(text)
    }

    pub fn theme(&self) -> ThemeSetting {
        self.theme
            .as_deref()
            .map(ThemeSetting::from_key)
            .unwrap_or_default()
    }

    pub fn set_theme(&mut self, theme: ThemeSetting) {
        self.theme = Some(theme.key().to_string());
    }

    /// 实际生效的推理线程数。
    pub fn threads_or_default(&self) -> usize {
        if self.threads == 0 {
            infer::default_threads()
        } else {
            self.threads
        }
    }
}

/// 设置文件的修改时间。首页和截图翻译页隔一会儿看一眼，变了就重新读接口配置。
pub fn settings_mtime() -> Option<SystemTime> {
    std::fs::metadata(settings_path())
        .and_then(|m| m.modified())
        .ok()
}

/// 旧版本单独放大模型接口的文件。
fn legacy_agent_config_path_in(data_dir: &Path) -> PathBuf {
    data_dir.join("agent_config.json")
}

/// 读旧版本的 `agent_config.json`；没有或者读不懂都是 `None`。
fn read_legacy_agent_config(data_dir: &Path) -> Option<AgentConfig> {
    std::fs::read_to_string(legacy_agent_config_path_in(data_dir))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
}

fn migrate_in(data_dir: &Path) {
    let Some(legacy) = read_legacy_agent_config(data_dir) else {
        return;
    };
    let path = settings_path_in(data_dir);
    let mut settings = match read_settings_in(data_dir) {
        Some(settings) => settings,
        None if path.exists() => {
            crate::logging::safe_eprint(&format!(
                "[config] {} 读不懂，agent_config.json 原样留着",
                path.display()
            ));
            return;
        }
        None => AppSettings::default(),
    };
    if settings.agent.is_some() {
        return;
    }
    settings.agent = Some(legacy);
    if settings.write_to(&path) {
        let _ = std::fs::remove_file(legacy_agent_config_path_in(data_dir));
    }
}

/// 「问 AI」和「截图翻译朗读」用的大模型接口（DeepSeek / OpenAI 兼容），
/// 存在设置文件的 `agent` 一项里。
#[derive(Clone, Serialize, Deserialize)]
pub struct AgentConfig {
    #[serde(default)]
    pub api_key: String,
    #[serde(default = "default_agent_model")]
    pub model: String,
    #[serde(default = "default_agent_base_url")]
    pub base_url: String,
}

fn default_agent_model() -> String {
    "deepseek-chat".to_string()
}

fn default_agent_base_url() -> String {
    "https://api.deepseek.com".to_string()
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            api_key: String::new(),
            model: default_agent_model(),
            base_url: default_agent_base_url(),
        }
    }
}

impl AgentConfig {
    /// 现在该用的接口：设置里的 `agent`；设置里没有（旧版本的设置文件）就回落到当时单独放的
    /// `agent_config.json`；都没有就是默认值（没填 Key）。
    ///
    /// 环境变量 `MIAOCR_LLM_MOCK` 非空时不读文件，直接用不联网的模拟接口
    ///（地址以 `mock://` 开头），用来在没有 API Key 的机器上走通「问 AI」和翻译的界面。
    pub fn load() -> Self {
        if std::env::var_os("MIAOCR_LLM_MOCK").is_some_and(|value| !value.is_empty()) {
            return Self {
                base_url: "mock://env".into(),
                ..Self::default()
            };
        }
        let data_dir = data_dir();
        read_settings_in(&data_dir)
            .and_then(|settings| settings.agent)
            .or_else(|| read_legacy_agent_config(&data_dir))
            .unwrap_or_default()
    }

    /// 接口地址有没有明显的填写错误（设置页的输入框下面显示）：没问题返回 `None`，有问题返回一句说明。
    /// 空着不算错（保存时换成默认地址）；`mock://` 开头是调试用的模拟接口，也不算错；
    /// 其余的必须是 `http://` 或 `https://` 开头、带主机名的完整地址，发请求时 ureq 也是这么解析的。
    pub fn base_url_error(base_url: &str) -> Option<String> {
        let trimmed = base_url.trim();
        if trimmed.is_empty() || trimmed.starts_with(crate::agent_bridge::MOCK_BASE_URL) {
            return None;
        }
        let parsed = url::Url::parse(trimmed).ok().filter(|url| {
            matches!(url.scheme(), "http" | "https") && url.host_str().is_some()
        });
        parsed.map_or_else(
            || Some("地址不对：要以 http:// 或 https:// 开头".to_string()),
            |_| None,
        )
    }

    /// API Key 有没有明显的填写错误：中间夹着空格或换行多半是多复制了别的字符（首尾的空白保存时会去掉）。
    /// 空着不算错：本地跑的服务（Ollama 这些）不需要密钥。
    pub fn api_key_error(api_key: &str) -> Option<String> {
        let trimmed = api_key.trim();
        if trimmed.is_empty() {
            return None;
        }
        trimmed
            .chars()
            .any(char::is_whitespace)
            .then(|| "密钥里有空格或换行，可能多复制了字符".to_string())
    }

    /// 模型名有没有明显的填写错误：中间不能夹空白。空着不算错（保存时换成默认的模型）。
    pub fn model_error(model: &str) -> Option<String> {
        let trimmed = model.trim();
        if trimmed.is_empty() {
            return None;
        }
        trimmed
            .chars()
            .any(char::is_whitespace)
            .then(|| "模型名里有空格或换行，可能多输入了".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 旧的设置文件照样能读：缺的新字段取默认值，已经删掉的字段（百度云端引擎的 token、
    /// 结果保存目录）被忽略
    #[test]
    fn old_settings_file_still_loads() {
        let json = r#"{"selected_backend":"OarOcr","baidu_token":"t","output_dir":"D:/out"}"#;
        let s: AppSettings = serde_json::from_str(json).unwrap();
        assert_eq!(s.selected_backend.as_deref(), Some("OarOcr"));
        assert_eq!(s.theme(), ThemeSetting::System);
        assert_eq!(s.threads, 0);
        assert!(!s.sidebar_collapsed);
        assert!(s.close_to_tray, "缩到托盘默认开着");
        assert_eq!(s.hotkey(), crate::tray::parse_hotkey(crate::tray::DEFAULT_HOTKEY));
        assert_eq!(
            AppSettings { hotkey: "off".into(), ..Default::default() }.hotkey(),
            None
        );
        assert_eq!(
            AppSettings { hotkey: "F2".into(), ..Default::default() }.hotkey(),
            crate::tray::parse_hotkey("F2")
        );
        assert!(!s.debug_log, "调试日志默认关着");
        let on: AppSettings = serde_json::from_str(r#"{"debug_log":true}"#).unwrap();
        assert!(on.debug_log, "打开了就记住，下次启动还生效");
        assert!(s.agent.is_none(), "旧文件里没有接口配置");
    }

    #[test]
    fn theme_round_trips_through_key() {
        for t in [ThemeSetting::System, ThemeSetting::Light, ThemeSetting::Dark] {
            assert_eq!(ThemeSetting::from_key(t.key()), t);
        }
        assert_eq!(ThemeSetting::from_key("nonsense"), ThemeSetting::System);
    }

    /// 接口配置跟着设置一起存：缺的字段取默认值，存回去再读出来还是同一份
    #[test]
    fn agent_config_lives_in_the_settings_file() {
        let settings: AppSettings =
            serde_json::from_str(r#"{"agent":{"api_key":"k","model":"m"}}"#).unwrap();
        let agent = settings.agent.clone().expect("读到了接口配置");
        assert_eq!(agent.api_key, "k");
        assert_eq!(agent.model, "m");
        assert_eq!(agent.base_url, "https://api.deepseek.com");

        let json = serde_json::to_string(&settings).unwrap();
        assert!(json.contains(r#""agent""#), "存回去还带着它：{json}");
        assert!(json.contains(r#""model":"m""#));
        let back: AppSettings = serde_json::from_str(&json).unwrap();
        assert_eq!(back.agent.unwrap().api_key, "k");
    }

    /// 设置页输入框的检查：空着和调试用的模拟地址不算错，别的地址必须是 http:// 或 https:// 开头的完整地址；
    /// 密钥和模型名中间不能夹空白
    #[test]
    fn agent_fields_report_obvious_mistakes() {
        for ok in [
            "",
            "  ",
            "https://api.deepseek.com",
            "http://localhost:11434/v1",
            "https://host:8443/x?y=1",
            "mock://env",
            "  https://api.deepseek.com  ",
        ] {
            assert_eq!(AgentConfig::base_url_error(ok), None, "{ok:?}");
        }
        for bad in [
            "api.deepseek.com",
            "localhost:11434",
            "https://",
            "ftp://x.com",
            "https://a b.com",
            "https://host:port",
            "http//x.com",
        ] {
            assert!(AgentConfig::base_url_error(bad).is_some(), "{bad:?}");
        }

        for ok in ["", "sk-abc123", "  sk-abc123  "] {
            assert_eq!(AgentConfig::api_key_error(ok), None, "{ok:?}");
        }
        for bad in ["sk-abc 123", "sk-abc\n123", "sk abc"] {
            assert!(AgentConfig::api_key_error(bad).is_some(), "{bad:?}");
        }

        assert_eq!(AgentConfig::model_error(""), None);
        assert_eq!(AgentConfig::model_error("deepseek-chat"), None);
        assert!(AgentConfig::model_error("deepseek chat").is_some());
    }

    fn temp_data_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("miaocr-settings-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 旧版本的 `agent_config.json` 并进 `settings.json`，别的设置都还在，旧文件删掉
    #[test]
    fn legacy_agent_config_is_imported_and_removed() {
        let dir = temp_data_dir("import");
        std::fs::write(settings_path_in(&dir), r#"{"hotkey":"F2","threads":3}"#).unwrap();
        std::fs::write(
            legacy_agent_config_path_in(&dir),
            r#"{"api_key":"old-key","model":"old-model"}"#,
        )
        .unwrap();

        migrate_in(&dir);

        let settings = read_settings_in(&dir).unwrap();
        let agent = settings.agent.expect("并进来了");
        assert_eq!(agent.api_key, "old-key");
        assert_eq!(agent.model, "old-model");
        assert_eq!(agent.base_url, "https://api.deepseek.com");
        assert_eq!(settings.hotkey, "F2", "别的设置不能丢");
        assert_eq!(settings.threads, 3);
        assert!(!legacy_agent_config_path_in(&dir).exists(), "写成功之后旧文件要删掉");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 还没有 `settings.json`（只用过命令行）时直接建一份
    #[test]
    fn legacy_agent_config_is_imported_without_a_settings_file() {
        let dir = temp_data_dir("fresh");
        std::fs::write(legacy_agent_config_path_in(&dir), r#"{"api_key":"k"}"#).unwrap();
        migrate_in(&dir);
        let settings = read_settings_in(&dir).unwrap();
        assert_eq!(settings.agent.unwrap().api_key, "k");
        assert_eq!(settings.hotkey, crate::tray::DEFAULT_HOTKEY, "其余取默认值");
        assert!(!legacy_agent_config_path_in(&dir).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 设置里已经有接口配置（用户改过）：以它为准，旧文件不动
    #[test]
    fn existing_agent_config_wins_over_the_legacy_file() {
        let dir = temp_data_dir("existing");
        let before = r#"{"agent":{"api_key":"new-key","model":"deepseek-chat","base_url":"https://api.deepseek.com"}}"#;
        std::fs::write(settings_path_in(&dir), before).unwrap();
        std::fs::write(legacy_agent_config_path_in(&dir), r#"{"api_key":"old-key"}"#).unwrap();
        migrate_in(&dir);
        assert_eq!(read_settings_in(&dir).unwrap().agent.unwrap().api_key, "new-key");
        assert!(legacy_agent_config_path_in(&dir).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 读不懂的文件都不动：旧文件读不懂就留着（里面可能是用户手抄的 Key），
    /// `settings.json` 读不懂也不能拿默认值把它冲掉
    #[test]
    fn unreadable_files_are_left_alone() {
        let dir = temp_data_dir("unreadable");
        std::fs::write(legacy_agent_config_path_in(&dir), "{oops").unwrap();
        migrate_in(&dir);
        assert!(!settings_path_in(&dir).exists(), "旧文件读不懂就什么都不写");
        assert!(legacy_agent_config_path_in(&dir).exists());

        std::fs::write(legacy_agent_config_path_in(&dir), r#"{"api_key":"k"}"#).unwrap();
        std::fs::write(settings_path_in(&dir), "{also broken").unwrap();
        migrate_in(&dir);
        assert_eq!(
            std::fs::read_to_string(settings_path_in(&dir)).unwrap(),
            "{also broken"
        );
        assert!(legacy_agent_config_path_in(&dir).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 「另存为」默认落在数据目录下 `output/<今天的日期>`，目录不存在就建
    #[test]
    fn manual_saves_start_in_todays_output_folder() {
        let dir = temp_data_dir("output");
        let today = output_dir_in_today(&dir);
        assert_eq!(today.parent(), Some(dir.join("output").as_path()));
        let name = today.file_name().unwrap().to_string_lossy().to_string();
        assert_eq!(name.len(), 10, "2026-12-17 这样的日期：{name}");
        assert_eq!(&name[4..5], "-");
        assert_eq!(&name[7..8], "-");
        assert!(today.is_dir());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
