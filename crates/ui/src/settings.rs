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

/// 引擎与界面设置，持久化到 `~/.miaocr/settings.json`。
/// 新增字段一律带 `#[serde(default)]`，旧配置文件可以直接读。
#[derive(Clone, Serialize, Deserialize, Default)]
pub struct AppSettings {
    #[serde(default)]
    pub selected_backend: Option<String>,
    #[serde(default)]
    pub baidu_token: String,
    #[serde(default)]
    pub baidu_model: String,
    #[serde(default)]
    pub baidu_use_orientation: bool,
    #[serde(default)]
    pub baidu_use_unwarping: bool,
    #[serde(default)]
    pub baidu_use_chart: bool,

    /// 主题：`system` / `light` / `dark`。
    #[serde(default)]
    pub theme: Option<String>,
    /// 推理线程数，0 表示自动。
    #[serde(default)]
    pub threads: usize,
    /// 结果默认保存目录，空表示 `~/Pictures/喵Agent`。
    #[serde(default)]
    pub output_dir: Option<String>,
    #[serde(default)]
    pub sidebar_collapsed: bool,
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

    /// 百度云端模型：空值回落到默认模型。
    pub fn baidu_model(&self) -> &str {
        if self.baidu_model.trim().is_empty() {
            "PaddleOCR-VL-1.6"
        } else {
            &self.baidu_model
        }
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

    /// 结果默认保存目录（不存在时创建）。
    pub fn output_dir(&self) -> PathBuf {
        let dir = match self.output_dir.as_deref() {
            Some(s) if !s.trim().is_empty() => PathBuf::from(s.trim()),
            _ => {
                let pictures = std::env::var_os("USERPROFILE")
                    .or_else(|| std::env::var_os("HOME"))
                    .map(PathBuf::from)
                    .unwrap_or_else(std::env::temp_dir)
                    .join("Pictures")
                    .join("喵Agent");
                pictures
            }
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
    pub fn load() -> Self {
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

    #[test]
    fn baidu_model_falls_back_when_empty() {
        let s = AppSettings::default();
        assert_eq!(s.baidu_model(), "PaddleOCR-VL-1.6");
        let s2 = AppSettings {
            baidu_model: "custom".into(),
            ..Default::default()
        };
        assert_eq!(s2.baidu_model(), "custom");
    }

    #[test]
    fn old_settings_file_without_new_fields_still_loads() {
        let json = r#"{"selected_backend":"OarOcr","baidu_token":"t"}"#;
        let s: AppSettings = serde_json::from_str(json).unwrap();
        assert_eq!(s.selected_backend.as_deref(), Some("OarOcr"));
        assert_eq!(s.theme(), ThemeSetting::System);
        assert_eq!(s.threads, 0);
        assert!(!s.sidebar_collapsed);
    }

    #[test]
    fn theme_round_trips_through_key() {
        for t in [ThemeSetting::System, ThemeSetting::Light, ThemeSetting::Dark] {
            assert_eq!(ThemeSetting::from_key(t.key()), t);
        }
        assert_eq!(ThemeSetting::from_key("nonsense"), ThemeSetting::System);
    }

    #[test]
    fn agent_config_defaults_apply_to_partial_file() {
        let cfg: AgentConfig = serde_json::from_str(r#"{"api_key":"k"}"#).unwrap();
        assert_eq!(cfg.api_key, "k");
        assert_eq!(cfg.model, "deepseek-chat");
        assert_eq!(cfg.base_url, "https://api.deepseek.com");
    }
}
