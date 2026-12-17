//! 应用设置与数据目录，持久化到 `~/.miaocr/`。
//!
//! [`AppSettings`] 在界面里只有一份内存副本（`Entity<AppSettings>`），
//! 各页面都读写它，改完立即落盘。

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// 应用数据目录（`~/.miaocr`）。
pub fn data_dir() -> PathBuf {
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."));
    let dir = home.join(".miaocr");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// 模型目录（`~/.miaocr/models`）。
pub fn models_dir() -> PathBuf {
    data_dir().join("models")
}

/// 结果默认保存目录（`~/.miaocr/output`）。设置里另选了目录就用另选的。
pub fn default_output_dir() -> PathBuf {
    data_dir().join("output")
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
    /// 结果自己另选的保存目录；空或者只有空白时用 [`default_output_dir`]。
    #[serde(default)]
    pub output_dir: Option<String>,
    #[serde(default)]
    pub sidebar_collapsed: bool,
    /// 点右上角的关闭时缩到托盘，而不是退出。
    #[serde(default = "default_true")]
    pub close_to_tray: bool,
    /// 截图识别的全局快捷键（`Ctrl+Alt+Q` 这样的写法），`off` 表示不启用。
    #[serde(default = "default_hotkey")]
    pub hotkey: String,
    /// 记录调试日志到 `~/.miaocr/run.log`（见 `logging.rs`）。平时关着，排查问题时才打开。
    #[serde(default)]
    pub debug_log: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            selected_backend: None,
            theme: None,
            threads: 0,
            output_dir: None,
            sidebar_collapsed: false,
            close_to_tray: default_true(),
            hotkey: default_hotkey(),
            debug_log: false,
        }
    }
}

impl AppSettings {
    pub fn load() -> Self {
        let path = data_dir().join("settings.json");
        std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let path = data_dir().join("settings.json");
        match serde_json::to_string_pretty(self) {
            Ok(content) => {
                if let Err(e) = std::fs::write(&path, content) {
                    crate::logging::safe_eprint(&format!(
                        "[config] 写入 {} 失败: {e}",
                        path.display()
                    ));
                }
            }
            Err(e) => crate::logging::safe_eprint(&format!("[config] 序列化 settings 失败: {e}")),
        }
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

    /// 结果保存目录（不存在时创建）：另选了就用另选的，否则是 `~/.miaocr/output`。
    pub fn output_dir(&self) -> PathBuf {
        let dir = match self.output_dir.as_deref() {
            Some(s) if !s.trim().is_empty() => PathBuf::from(s.trim()),
            _ => default_output_dir(),
        };
        let _ = std::fs::create_dir_all(&dir);
        dir
    }
}

/// Agent 配置（DeepSeek / OpenAI 兼容），持久化到 `~/.miaocr/agent_config.json`。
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
    /// 环境变量 `MIAOCR_LLM_MOCK` 非空时不读文件，直接用不联网的模拟接口
    ///（地址以 `mock://` 开头），用来在没有 API Key 的机器上走通「问 AI」和翻译的界面。
    pub fn load() -> Self {
        if std::env::var_os("MIAOCR_LLM_MOCK").is_some_and(|value| !value.is_empty()) {
            return Self {
                base_url: "mock://env".into(),
                ..Self::default()
            };
        }
        let path = data_dir().join("agent_config.json");
        std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let path = data_dir().join("agent_config.json");
        match serde_json::to_string_pretty(self) {
            Ok(content) => {
                if let Err(e) = std::fs::write(&path, content) {
                    crate::logging::safe_eprint(&format!(
                        "[config] 写入 {} 失败: {e}",
                        path.display()
                    ));
                }
            }
            Err(e) => {
                crate::logging::safe_eprint(&format!("[config] 序列化 agent_config 失败: {e}"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 旧的设置文件照样能读：缺的新字段取默认值，已经删掉的字段（百度云端引擎的 token）被忽略
    #[test]
    fn old_settings_file_still_loads() {
        let json = r#"{"selected_backend":"OarOcr","baidu_token":"t"}"#;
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
    }

    #[test]
    fn theme_round_trips_through_key() {
        for t in [ThemeSetting::System, ThemeSetting::Light, ThemeSetting::Dark] {
            assert_eq!(ThemeSetting::from_key(t.key()), t);
        }
        assert_eq!(ThemeSetting::from_key("nonsense"), ThemeSetting::System);
    }

    /// 结果默认存到数据目录下的 output 子目录；另选过目录就用另选的
    #[test]
    fn output_dir_defaults_to_data_dir_subfolder() {
        let default = default_output_dir();
        assert_eq!(default, data_dir().join("output"));
        assert_eq!(AppSettings::default().output_dir(), default);
        assert_eq!(
            AppSettings { output_dir: Some("  ".into()), ..Default::default() }.output_dir(),
            default,
            "只有空白也算没填"
        );
        let picked = std::env::temp_dir().join(format!("miaocr_output_test_{}", std::process::id()));
        let dir = AppSettings {
            output_dir: Some(picked.display().to_string()),
            ..Default::default()
        }
        .output_dir();
        assert_eq!(dir, picked);
        assert!(dir.is_dir(), "目录不存在时会创建");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn agent_config_defaults_apply_to_partial_file() {
        let cfg: AgentConfig = serde_json::from_str(r#"{"api_key":"k"}"#).unwrap();
        assert_eq!(cfg.api_key, "k");
        assert_eq!(cfg.model, "deepseek-chat");
        assert_eq!(cfg.base_url, "https://api.deepseek.com");
    }
}
