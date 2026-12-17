//! 语音合成应用：把文字读出来。

use std::sync::OnceLock;

use anyhow::Result;
use audio::Pcm;

use crate::io::{CancelToken, Input, Output, Progress};
use crate::{
    fail, param_f32, param_str, App, AppMeta, Category, Executor, InputKind, OutputKind, ParamDef,
    ParamSchema,
};

pub const TTS_PACKS: &[&str] = &["tts-kokoro"];

/// 默认音色的名字。「音色」参数的取值就是音色名（`zf_001` 这样），界面上、命令行上、
/// 模型填的都是同一个名字。
pub fn default_voice() -> String {
    voice_name(audio::tts::DEFAULT_VOICE)
}

/// 音色名 → 模型里的说话人编号。早先的取值是编号本身，照旧认。
pub fn voice_sid(value: &str) -> Option<i32> {
    let value = value.trim();
    audio::voices()
        .iter()
        .find(|voice| voice.name == value)
        .map(|voice| voice.sid)
        .or_else(|| value.parse::<i32>().ok())
}

/// 说话人编号 → 音色名；表里没有的就原样给出编号。
pub fn voice_name(sid: i32) -> String {
    audio::voices()
        .iter()
        .find(|voice| voice.sid == sid)
        .map(|voice| voice.name.to_string())
        .unwrap_or_else(|| sid.to_string())
}

/// 把一次合成需要的参数从应用参数里取出来。
pub fn options_from(params: &crate::Params) -> audio::SynthesizeOptions {
    audio::SynthesizeOptions {
        sid: voice_sid(param_str(params, "voice", "")).unwrap_or(audio::tts::DEFAULT_VOICE),
        speed: param_f32(params, "speed", 1.0),
        ..audio::SynthesizeOptions::default()
    }
}

/// 「音色」参数的下拉选项：音色名 + 界面上显示的名字。
pub fn voice_options() -> Vec<(String, String)> {
    audio::voices()
        .iter()
        .map(|voice| (voice.name.to_string(), voice.label()))
        .collect()
}

pub struct TtsApp;

impl App for TtsApp {
    fn meta(&self) -> &AppMeta {
        static META: OnceLock<AppMeta> = OnceLock::new();
        META.get_or_init(|| AppMeta {
            id: "tts",
            name: "语音合成",
            category: Category::Audio,
            icon: "audio-lines",
            description: "把文字读出来，中英日音色可选，能调语速，结果可以保存成 WAV",
            input_kinds: &[InputKind::Text],
            output_kinds: &[OutputKind::Audio],
            packs: TTS_PACKS,
            params: ParamSchema {
                defs: vec![
                    ParamDef::Select {
                        key: "voice".into(),
                        label: "音色".into(),
                        options: voice_options(),
                        default: default_voice(),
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

    fn run(
        &self,
        input: Input,
        params: &crate::Params,
        progress: &dyn Progress,
        cancel: &CancelToken,
    ) -> Result<Output> {
        let text = input.into_text()?;
        let opts = options_from(params);
        let Pcm {
            sample_rate,
            samples,
        } = audio::synthesize(
            &text,
            &opts,
            &|fraction, message| progress.report(fraction, message),
            &cancel.flag(),
        )
        .map_err(|e| fail(e, cancel))?;

        progress.report(1.0, "完成");
        Ok(Output::Audio(crate::AudioPayload {
            samples,
            sample_rate,
            source: "语音合成".into(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 音色参数写音色名；早先的编号写法照旧认；没给就是默认音色。
    #[test]
    fn voice_param_takes_names_and_old_numbers() {
        let named = options_from(&serde_json::from_value(serde_json::json!({ "voice": "zm_009" })).unwrap());
        assert_eq!(named.sid, 58);
        let numbered = options_from(&serde_json::from_value(serde_json::json!({ "voice": "3" })).unwrap());
        assert_eq!(numbered.sid, audio::tts::DEFAULT_VOICE);
        assert_eq!(options_from(&crate::Params::new()).sid, audio::tts::DEFAULT_VOICE);
        assert_eq!(default_voice(), "zf_001");
        // 下拉里的取值都是音色名，默认值也是其中之一
        let options = voice_options();
        assert!(options.iter().any(|(value, _)| value == &default_voice()));
        assert!(options.iter().all(|(value, _)| voice_sid(value).is_some()));
    }
}
