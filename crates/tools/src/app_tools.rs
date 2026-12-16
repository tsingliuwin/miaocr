//! 把应用注册表里的应用包装成模型可调用的工具：每个应用一个，名字是 `app_<id>`。
//!
//! 工具的参数说明直接取自应用的元数据（参数表单和应用界面用的是同一份），
//! 所以界面里能调的选项模型也都能调。输入靠路径或屏幕区域给出，输出里的图片和
//! 音频写成文件、把路径告诉模型。

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use agent::Tool;
use apps::{App, CancelToken, Input, InputKind, NoProgress, Output, ParamDef};
use serde_json::{json, Value};

/// 工具产出的图片、音频写到这里。界面在启动和改设置之后调用 [`set_output_dir`]。
static OUTPUT_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

/// 设置工具产出的保存目录。
pub fn set_output_dir(dir: PathBuf) {
    *OUTPUT_DIR.lock().unwrap_or_else(|e| e.into_inner()) = Some(dir);
}

fn output_dir() -> PathBuf {
    OUTPUT_DIR
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_else(|| std::env::temp_dir().join("miaocr-outputs"))
}

/// 文字结果最多回给模型这么多字，免得一次识别把上下文撑爆。
pub const MAX_TEXT_CHARS: usize = 4000;

/// 这个应用能不能当成一次性的工具来跑：要持续听麦克风的（实时字幕）不行。
pub fn is_tool_app(app: &dyn App) -> bool {
    !app.meta().input_kinds.contains(&InputKind::Microphone)
}

/// 工具名：`app_` 加上应用 id，连字符换成下划线（部分接口不接受连字符）。
pub fn tool_name(app_id: &str) -> String {
    format!("app_{}", app_id.replace('-', "_"))
}

/// 应用产出里给模型看的一句话：它该期待什么。
fn output_hint(app: &dyn App) -> &'static str {
    use apps::OutputKind::*;
    match app.meta().output_kinds {
        [Text] => "返回识别或分析出来的文字。",
        [Image] => "生成一张图片，返回保存后的文件路径。",
        [Audio] => "生成一段音频（WAV），返回保存后的文件路径。",
        _ => "返回文字，以及生成的图片 / 音频的文件路径。",
    }
}

/// 下拉参数模型可能照着说明写成「取值（显示名）」，只留取值。
pub fn clean_select(value: &str) -> &str {
    match value.find('（') {
        Some(at) => value[..at].trim(),
        None => value.trim(),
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

/// 下一个输出文件：`<应用>-<时间戳>.<扩展名>`。目录不存在就建。
fn next_output_file(app_id: &str, extension: &str) -> Result<PathBuf, String> {
    let dir = output_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建输出目录失败 {}：{e}", dir.display()))?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?;
    Ok(dir.join(format!(
        "{app_id}-{}-{}.{}",
        now.as_secs(),
        now.subsec_millis(),
        extension
    )))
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
            description: format!("{}：{}。{}", meta.name, meta.description, output_hint(app)),
            parameters: schema,
        }
    }

    /// 按参数拼出应用的输入；用掉的键从 `params` 里拿掉，剩下的才是应用自己的参数。
    fn build_input(&self, params: &mut apps::Params) -> Result<Input, String> {
        let meta = self.app.meta();
        let accepts = |kind| meta.input_kinds.contains(&kind);
        let take = |params: &mut apps::Params, key: &str| params.remove(key).filter(|v| !v.is_null());

        if accepts(InputKind::Image) || accepts(InputKind::ScreenRegion) {
            if let Some(value) = take(params, "image_path") {
                let path = value
                    .as_str()
                    .ok_or("image_path 必须是文件路径字符串")?;
                let image = image::open(path)
                    .map_err(|e| format!("打不开图片 {path}：{e}"))?;
                return Ok(Input::from_image(image, path));
            }
            if let Some(value) = take(params, "region") {
                let region: Vec<i64> = value
                    .as_array()
                    .ok_or("region 必须是 [x, y, 宽, 高] 四个整数")?
                    .iter()
                    .map(|v| v.as_i64().ok_or("region 里只能放整数"))
                    .collect::<Result<_, _>>()?;
                if region.len() != 4 {
                    return Err("region 必须是 [x, y, 宽, 高] 四个整数".to_string());
                }
                let (x, y) = (region[0] as i32, region[1] as i32);
                let (w, h) = (region[2] as u32, region[3] as u32);
                if w == 0 || h == 0 {
                    return Err("region 的宽和高必须大于 0".to_string());
                }
                let image = vision::capture_region(x, y, w, h).map_err(|e| format!("截屏失败：{e}"))?;
                return Ok(Input::from_image(image, format!("屏幕选区 {x},{y} {w}×{h}")));
            }
            if accepts(InputKind::Image) {
                return Err("需要 image_path（图片文件路径）或 region（屏幕区域）".to_string());
            }
        }
        if accepts(InputKind::Text) {
            if let Some(value) = take(params, "text") {
                return Ok(Input::Text(
                    value.as_str().ok_or("text 必须是字符串")?.to_string(),
                ));
            }
            if !accepts(InputKind::Audio) && !accepts(InputKind::Image) {
                return Err("需要 text（要处理的文字）".to_string());
            }
        }
        if accepts(InputKind::Audio) {
            if let Some(value) = take(params, "audio_path") {
                let path = value
                    .as_str()
                    .ok_or("audio_path 必须是音频文件路径字符串")?;
                let pcm = audio::decode::decode_file(std::path::Path::new(path), &audio::cancel_token())
                    .map_err(|e| format!("读取音频 {path} 失败：{e}"))?;
                let sample_rate = pcm.sample_rate;
                return Ok(Input::Audio(apps::AudioPayload {
                    samples: pcm.samples,
                    sample_rate,
                    source: path.to_string(),
                }));
            }
        }
        Err(format!("{}：缺少输入参数", meta.name))
    }

    /// 把产出变成回给模型的文字：文字直接给，图片和音频存成文件。
    fn describe(&self, output: Output) -> Result<String, String> {
        let save_image = |image: &image::DynamicImage| -> Result<String, String> {
            let path = next_output_file(self.app.meta().id, "png")?;
            image.save(&path).map_err(|e| format!("保存图片失败 {}：{e}", path.display()))?;
            Ok(format!(
                "已生成图片：{}（{}×{}）",
                path.display(),
                image.width(),
                image.height()
            ))
        };
        let save_audio = |audio: &apps::AudioPayload| -> Result<String, String> {
            let path = next_output_file(self.app.meta().id, "wav")?;
            let pcm = audio::Pcm {
                sample_rate: audio.sample_rate,
                samples: audio.samples.clone(),
            };
            audio::wav::write(&path, &pcm).map_err(|e| format!("保存音频失败 {}：{e}", path.display()))?;
            Ok(format!(
                "已生成音频：{}（{:.1} 秒）",
                path.display(),
                pcm.duration()
            ))
        };
        match output {
            Output::Text(text) => Ok(clamp_text(&text)),
            Output::Image(payload) => save_image(&payload.image),
            Output::Audio(payload) => save_audio(&payload),
            Output::Composite { text, image, audio } => {
                let mut parts = Vec::new();
                if !text.trim().is_empty() {
                    parts.push(clamp_text(&text));
                }
                if let Some(payload) = image {
                    parts.push(save_image(&payload.image)?);
                }
                if let Some(payload) = audio {
                    parts.push(save_audio(&payload)?);
                }
                Ok(parts.join("\n\n"))
            }
        }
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
        let meta = self.app.meta();
        let mut params: apps::Params = serde_json::from_value(args).unwrap_or_default();
        for def in &meta.params.defs {
            if let ParamDef::Select { key, .. } = def {
                if let Some(value) = params.get_mut(key) {
                    if let Some(text) = value.as_str() {
                        *value = Value::String(clean_select(text).to_string());
                    }
                }
            }
        }
        let input = self.build_input(&mut params)?;
        let params = meta.params.normalize(&params);
        let missing = apps::missing_packs_for(self.app, &params);
        if !missing.is_empty() {
            return Err(format!(
                "这个工具需要的模型还没下载（{}），请先在「模型管理」里下载",
                missing.join("、")
            ));
        }
        let output = self
            .app
            .run(input, &params, &NoProgress, &CancelToken::new())
            .map_err(|e| e.to_string())?;
        self.describe(output)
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
        assert_eq!(clean_select("isnet（通用，推荐）"), "isnet");
        assert_eq!(clean_select(" transparent "), "transparent");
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
}
