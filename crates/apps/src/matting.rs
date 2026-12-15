//! 图片去背景应用：抠出前景，背景换成透明或纯色。

use std::sync::OnceLock;

use anyhow::Result;
use image::DynamicImage;
use vision::models::matting::{self, Background, MattingModel};

use crate::io::{CancelToken, ImagePayload, Input, Output, Progress};
use crate::{
    fail, param_str, App, AppMeta, Category, Executor, InputKind, OutputKind, ParamDef,
    ParamSchema, Params,
};

pub struct MattingApp;

impl App for MattingApp {
    fn meta(&self) -> &AppMeta {
        static META: OnceLock<AppMeta> = OnceLock::new();
        META.get_or_init(|| AppMeta {
            id: "matting",
            name: "图片去背景",
            category: Category::Vision,
            icon: "eraser",
            description: "抠出图片中的主体，背景换成透明或纯色，适合人像、商品图、证件照",
            input_kinds: &[InputKind::Image, InputKind::ScreenRegion],
            output_kinds: &[OutputKind::Image],
            packs: &["matting-isnet", "matting-u2netp"],
            params: ParamSchema {
                defs: vec![
                    ParamDef::Select {
                        key: "model".into(),
                        label: "模型".into(),
                        options: vec![
                            ("isnet".into(), "IS-Net（通用，推荐）".into()),
                            ("u2netp".into(), "U²-Netp（轻量，快速）".into()),
                        ],
                        default: "isnet".into(),
                    },
                    ParamDef::Select {
                        key: "background".into(),
                        label: "背景".into(),
                        options: vec![
                            ("transparent".into(), "透明".into()),
                            ("white".into(), "白色".into()),
                            ("blue".into(), "蓝色（证件照）".into()),
                            ("red".into(), "红色（证件照）".into()),
                        ],
                        default: "transparent".into(),
                    },
                ],
            },
            executor: Executor::Pool,
        })
    }

    fn required_packs(&self, params: &Params) -> Vec<&'static str> {
        vec![self.model(params).pack()]
    }

    fn run(
        &self,
        input: Input,
        params: &Params,
        progress: &dyn Progress,
        cancel: &CancelToken,
    ) -> Result<Output> {
        let ImagePayload { image, source } = input.into_image()?;
        let model = self.model(params);
        let background = Background::from_id(param_str(params, "background", "transparent"));

        let cut = matting::remove_background(
            &image,
            model,
            &|fraction, message| progress.report(fraction, message),
            &|| cancel.is_cancelled(),
        )
        .map_err(|e| fail(e, cancel))?;
        let composed = matting::composite(&cut, background);

        progress.report(1.0, "完成");
        Ok(Output::Image(ImagePayload {
            image: DynamicImage::ImageRgba8(composed),
            source,
        }))
    }
}

impl MattingApp {
    fn model(&self, params: &Params) -> MattingModel {
        MattingModel::from_id(param_str(params, "model", "isnet")).unwrap_or(MattingModel::Isnet)
    }
}
