//! 把应用注册表里的应用包装成模型可调用的工具：每个应用一个，名字是 `app_<id>`。
//!
//! 工具的参数说明直接取自应用的元数据（参数表单和界面用的是同一份），所以界面里能调的
//! 选项模型也都能调。执行不在本进程里做：每个工具都去调命令行程序 `miaocr-cli`，
//! 和任何别的 agent 走同一条路径、同一套参数，再把结果读回来。输入靠路径或屏幕区域给出；
//! 产出的图片、音频是文件，作为「产物」交给界面画成卡片，模型只拿到一句说明。

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use agent::{Artifact, ArtifactKind, Tool, ToolOutput};
use apps::{App, AppMeta, InputKind, ParamDef, Params};
use miaocr_cli::args::{Global, InputArg, Invocation};
use miaocr_cli::client;
use miaocr_cli::protocol::{CommandResult, ErrorCode, FileKind};
use serde_json::{json, Value};

/// 当前会话的 id，交给命令行程序的 `--session`：这一轮对话里工具产出的文件名以它开头。
/// 界面在开始一个会话、新开对话时调用 [`set_session`]。
static SESSION: Mutex<Option<String>> = Mutex::new(None);

/// 设置当前会话的 id；`None` 表示不在会话里（新开对话还没发第一句）。
pub fn set_session(id: Option<String>) {
    *SESSION.lock().unwrap_or_else(|e| e.into_inner()) = id;
}

fn session() -> Option<String> {
    SESSION
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// 文字结果最多回给模型这么多字，免得一次识别把上下文撑爆。
pub const MAX_TEXT_CHARS: usize = 4000;

/// 这个应用能不能当成一次性的工具来跑：要持续听麦克风的（实时字幕）不行。
pub fn is_tool_app(app: &dyn App) -> bool {
    app.meta().one_shot()
}

/// 中止正在跑的应用工具：结束它的命令行子进程。界面在用户点「停止」、新开对话时调用。
pub fn abort_app_tool() {
    client::abort_running();
}

/// 工具的结果是不是「被用户停掉了」：被中止的调用以这一句结束（外面套着 `error:`）。
/// 界面据此把工具行标成「已停止」，而不是「失败」。
pub fn was_cancelled(text: &str) -> bool {
    text.trim() == format!("error: {}", client::CANCELLED)
}

/// 工具名：`app_` 加上应用 id，连字符换成下划线（部分接口不接受连字符）。
pub fn tool_name(app_id: &str) -> String {
    format!("app_{}", app_id.replace('-', "_"))
}

/// 应用产出里给模型看的一句话：它该期待什么。
fn output_hint(meta: &AppMeta) -> &'static str {
    use apps::OutputKind::*;
    match meta.output_kinds {
        [Text] => "返回识别或分析出来的文字。",
        [Image] => "生成一张图片：界面会直接把它展示给用户，你只要说明做了什么，回复里不要贴文件路径。",
        [Audio] => "生成一段语音：界面会直接放给用户听，你只要说明做了什么，回复里不要贴文件路径。",
        _ => "返回文字，外加生成的图片 / 音频（界面会直接展示给用户，回复里不要贴文件路径）。",
    }
}

/// 回给模型的文字结果：太长就截断并说明原长度。
pub fn clamp_text(text: &str) -> String {
    let text = text.trim();
    if text.is_empty() {
        return "（没有内容）".to_string();
    }
    let count = text.chars().count();
    if count <= MAX_TEXT_CHARS {
        return text.to_string();
    }
    let mut head: String = text.chars().take(MAX_TEXT_CHARS).collect();
    head.push_str(&format!("…（内容太长，已截断，共 {count} 字）"));
    head
}

/// 把命令行的结果变成回给模型的文字和给界面的产物。
fn describe(result: CommandResult) -> ToolOutput {
    if !result.ok {
        // 缺模型：对话里要引导用户去界面上下载，而不是让模型去跑命令
        let text = match result.code {
            Some(ErrorCode::MissingPacks) => format!(
                "这个工具需要的模型还没下载（{}），请提醒用户先到喵Agent的「模型管理」里下载",
                result.missing_packs.join("、")
            ),
            _ => result.error,
        };
        return ToolOutput::error(text);
    }
    let mut parts = Vec::new();
    if !result.text.trim().is_empty() {
        parts.push(clamp_text(&result.text));
    }
    let mut artifacts = Vec::new();
    for file in &result.files {
        // 路径还是告诉模型：它可能想拿这个文件当下一个工具的输入
        parts.push(format!(
            "{}：{}。它已经直接展示给用户了，回复里不要贴路径。",
            file.label,
            file.path.display()
        ));
        artifacts.push(Artifact {
            kind: match file.kind {
                FileKind::Image => ArtifactKind::Image,
                FileKind::Audio => ArtifactKind::Audio,
                FileKind::Video => ArtifactKind::Video,
                FileKind::File => ArtifactKind::File,
            },
            path: file.path.clone(),
            label: file.label.clone(),
            width: file.width,
            height: file.height,
            seconds: file.seconds,
        });
    }
    if parts.is_empty() {
        parts.push("（没有内容）".to_string());
    }
    ToolOutput {
        text: parts.join("\n\n"),
        artifacts,
    }
}

/// `region` 参数：[x, y, 宽, 高]。
fn parse_region(value: &Value) -> Result<InputArg, String> {
    let region = value
        .as_array()
        .ok_or("region 必须是 [x, y, 宽, 高] 四个整数")?
        .iter()
        .map(|value| value.as_i64().ok_or("region 里只能放整数"))
        .collect::<Result<Vec<_>, _>>()?;
    if region.len() != 4 {
        return Err("region 必须是 [x, y, 宽, 高] 四个整数".to_string());
    }
    let (x, y, w, h) = (region[0], region[1], region[2], region[3]);
    if w <= 0 || h <= 0 {
        return Err("region 的宽和高必须大于 0".to_string());
    }
    Ok(InputArg::Region {
        x: x as i32,
        y: y as i32,
        w: w as u32,
        h: h as u32,
    })
}

/// 按参数拼出给命令行的输入。先在本地查一遍（文件在不在、区域合不合法）：模型马上能得到
/// 反馈，也不用为此起一个进程。用掉的键从 `params` 里拿掉，剩下的才是应用自己的参数。
fn take_input(meta: &AppMeta, params: &mut Params) -> Result<InputArg, String> {
    let accepts = |kind| meta.input_kinds.contains(&kind);
    let take = |params: &mut Params, key: &str| params.remove(key).filter(|value| !value.is_null());
    let file = |value: Option<Value>, key: &str, what: &str| -> Result<PathBuf, String> {
        let message = || format!("{key} 必须是{what}文件路径字符串");
        let path = value.and_then(|value| value.as_str().map(str::to_string)).ok_or_else(message)?;
        if !Path::new(&path).is_file() {
            return Err(format!("打不开{what} {path}：文件不存在"));
        }
        Ok(PathBuf::from(path))
    };
    if accepts(InputKind::Image) || accepts(InputKind::ScreenRegion) {
        if let Some(value) = take(params, "image_path") {
            return Ok(InputArg::Image(file(Some(value), "image_path", "图片")?));
        }
        if let Some(value) = take(params, "region") {
            return Ok(parse_region(&value)?);
        }
        if accepts(InputKind::Image) {
            return Err("需要 image_path（图片文件路径）或 region（屏幕区域）".to_string());
        }
    }
    if accepts(InputKind::Text) {
        if let Some(value) = take(params, "text") {
            let text = value.as_str().ok_or("text 必须是字符串")?;
            if text.trim().is_empty() {
                return Err("text 不能是空的".to_string());
            }
            return Ok(InputArg::Text(text.to_string()));
        }
        if !accepts(InputKind::Audio) && !accepts(InputKind::Image) {
            return Err("需要 text（要处理的文字）".to_string());
        }
    }
    if accepts(InputKind::Audio) {
        if let Some(value) = take(params, "audio_path") {
            return Ok(InputArg::Audio(file(Some(value), "audio_path", "音频")?));
        }
    }
    Err(format!("{}：缺少输入参数", meta.name))
}

/// 把一个应用包装成工具。
pub struct AppToolAdapter {
    app: &'static dyn App,
    name: String,
    description: String,
    parameters: Value,
}

impl AppToolAdapter {
    pub fn new(app: &'static dyn App) -> Self {
        let meta = app.meta();
        let mut schema = meta.params.to_json_schema();
        let mut required = Vec::new();
        if let Some(props) = schema["properties"].as_object_mut() {
            let accepts = |kind| meta.input_kinds.contains(&kind);
            if accepts(InputKind::Image) || accepts(InputKind::ScreenRegion) {
                props.insert(
                    "image_path".into(),
                    json!({
                        "type": "string",
                        "description": "本地图片文件的路径。先用 screenshot 工具截图，或者让用户提供文件，把路径填进来。"
                    }),
                );
                props.insert(
                    "region".into(),
                    json!({
                        "type": "array",
                        "items": { "type": "integer" },
                        "minItems": 4,
                        "maxItems": 4,
                        "description": "屏幕区域 [x, y, 宽, 高]（物理像素）。给了就现截这块屏幕当图片。"
                    }),
                );
            }
            if accepts(InputKind::Text) {
                props.insert(
                    "text".into(),
                    json!({ "type": "string", "description": "要处理的文字。" }),
                );
            }
            if accepts(InputKind::Audio) {
                props.insert(
                    "audio_path".into(),
                    json!({
                        "type": "string",
                        "description": "音频文件的路径（wav / mp3 / flac / ogg / m4a）。"
                    }),
                );
                required.push("audio_path");
            }
        }
        if !required.is_empty() {
            schema["required"] = json!(required);
        }
        Self {
            app,
            name: tool_name(meta.id),
            description: format!("{}：{}。{}", meta.name, meta.description, output_hint(meta)),
            parameters: schema,
        }
    }

    /// 按模型的参数拼出要交给命令行的那次调用。只在本进程里整理参数，不启动任何东西。
    fn invocation(&self, args: Value) -> Result<Invocation, String> {
        let meta = self.app.meta();
        let mut params: Params = serde_json::from_value(args).unwrap_or_default();
        // 下拉的取值模型可能照着说明写成「取值（显示名）」，只留取值
        for def in &meta.params.defs {
            if let ParamDef::Select { key, .. } = def {
                if let Some(value) = params.get_mut(key) {
                    if let Some(text) = value.as_str() {
                        let bare = apps::clean_select(text).to_string();
                        if bare != text {
                            *value = Value::String(bare);
                        }
                    }
                }
            }
        }
        let input = take_input(meta, &mut params)?;
        // 只往下传应用自己认识的参数；没给的由命令行那头补默认值
        let params = meta
            .params
            .defs
            .iter()
            .filter_map(|def| {
                params
                    .get(def.key())
                    .map(|value| (def.key().to_string(), value.clone()))
            })
            .collect();
        Ok(Invocation {
            app: meta.id.to_string(),
            input,
            params,
            out: None,
        })
    }
}

impl Tool for AppToolAdapter {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        self.parameters.clone()
    }

    fn run(&self, args: Value) -> Result<String, String> {
        self.run_output(args).map(|output| output.text)
    }

    fn run_output(&self, args: Value) -> Result<ToolOutput, String> {
        let meta = self.app.meta();
        let invocation = self.invocation(args)?;
        // 缺模型在这里就拦下：不用起一个进程再听它说一遍
        let missing = apps::missing_packs_for(self.app, &meta.params.normalize(&invocation.params));
        if !missing.is_empty() {
            return Err(format!(
                "这个工具需要的模型还没下载（{}），请提醒用户先到喵Agent的「模型管理」里下载",
                missing.join("、")
            ));
        }
        // 产出由命令行程序放进数据目录下当天的 output 子目录，文件名以会话 id 开头
        let global = Global {
            json: true,
            session: session(),
            ..Global::default()
        };
        let result = client::run(&invocation, &global)?;
        Ok(describe(result))
    }
}

/// 把注册表里所有能一次性跑完的应用登记成工具。
pub fn register_app_tools(registry: &mut agent::ToolRegistry) {
    for app in apps::all().iter() {
        if is_tool_app(app.as_ref()) {
            registry.register(std::sync::Arc::new(AppToolAdapter::new(app.as_ref())));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adapter(id: &str) -> AppToolAdapter {
        AppToolAdapter::new(apps::get(id).expect("应用应已登记"))
    }

    fn temp_image() -> PathBuf {
        let path = std::env::temp_dir().join(format!("miaocr-tool-test-{}.png", std::process::id()));
        image::DynamicImage::new_rgb8(4, 4).save(&path).expect("写测试图片");
        path
    }

    #[test]
    fn tool_names_follow_app_ids() {
        assert_eq!(tool_name("matting"), "app_matting");
        assert_eq!(tool_name("snap-translate"), "app_snap_translate");
    }

    /// 参数说明里既有应用自己的选项，也有输入（图片路径 / 区域、文字、音频路径）。
    #[test]
    fn schema_merges_app_params_and_input() {
        let matting = adapter("matting");
        assert_eq!(matting.name(), "app_matting");
        let props = &matting.parameters()["properties"];
        assert!(props["model"]["enum"].is_array(), "去背景的模型选项");
        assert_eq!(props["image_path"]["type"], "string");
        assert_eq!(props["region"]["type"], "array");
        assert!(matting.description().contains("图片去背景"));
        assert!(matting.description().contains("不要贴文件路径"), "说明里要让模型知道图片会直接展示");

        let asr = adapter("asr");
        let schema = asr.parameters();
        assert_eq!(schema["properties"]["audio_path"]["type"], "string");
        assert_eq!(schema["required"][0], "audio_path");
        assert!(schema["properties"].get("image_path").is_none());

        let tts = adapter("tts");
        assert_eq!(tts.parameters()["properties"]["text"]["type"], "string");
        assert!(tts.parameters()["properties"]["voice"]["enum"].is_array());
    }

    #[test]
    fn select_values_lose_the_display_name() {
        assert_eq!(apps::clean_select("isnet（通用，推荐）"), "isnet");
        assert_eq!(apps::clean_select(" transparent "), "transparent");
    }

    #[test]
    fn text_results_are_trimmed_or_truncated() {
        assert_eq!(clamp_text("  "), "（没有内容）");
        assert_eq!(clamp_text(" hello "), "hello");
        let long = "字".repeat(MAX_TEXT_CHARS + 10);
        let cut = clamp_text(&long);
        assert!(cut.ends_with("共 4010 字）"));
        // 截断提示本身很短（「…（内容太长，已截断，共 4010 字）」是 20 个字）
        assert!(cut.chars().count() <= MAX_TEXT_CHARS + 20);
    }

    #[test]
    fn every_runnable_app_has_a_tool_and_mic_apps_do_not() {
        let mut reg = agent::ToolRegistry::new();
        register_app_tools(&mut reg);
        for app in apps::all() {
            assert_eq!(
                reg.get(&tool_name(app.meta().id)).is_some(),
                is_tool_app(app.as_ref()),
                "{} 的工具登记不对",
                app.meta().id
            );
        }
    }

    #[test]
    fn missing_input_is_reported() {
        let err = adapter("matting").run(json!({ "model": "isnet（通用，推荐）" })).unwrap_err();
        assert!(err.contains("image_path"), "{err}");
    }

    #[test]
    fn bad_region_is_reported() {
        let err = adapter("ocr").run(json!({ "region": [1, 2, 0, 5] })).unwrap_err();
        assert!(err.contains("大于 0"), "{err}");
        let err = adapter("ocr").run(json!({ "region": [1, 2, 3] })).unwrap_err();
        assert!(err.contains("四个整数"), "{err}");
    }

    /// 输入和参数的整理在本地做：文件要真的在，下拉取值去掉显示名，没定义的键不往下传。
    #[test]
    fn invocations_are_built_from_validated_inputs() {
        let image = temp_image();
        let call = adapter("matting")
            .invocation(json!({ "image_path": image, "model": "isnet（通用，推荐）", "nonsense": 1 }))
            .unwrap();
        assert_eq!(call.app, "matting");
        assert_eq!(call.input, InputArg::Image(image.clone()));
        assert_eq!(call.params, serde_json::from_value(json!({ "model": "isnet" })).unwrap());
        assert_eq!(call.out, None);

        let call = adapter("ocr").invocation(json!({ "region": [10, 20, 300, 200] })).unwrap();
        assert_eq!(call.input, InputArg::Region { x: 10, y: 20, w: 300, h: 200 });
        assert!(call.params.is_empty());

        let missing = adapter("matting").invocation(json!({ "image_path": "Z:/没有/这个.png" })).unwrap_err();
        assert!(missing.contains("文件不存在"), "{missing}");
        let empty = adapter("tts").invocation(json!({ "text": "  " })).unwrap_err();
        assert!(empty.contains("不能是空"), "{empty}");
        let _ = std::fs::remove_file(image);
    }

    #[test]
    fn cli_results_become_text_and_artifacts() {
        let ok = CommandResult::ok(
            "tts",
            String::new(),
            vec![miaocr_cli::protocol::FileInfo {
                kind: FileKind::Audio,
                path: PathBuf::from("out.wav"),
                label: "音频 · 1.5 秒".into(),
                seconds: Some(1.5),
                width: None,
                height: None,
            }],
            900,
        );
        let output = describe(ok);
        assert!(!output.is_error());
        assert!(output.text.contains("out.wav"), "路径还是要给模型");
        assert!(output.text.contains("不要贴路径"));
        assert_eq!(output.artifacts.len(), 1);
        assert_eq!(output.artifacts[0].kind, ArtifactKind::Audio);
        assert_eq!(output.artifacts[0].path, PathBuf::from("out.wav"));

        // 什么都没有的结果也不给模型一个空字符串
        let empty = describe(CommandResult::ok("ocr", "  ".into(), Vec::new(), 1));
        assert_eq!(empty.text, "（没有内容）");

        // 缺模型：让模型去提醒用户，不是让它自己跑命令
        let failed = describe(CommandResult::fail(
            ErrorCode::MissingPacks,
            "模型包还没下载：x。先运行 miaocr-cli models download x".into(),
            5,
            vec!["x".into()],
        ));
        assert!(failed.is_error());
        assert!(failed.text.contains("模型管理"), "{}", failed.text);
        assert!(!failed.text.contains("miaocr-cli models"), "{}", failed.text);
        let other = describe(CommandResult::fail(ErrorCode::ModelError, "模型出错了".into(), 5, Vec::new()));
        assert!(other.text.contains("模型出错了"));
    }
}
