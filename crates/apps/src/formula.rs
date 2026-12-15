//! 公式识别应用：把公式图片转成 LaTeX。

use std::sync::OnceLock;

use anyhow::Result;
use vision::models::formula;

use crate::io::{CancelToken, ImagePayload, Input, Output, Progress};
use crate::{fail, App, AppMeta, Category, Executor, InputKind, OutputKind, ParamSchema};

pub struct FormulaApp;

impl App for FormulaApp {
    fn meta(&self) -> &AppMeta {
        static META: OnceLock<AppMeta> = OnceLock::new();
        META.get_or_init(|| AppMeta {
            id: "formula",
            name: "公式识别",
            category: Category::Vision,
            icon: "sigma",
            description: "把公式图片转成 LaTeX，印刷与手写公式都可以；截图后直接粘贴即可",
            input_kinds: &[InputKind::Image, InputKind::ScreenRegion],
            output_kinds: &[OutputKind::Text],
            packs: &["formula-texteller"],
            params: ParamSchema::empty(),
            executor: Executor::Pool,
        })
    }

    fn run(
        &self,
        input: Input,
        _params: &crate::Params,
        progress: &dyn Progress,
        cancel: &CancelToken,
    ) -> Result<Output> {
        let ImagePayload { image, .. } = input.into_image()?;
        let latex = formula::recognize(
            &image,
            &|fraction, message| progress.report(fraction, message),
            &|| cancel.is_cancelled(),
        )
        .map_err(|e| fail(e, cancel))?;

        progress.report(1.0, "完成");
        Ok(Output::Text(latex))
    }
}
