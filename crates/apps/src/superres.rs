//! 图像超分应用：把图片放大 4 倍，同时补回细节。

use std::sync::OnceLock;

use anyhow::Result;
use vision::models::superres::{self, SuperresModel};

use crate::io::{CancelToken, ImagePayload, Input, Output, Progress};
use crate::{
    fail, param_str, App, AppMeta, Category, Executor, InputKind, OutputKind, ParamDef,
    ParamSchema, Params,
};

pub struct SuperresApp;

impl App for SuperresApp {
    fn meta(&self) -> &AppMeta {
        static META: OnceLock<AppMeta> = OnceLock::new();
        META.get_or_init(|| AppMeta {
            id: "superres",
            name: "图像超分",
            category: Category::Vision,
            icon: "expand",
            description: "把图片放大 4 倍并补回细节，适合模糊的小图、截图和插画",
            input_kinds: &[InputKind::Image, InputKind::ScreenRegion],
            output_kinds: &[OutputKind::Image],
            packs: &["superres-realesr"],
            params: ParamSchema {
                defs: vec![ParamDef::Select {
                    key: "model".into(),
                    label: "模型".into(),
                    options: vec![("general-x4".into(), "Real-ESRGAN 通用 ×4".into())],
                    default: "general-x4".into(),
                }],
            },
            executor: Executor::Pool,
        })
    }

    fn run(
        &self,
        input: Input,
        params: &Params,
        progress: &dyn Progress,
        cancel: &CancelToken,
    ) -> Result<Output> {
        let ImagePayload { image, source } = input.into_image()?;
        let model = SuperresModel::from_id(param_str(params, "model", "general-x4"))
            .unwrap_or(SuperresModel::GeneralX4);

        let upscaled = superres::upscale(
            &image,
            model,
            &|fraction, message| progress.report(fraction, message),
            &|| cancel.is_cancelled(),
        )
        .map_err(|e| fail(e, cancel))?;

        progress.report(1.0, "完成");
        Ok(Output::Image(ImagePayload {
            image: upscaled,
            source,
        }))
    }
}
