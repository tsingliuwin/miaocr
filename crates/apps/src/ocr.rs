//! 文字识别应用：把现有 OCR 引擎包装成统一的应用接口。
//!
//! 界面上的引擎选择、安装、实时选区轮询仍在界面层处理；这里只负责
//! 「给一张图片，返回文字」，供首页速跑和 Agent 工具调用。

use std::sync::OnceLock;

use anyhow::Result;
use vision::BackendType;

use crate::io::{CancelToken, ImagePayload, Input, Output, Progress};
use crate::{
    param_str, App, AppMeta, Category, Executor, InputKind, OutputKind, ParamDef, ParamSchema,
    Params,
};

pub struct OcrApp;

impl App for OcrApp {
    fn meta(&self) -> &AppMeta {
        static META: OnceLock<AppMeta> = OnceLock::new();
        META.get_or_init(|| AppMeta {
            id: "ocr",
            name: "文字识别",
            category: Category::Vision,
            icon: "scan-text",
            description: "识别图片或截图中的文字，支持中英文混排",
            input_kinds: &[InputKind::Image, InputKind::ScreenRegion],
            output_kinds: &[OutputKind::Text],
            packs: &["ocr-ppocrv6"],
            params: ParamSchema {
                defs: vec![ParamDef::Select {
                    key: "engine".into(),
                    label: "识别引擎".into(),
                    options: vec![
                        ("auto".into(), "自动".into()),
                        ("ppocrv6".into(), "PP-OCRv6（高精度）".into()),
                        ("ppocrv5".into(), "PP-OCRv5（快速）".into()),
                    ],
                    default: "auto".into(),
                }],
            },
            executor: Executor::OcrWorker,
        })
    }

    fn run(
        &self,
        input: Input,
        params: &Params,
        progress: &dyn Progress,
        _cancel: &CancelToken,
    ) -> Result<Output> {
        let ImagePayload { image, .. } = input.into_image()?;
        progress.report(0.1, "识别中");
        let backend = match param_str(params, "engine", "auto") {
            "ppocrv6" => BackendType::OarOcr,
            "ppocrv5" => BackendType::OcrRs,
            _ => vision::best_local_backend(),
        };
        let text = vision::ocr_image(&image, backend)?;
        progress.report(1.0, "完成");
        Ok(Output::Text(text))
    }
}
