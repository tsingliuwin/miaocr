//! 截图翻译朗读：截图或图片 → 文字识别 → 大模型翻译 → 语音合成。
//!
//! 三步各自是一个独立的函数，页面按步骤调用、逐步显示中间结果；
//! [`App::run`] 把它们串起来，给首页速跑和 Agent 工具用。
//! 翻译要用大模型的接口，配置由界面在启动和改设置之后用 [`set_llm_config`] 写进来。

use std::sync::{LazyLock, OnceLock, RwLock};

use anyhow::{anyhow, bail, Result};
use audio::Pcm;
use image::DynamicImage;
use llm::{ChatMessage, ChatRequest, LlmClient, OpenAiCompatibleClient};

use crate::io::{AudioPayload, CancelToken, ImagePayload, Input, Output, Progress};
use crate::{
    fail, param_bool, param_str, App, AppMeta, Category, Executor, FnProgress, InputKind,
    OutputKind, ParamDef, ParamSchema, Params,
};

pub const TRANSLATE_PACKS: &[&str] = &["ocr-ppocrv6", "tts-kokoro"];

/// 一次最多朗读这么多字：语音合成比说话慢，整篇长文读完要等很久。
pub const MAX_SPEAK_CHARS: usize = 400;

/// 翻译的目标语言。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Language {
    /// 参数取值。
    pub code: &'static str,
    /// 界面上显示的名字。
    pub name: &'static str,
    /// 这种语言现在的语音合成能不能读。
    pub speakable: bool,
}

pub const LANGUAGES: &[Language] = &[
    Language { code: "zh", name: "中文", speakable: true },
    Language { code: "en", name: "英语", speakable: true },
    Language { code: "ja", name: "日语", speakable: true },
    Language { code: "ko", name: "韩语", speakable: false },
    Language { code: "fr", name: "法语", speakable: false },
    Language { code: "de", name: "德语", speakable: false },
    Language { code: "es", name: "西班牙语", speakable: false },
    Language { code: "ru", name: "俄语", speakable: false },
];

/// 按取值找语言；不认识的回落到第一种。
pub fn language(code: &str) -> &'static Language {
    LANGUAGES.iter().find(|l| l.code == code).unwrap_or(&LANGUAGES[0])
}

fn language_options() -> Vec<(String, String)> {
    LANGUAGES.iter().map(|l| (l.code.to_string(), l.name.to_string())).collect()
}

/// 给大模型的翻译要求。`{语言}` 会换成目标语言的名字。
pub const TRANSLATE_PROMPT: &str = "你是一名专业翻译。把用户给出的文字翻译成{语言}。\
    只输出译文：不要解释，不要加引号或「译文：」之类的前缀，保留原文的段落和换行，\
    代码、网址、专有名词保持原样。如果文字已经是目标语言，原样返回。";

pub fn translate_prompt(target: &Language) -> String {
    TRANSLATE_PROMPT.replace("{语言}", target.name)
}

/// 大模型接口配置。
#[derive(Debug, Clone, Default)]
pub struct LlmConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
}

static LLM: LazyLock<RwLock<LlmConfig>> =
    LazyLock::new(|| RwLock::new(LlmConfig::default()));

/// 写入大模型接口配置（界面在启动时和保存设置之后调用）。
pub fn set_llm_config(config: LlmConfig) {
    *LLM.write().unwrap_or_else(|e| e.into_inner()) = config;
}

/// 当前的大模型接口配置。
pub fn llm_config() -> LlmConfig {
    LLM.read().unwrap_or_else(|e| e.into_inner()).clone()
}

/// 接口地址以 `mock://` 开头表示不联网的模拟接口。
pub fn is_mock_endpoint(base_url: &str) -> bool {
    base_url.trim().starts_with("mock://")
}

// ── 三个步骤 ───────────────────────────────────────────────────────────────

/// 第一步：识别图片里的文字。
pub fn recognize(image: &DynamicImage, cancel: &CancelToken) -> Result<String> {
    let text = vision::ocr_image(image, vision::best_local_backend()).map_err(|e| fail(e, cancel))?;
    if text.trim().is_empty() {
        bail!("这张图里没有识别到文字，换一张试试");
    }
    Ok(text)
}

/// 第二步：把文字翻译成目标语言。
pub fn translate(text: &str, target: &Language, cancel: &CancelToken) -> Result<String> {
    let config = llm_config();
    // 接口地址以 mock:// 开头：不联网的模拟接口，不需要 API Key，
    // 原文前面加一行说明（调试界面用）
    let mock = is_mock_endpoint(&config.base_url);
    if config.api_key.trim().is_empty() && !mock {
        bail!("翻译要用大模型，还没有配置接口：请到「设置 → 问 AI」里填好 API Key");
    }
    if cancel.is_cancelled() {
        return Err(crate::cancelled());
    }
    if mock {
        return Ok(format!("（模拟译文）\n{}", text.trim()));
    }
    let client = OpenAiCompatibleClient::new(config.base_url, config.api_key);
    let request = ChatRequest {
        model: config.model,
        messages: vec![
            ChatMessage::new("system", translate_prompt(target)),
            ChatMessage::new("user", text.trim()),
        ],
        tools: Vec::new(),
    };
    let response = client.chat(&request).map_err(|e| anyhow!("翻译失败：{e}"))?;
    if cancel.is_cancelled() {
        return Err(crate::cancelled());
    }
    let translation = response.content.trim().to_string();
    if translation.is_empty() {
        bail!("模型没有返回译文，再试一次");
    }
    Ok(translation)
}

/// 第三步：把译文读出来。声音按语音合成应用的「音色」「语速」参数取。
pub fn speak(
    text: &str,
    params: &Params,
    progress: &(dyn Fn(f32, &str) + Sync),
    cancel: &CancelToken,
) -> Result<Pcm> {
    let app = crate::get("tts").expect("应登记语音合成应用");
    let mut tts_params = Params::new();
    for key in ["voice", "speed"] {
        if let Some(value) = params.get(key) {
            tts_params.insert(key.to_string(), value.clone());
        }
    }
    let tts_params = app.meta().params.normalize(&tts_params);
    let output = app.run(
        Input::Text(text.to_string()),
        &tts_params,
        &FnProgress(progress),
        cancel,
    )?;
    match output {
        Output::Audio(payload) => Ok(Pcm {
            sample_rate: payload.sample_rate,
            samples: payload.samples,
        }),
        _ => unreachable!("语音合成应用只会返回音频"),
    }
}

/// 只朗读开头这么多字；超出时在后面加省略号，让听众知道没读完。
pub fn clamp_for_speech(text: &str) -> std::borrow::Cow<'_, str> {
    if text.chars().count() <= MAX_SPEAK_CHARS {
        return text.into();
    }
    let mut head: String = text.chars().take(MAX_SPEAK_CHARS).collect();
    head.push_str("……");
    head.into()
}

// ── 应用 ───────────────────────────────────────────────────────────────────

pub struct TranslateApp;

impl App for TranslateApp {
    fn meta(&self) -> &AppMeta {
        static META: OnceLock<AppMeta> = OnceLock::new();
        META.get_or_init(|| AppMeta {
            id: "snap-translate",
            name: "截图翻译朗读",
            category: Category::Composite,
            icon: "languages",
            description: "截图或选一张图片：先识别文字，再用大模型翻译成目标语言并朗读出来",
            input_kinds: &[InputKind::Image, InputKind::ScreenRegion],
            output_kinds: &[OutputKind::Text, OutputKind::Audio],
            packs: TRANSLATE_PACKS,
            params: ParamSchema {
                defs: vec![
                    ParamDef::Select {
                        key: "target".into(),
                        label: "翻译成".into(),
                        options: language_options(),
                        default: LANGUAGES[0].code.to_string(),
                    },
                    ParamDef::Switch {
                        key: "speak".into(),
                        label: "朗读译文".into(),
                        default: true,
                    },
                    ParamDef::Select {
                        key: "voice".into(),
                        label: "音色".into(),
                        options: crate::tts::voice_options(),
                        default: audio::tts::DEFAULT_VOICE.to_string(),
                    },
                    ParamDef::Slider {
                        key: "speed".into(),
                        label: "语速".into(),
                        min: 0.5,
                        max: 2.0,
                        step: 0.1,
                        default: 1.0,
                    },
                ],
            },
            executor: Executor::Pool,
        })
    }

    /// 不朗读、或者目标语言读不了的时候，语音合成的模型包用不上。
    fn required_packs(&self, params: &Params) -> Vec<&'static str> {
        let speakable =
            param_bool(params, "speak", true) && language(param_str(params, "target", "zh")).speakable;
        if speakable {
            TRANSLATE_PACKS.to_vec()
        } else {
            vec![TRANSLATE_PACKS[0]]
        }
    }

    fn run(
        &self,
        input: Input,
        params: &Params,
        progress: &dyn Progress,
        cancel: &CancelToken,
    ) -> Result<Output> {
        let ImagePayload { image, .. } = input.into_image()?;
        let target = language(param_str(params, "target", "zh"));

        progress.report(0.02, "正在识别文字");
        let source = recognize(&image, cancel)?;
        progress.report(0.2, "正在翻译");
        let translation = translate(&source, target, cancel)?;
        let audio = if param_bool(params, "speak", true) && target.speakable {
            progress.report(0.45, "正在合成语音");
            let pcm = speak(&clamp_for_speech(&translation), params, &|f, m| progress.report(0.45 + 0.55 * f, m), cancel)?;
            Some(AudioPayload {
                sample_rate: pcm.sample_rate,
                samples: pcm.samples,
                source: "截图翻译朗读".into(),
            })
        } else {
            None
        };
        progress.report(1.0, "完成");
        Ok(Output::Composite { text: translation, image: None, audio })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::param_f32;

    /// 不配置大模型时，翻译给出的是「去设置」的提示，而不是去发请求。
    #[test]
    fn translate_without_api_key_points_to_settings() {
        set_llm_config(LlmConfig::default());
        let err = translate("hello", language("zh"), &CancelToken::new()).unwrap_err();
        assert!(err.to_string().contains("API Key"), "{err}");
    }

    #[test]
    fn cancel_stops_before_calling_the_model() {
        set_llm_config(LlmConfig {
            api_key: "k".into(),
            base_url: "http://127.0.0.1:9".into(),
            model: "m".into(),
        });
        let cancel = CancelToken::new();
        cancel.cancel();
        let err = translate("hello", language("en"), &cancel).unwrap_err();
        assert!(crate::is_cancelled(&err));
        set_llm_config(LlmConfig::default());
    }

    /// 模拟接口不需要 API Key，也不联网：原文前面加一行说明。
    #[test]
    fn mock_endpoint_echoes_the_text() {
        set_llm_config(LlmConfig {
            base_url: "mock://env".into(),
            ..LlmConfig::default()
        });
        let text = translate("hello", language("zh"), &CancelToken::new()).unwrap();
        assert_eq!(text, "（模拟译文）\nhello");
        set_llm_config(LlmConfig::default());
    }

    #[test]
    fn prompt_names_the_target_language() {
        let prompt = translate_prompt(language("ja"));
        assert!(prompt.contains("翻译成日语"));
        assert!(!prompt.contains("{语言}"));
        // 不认识的取值回落到第一种
        assert_eq!(language("nope").code, LANGUAGES[0].code);
        assert!(language("fr").speakable == false);
    }

    /// 要不要语音合成的模型包，取决于是否朗读、目标语言读不读得了。
    #[test]
    fn tts_pack_is_only_required_when_speaking() {
        let app = TranslateApp;
        let params = app.meta().params.normalize(&serde_json::from_value(serde_json::json!({
            "target": "zh", "speak": true
        })).unwrap());
        assert_eq!(app.required_packs(&params), vec!["ocr-ppocrv6", "tts-kokoro"]);
        for value in [
            serde_json::json!({ "target": "zh", "speak": false }),
            serde_json::json!({ "target": "fr", "speak": true }),
        ] {
            let params = app.meta().params.normalize(&serde_json::from_value(value).unwrap());
            assert_eq!(app.required_packs(&params), vec!["ocr-ppocrv6"]);
        }
    }

    #[test]
    fn long_text_is_cut_for_speech() {
        assert_eq!(clamp_for_speech("短句"), "短句");
        let long: String = "字".repeat(MAX_SPEAK_CHARS + 50);
        let cut = clamp_for_speech(&long);
        assert!(cut.ends_with("……"));
        assert_eq!(cut.chars().count(), MAX_SPEAK_CHARS + 2);
    }

    #[test]
    fn voice_and_speed_defaults_are_read() {
        let app = TranslateApp;
        let params = app.meta().params.defaults();
        assert_eq!(param_f32(&params, "speed", 0.0), 1.0);
        assert_eq!(param_str(&params, "target", ""), "zh");
        assert!(param_bool(&params, "speak", false));
    }
}
