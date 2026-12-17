//! 命令行和调用方之间的约定：`--json` 时 stdout 上的那个对象，以及 `list --json` 给出的能力清单。
//! 问 AI 的工具（`crates/tools`）按同一份结构读结果，两边不会各写一套。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;

/// 调用失败的原因类别，调用方据此决定怎么提示。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// 参数不对：缺输入、文件打不开、取值超出范围。
    BadInput,
    /// 依赖的模型包还没下载，`missing_packs` 里列着是哪几个。
    MissingPacks,
    /// 模型或引擎运行出错。
    ModelError,
    /// 命令行程序自己的问题（没有这个能力等）。
    Internal,
}

/// 产出文件的类型。现在只有图片和音频；视频留好位置。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    Image,
    Audio,
    Video,
    File,
}

/// 一个产出文件。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileInfo {
    pub kind: FileKind,
    pub path: PathBuf,
    /// 给人看的一句话，比如「音频 · 12.3 秒」。
    pub label: String,
    /// 音频时长（秒）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seconds: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
}

/// 一次调用的结果。成功时带 `text`（应用的文字产出）和 `files`；失败时带 `code` 和 `error`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommandResult {
    pub ok: bool,
    #[serde(default)]
    pub app: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub files: Vec<FileInfo>,
    /// 从命令行程序启动到出结果一共用了多久。
    pub elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<ErrorCode>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_packs: Vec<String>,
}

impl CommandResult {
    pub fn ok(app: &str, text: String, files: Vec<FileInfo>, elapsed_ms: u64) -> Self {
        Self {
            ok: true,
            app: app.to_string(),
            text,
            files,
            elapsed_ms,
            code: None,
            error: String::new(),
            missing_packs: Vec::new(),
        }
    }

    pub fn fail(code: ErrorCode, error: String, elapsed_ms: u64, missing_packs: Vec<String>) -> Self {
        Self {
            ok: false,
            app: String::new(),
            text: String::new(),
            files: Vec::new(),
            elapsed_ms,
            code: Some(code),
            error,
            missing_packs,
        }
    }
}

/// `list --json` 的输出：所有能力和各自怎么用。别的 agent 读它就能会用。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Catalog {
    pub name: String,
    pub version: String,
    /// 数据目录（模型在它下面的 `models` 里，产出默认写进 `output`）。
    pub data_dir: PathBuf,
    pub apps: Vec<AppInfo>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppInfo {
    /// 也是子命令的名字。
    pub id: String,
    pub name: String,
    pub description: String,
    /// 能给的输入：`image` / `screen_region` / `audio` / `text`。
    pub inputs: Vec<String>,
    /// 产出：`text` / `image` / `audio`。
    pub outputs: Vec<String>,
    /// 默认参数下依赖的模型包是否都已下载。
    pub ready: bool,
    pub packs: Vec<PackRef>,
    pub params: Vec<ParamInfo>,
    /// 一个照着改就能用的例子。
    pub usage: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PackRef {
    pub id: String,
    pub name: String,
    pub ready: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParamInfo {
    /// 命令行上的开关，比如 `--voice`。
    pub flag: String,
    pub label: String,
    /// `select` / `number` / `switch` / `text`。
    pub kind: String,
    /// 下拉的取值；只有 `select` 有。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<OptionInfo>>,
    /// 默认值；开关是 `true` / `false`。
    pub default: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OptionInfo {
    pub value: String,
    pub label: String,
}

/// `models list` 里的一行。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PackInfo {
    pub id: String,
    pub name: String,
    pub category: String,
    pub description: String,
    pub license: String,
    /// 完整下载后的体积。
    pub bytes: u64,
    /// `ready` / `missing` / `downloading` / `failed`。
    pub status: String,
    /// 已经落盘的字节数（含没下完的部分）。
    pub used_bytes: u64,
    /// 下载失败时的原因。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// 哪些能力要用它。
    pub apps: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 空的可选字段不写进 JSON；读的时候缺了也不报错。
    #[test]
    fn empty_optional_fields_are_left_out_and_missed_on_read() {
        let failed = CommandResult::fail(ErrorCode::BadInput, "缺输入".into(), 12, Vec::new());
        let text = serde_json::to_string(&failed).unwrap();
        assert!(!text.contains("missing_packs"), "{text}");
        let back: CommandResult = serde_json::from_str(&text).unwrap();
        assert_eq!(back, failed);

        let ok = CommandResult::ok("ocr", "文字".into(), Vec::new(), 5);
        let text = serde_json::to_string(&ok).unwrap();
        for absent in ["\"code\"", "\"error\"", "missing_packs"] {
            assert!(!text.contains(absent), "{text}");
        }
        let back: CommandResult = serde_json::from_str(&text).unwrap();
        assert_eq!(back, ok);
        assert_eq!(back.code, None);
    }

    #[test]
    fn success_round_trips() {
        let result = CommandResult::ok(
            "tts",
            String::new(),
            vec![FileInfo {
                kind: FileKind::Audio,
                path: PathBuf::from("out.wav"),
                label: "音频 · 1.5 秒".into(),
                seconds: Some(1.5),
                width: None,
                height: None,
            }],
            900,
        );
        let back: CommandResult = serde_json::from_str(&serde_json::to_string(&result).unwrap()).unwrap();
        assert_eq!(back, result);
        assert_eq!(back.code, None);
    }
}
