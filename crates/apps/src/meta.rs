//! 应用元数据。界面（侧栏、工作台、参数表单）和 Agent 工具的 schema
//! 都从这里生成，所以新增一个应用只需要在这里描述清楚它能做什么。

use serde_json::Value;

pub type AppId = &'static str;

/// 应用类别，决定它出现在侧栏的哪一组。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Category {
    Vision,
    Audio,
    Composite,
}

impl Category {
    pub fn label(self) -> &'static str {
        match self {
            Self::Vision => "视觉",
            Self::Audio => "音频",
            Self::Composite => "组合应用",
        }
    }
}

/// 应用能接受的输入类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InputKind {
    Image,
    ScreenRegion,
    Audio,
    Text,
    /// 麦克风的实时声音流。只有实时字幕用它；这种应用不能被当成一次性的工具来跑。
    Microphone,
}

impl InputKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Image => "图片",
            Self::ScreenRegion => "屏幕选区",
            Self::Audio => "音频",
            Self::Text => "文本",
            Self::Microphone => "麦克风",
        }
    }
}

/// 应用产出的结果类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OutputKind {
    Text,
    Image,
    Audio,
}

impl OutputKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Text => "文本",
            Self::Image => "图片",
            Self::Audio => "音频",
        }
    }
}

/// 应用应该跑在哪种线程上。依赖线程局部缓存的引擎（现有 OCR 引擎）必须固定
/// 跑在同一条线程上，否则每次调用都要重新加载模型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Executor {
    /// 通用线程池：无状态或使用全局会话缓存的模型。
    Pool,
    /// 常驻 OCR 线程：vision 的引擎缓存是 thread_local 的。
    OcrWorker,
}

/// 一个参数的定义。界面按它自动生成控件，Agent 按它生成工具 schema。
#[derive(Debug, Clone)]
pub enum ParamDef {
    /// 下拉选择：`options` 是（取值，显示名）列表。
    Select {
        key: String,
        label: String,
        options: Vec<(String, String)>,
        default: String,
    },
    Slider {
        key: String,
        label: String,
        min: f32,
        max: f32,
        step: f32,
        default: f32,
    },
    Switch {
        key: String,
        label: String,
        default: bool,
    },
    Text {
        key: String,
        label: String,
        default: String,
        placeholder: String,
    },
}

impl ParamDef {
    pub fn key(&self) -> &str {
        match self {
            ParamDef::Select { key, .. }
            | ParamDef::Slider { key, .. }
            | ParamDef::Switch { key, .. }
            | ParamDef::Text { key, .. } => key,
        }
    }

    pub fn label(&self) -> &str {
        match self {
            ParamDef::Select { label, .. }
            | ParamDef::Slider { label, .. }
            | ParamDef::Switch { label, .. }
            | ParamDef::Text { label, .. } => label,
        }
    }

    pub fn default_value(&self) -> Value {
        match self {
            ParamDef::Select { default, .. } | ParamDef::Text { default, .. } => {
                Value::String(default.clone())
            }
            ParamDef::Slider { default, .. } => Value::from(*default),
            ParamDef::Switch { default, .. } => Value::Bool(*default),
        }
    }
}

/// 一组参数定义。
#[derive(Debug, Clone, Default)]
pub struct ParamSchema {
    pub defs: Vec<ParamDef>,
}

impl ParamSchema {
    pub const fn empty() -> Self {
        Self { defs: Vec::new() }
    }

    /// 全部参数取默认值时的一组取值。
    pub fn defaults(&self) -> Params {
        self.defs
            .iter()
            .map(|d| (d.key().to_string(), d.default_value()))
            .collect()
    }

    /// 补齐缺失的参数并丢弃未知参数，保证 `run` 拿到的取值总是完整的。
    pub fn normalize(&self, params: &Params) -> Params {
        self.defs
            .iter()
            .map(|d| {
                let value = params
                    .get(d.key())
                    .cloned()
                    .filter(|v| !v.is_null())
                    .unwrap_or_else(|| d.default_value());
                (d.key().to_string(), value)
            })
            .collect()
    }

    /// 生成 OpenAI function calling 用的 JSON Schema 片段。
    pub fn to_json_schema(&self) -> Value {
        let properties: serde_json::Map<String, Value> = self
            .defs
            .iter()
            .map(|d| {
                let mut prop = serde_json::Map::new();
                prop.insert("description".into(), Value::String(d.label().to_string()));
                match d {
                    ParamDef::Select {
                        options, default, ..
                    } => {
                        prop.insert("type".into(), Value::String("string".into()));
                        prop.insert(
                            "enum".into(),
                            Value::Array(
                                options
                                    .iter()
                                    .map(|(value, label)| {
                                        Value::String(format!("{value}（{label}）"))
                                    })
                                    .collect(),
                            ),
                        );
                        prop.insert(
                            "default".into(),
                            Value::String(format!("{default}（默认）")),
                        );
                    }
                    ParamDef::Slider {
                        min,
                        max,
                        step,
                        default,
                        ..
                    } => {
                        prop.insert("type".into(), Value::String("number".into()));
                        prop.insert("minimum".into(), Value::from(*min));
                        prop.insert("maximum".into(), Value::from(*max));
                        if *step > 0.0 {
                            prop.insert("multipleOf".into(), Value::from(*step));
                        }
                        prop.insert("default".into(), Value::from(*default));
                    }
                    ParamDef::Switch { default, .. } => {
                        prop.insert("type".into(), Value::String("boolean".into()));
                        prop.insert("default".into(), Value::Bool(*default));
                    }
                    ParamDef::Text { default, .. } => {
                        prop.insert("type".into(), Value::String("string".into()));
                        if !default.is_empty() {
                            prop.insert("default".into(), Value::String(default.clone()));
                        }
                    }
                }
                (d.key().to_string(), Value::Object(prop))
            })
            .collect();
        serde_json::json!({
            "type": "object",
            "properties": properties,
        })
    }
}

/// 应用的静态描述。
#[derive(Debug, Clone)]
pub struct AppMeta {
    pub id: AppId,
    pub name: &'static str,
    pub category: Category,
    /// 图标名，由界面映射成具体的图标资源。
    pub icon: &'static str,
    pub description: &'static str,
    pub input_kinds: &'static [InputKind],
    pub output_kinds: &'static [OutputKind],
    /// 依赖的模型包（modelhub 里的 id）。全部就绪应用才可用。
    pub packs: &'static [&'static str],
    pub params: ParamSchema,
    pub executor: Executor,
}

impl AppMeta {
    pub fn accepts(&self, kind: InputKind) -> bool {
        self.input_kinds.contains(&kind)
    }

    /// 能不能当成一次性的调用来跑：要持续听麦克风的（实时字幕）不行。
    /// 命令行的子命令和问 AI 的 `app_<id>` 工具都按它筛。
    pub fn one_shot(&self) -> bool {
        !self.input_kinds.contains(&InputKind::Microphone)
    }
}

/// 下拉参数的取值可能带着显示名（「取值（显示名）」：工具说明和 `--help` 里是这么写的），只留取值。
pub fn clean_select(value: &str) -> &str {
    match value.find('（') {
        Some(at) => value[..at].trim(),
        None => value.trim(),
    }
}

/// 一次运行的参数取值。
pub type Params = serde_json::Map<String, Value>;

/// 取字符串参数；缺失或类型不符时返回默认值。
pub fn param_str<'a>(params: &'a Params, key: &str, default: &'a str) -> &'a str {
    params.get(key).and_then(Value::as_str).unwrap_or(default)
}

/// 取数值参数；缺失或类型不符时返回默认值。
pub fn param_f32(params: &Params, key: &str, default: f32) -> f32 {
    params
        .get(key)
        .and_then(Value::as_f64)
        .map(|v| v as f32)
        .unwrap_or(default)
}

/// 取布尔参数；缺失或类型不符时返回默认值。
pub fn param_bool(params: &Params, key: &str, default: bool) -> bool {
    params.get(key).and_then(Value::as_bool).unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample() -> ParamSchema {
        ParamSchema {
            defs: vec![
                ParamDef::Select {
                    key: "engine".into(),
                    label: "引擎".into(),
                    options: vec![("a".into(), "甲".into()), ("b".into(), "乙".into())],
                    default: "a".into(),
                },
                ParamDef::Slider {
                    key: "scale".into(),
                    label: "倍数".into(),
                    min: 1.0,
                    max: 4.0,
                    step: 1.0,
                    default: 2.0,
                },
                ParamDef::Switch {
                    key: "fast".into(),
                    label: "快速模式".into(),
                    default: false,
                },
            ],
        }
    }

    #[test]
    fn normalize_fills_missing_and_drops_unknown() {
        let schema = sample();
        let params: Params =
            serde_json::from_value(json!({"engine": "b", "unknown": 1, "fast": null})).unwrap();
        let out = schema.normalize(&params);
        assert_eq!(out["engine"], json!("b"));
        assert_eq!(out["scale"], json!(2.0));
        assert_eq!(out["fast"], json!(false));
        assert!(out.get("unknown").is_none());
    }

    #[test]
    fn json_schema_describes_every_param() {
        let schema = sample();
        let schema = schema.to_json_schema();
        assert_eq!(schema["type"], json!("object"));
        assert_eq!(schema["properties"]["engine"]["enum"][0], json!("a（甲）"));
        assert_eq!(schema["properties"]["scale"]["minimum"], json!(1.0));
        assert_eq!(schema["properties"]["fast"]["type"], json!("boolean"));
    }

    #[test]
    fn select_values_lose_the_display_name() {
        assert_eq!(clean_select("isnet（通用，推荐）"), "isnet");
        assert_eq!(clean_select(" transparent "), "transparent");
    }

    #[test]
    fn param_readers_fall_back_to_defaults() {
        let params: Params = serde_json::from_value(json!({"n": 3, "s": "x", "b": true})).unwrap();
        assert_eq!(param_str(&params, "s", "d"), "x");
        assert_eq!(param_str(&params, "missing", "d"), "d");
        assert_eq!(param_str(&params, "n", "d"), "d");
        assert_eq!(param_f32(&params, "n", 0.0), 3.0);
        assert_eq!(param_f32(&params, "s", 1.5), 1.5);
        assert!(param_bool(&params, "b", false));
        assert!(!param_bool(&params, "s", false));
    }
}
