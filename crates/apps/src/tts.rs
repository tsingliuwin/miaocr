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

/// 把一次合成需要的参数从应用参数里取出来。
pub fn options_from(params: &crate::Params) -> audio::SynthesizeOptions {
    audio::SynthesizeOptions {
        sid: param_str(params, "voice", &audio::tts::DEFAULT_VOICE.to_string())
            .parse()
            .unwrap_or(audio::tts::DEFAULT_VOICE),
        speed: param_f32(params, "speed", 1.0),
        ..audio::SynthesizeOptions::default()
    }
}

/// 「音色」参数的下拉选项：音色编号 + 界面上显示的名字。
pub fn voice_options() -> Vec<(String, String)> {
    audio::voices()
        .iter()
        .map(|voice| (voice.sid.to_string(), voice.label()))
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
