//! 语音识别应用：把录音或音频文件转成带时间戳的文字。

use std::sync::OnceLock;

use anyhow::Result;
use audio::Pcm;

use crate::io::{CancelToken, Input, Output, Progress};
use crate::{
    fail, param_bool, param_str, App, AppMeta, Category, Executor, InputKind, OutputKind, ParamDef,
    ParamSchema,
};

/// 模型包不含音频引擎：引擎是独立的可执行程序，开发时由构建脚本放在主程序旁边，
/// 正式版才由模型管理下载。应用层只管模型，引擎在不在由 `audio` 在调用时检查。
pub const ASR_PACKS: &[&str] = &["asr-sensevoice", "vad-silero"];

/// 把一次转写需要的参数从应用参数里取出来。页面和 `run` 共用。
pub fn options_from(params: &crate::Params) -> audio::TranscribeOptions {
    audio::TranscribeOptions {
        language: param_str(params, "language", "auto").to_string(),
        itn: param_bool(params, "itn", true),
        ..audio::TranscribeOptions::default()
    }
}

pub struct AsrApp;

impl App for AsrApp {
    fn meta(&self) -> &AppMeta {
        static META: OnceLock<AppMeta> = OnceLock::new();
        META.get_or_init(|| AppMeta {
            id: "asr",
            name: "语音识别",
            category: Category::Audio,
            icon: "mic",
            description: "把录音或音频文件转成文字，中英日韩粤自动识别，带时间戳，可导出字幕",
            input_kinds: &[InputKind::Audio],
            output_kinds: &[OutputKind::Text],
            packs: ASR_PACKS,
            params: ParamSchema {
                defs: vec![
                    ParamDef::Select {
                        key: "language".into(),
                        label: "语言".into(),
                        options: vec![
                            ("auto".into(), "自动".into()),
                            ("zh".into(), "中文".into()),
                            ("en".into(), "英语".into()),
                            ("ja".into(), "日语".into()),
                            ("ko".into(), "韩语".into()),
                            ("yue".into(), "粤语".into()),
                        ],
                        default: "auto".into(),
                    },
                    ParamDef::Switch {
                        key: "itn".into(),
                        label: "数字规整".into(),
                        default: true,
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
        let payload = input.into_audio()?;
        let pcm = Pcm {
            sample_rate: payload.sample_rate,
            samples: payload.samples,
        };
        let opts = options_from(params);
        let transcript = audio::transcribe(
            &pcm,
            &opts,
            &|fraction, message| progress.report(fraction, message),
            &cancel.flag(),
        )
        .map_err(|e| fail(e, cancel))?;

        progress.report(1.0, "完成");
        Ok(Output::Text(transcript.timestamped_text()))
    }
}
