//! 表格识别应用：还原图片里表格的行列结构，并读出每个单元格的文字。

use std::sync::OnceLock;

use anyhow::Result;
use vision::models::table;

use crate::io::{CancelToken, ImagePayload, Input, Output, Progress};
use crate::{
    fail, param_str, App, AppMeta, Category, Executor, InputKind, OutputKind, ParamDef,
    ParamSchema, Params,
};

pub struct TableApp;

impl App for TableApp {
    fn meta(&self) -> &AppMeta {
        static META: OnceLock<AppMeta> = OnceLock::new();
        META.get_or_init(|| AppMeta {
            id: "table",
            name: "表格识别",
            category: Category::Vision,
            icon: "table",
            description: "还原图片中表格的行列与合并方式，读出每个单元格的内容",
            input_kinds: &[InputKind::Image, InputKind::ScreenRegion],
            output_kinds: &[OutputKind::Text],
            packs: &["table-slanet", "ocr-ppocrv6"],
            params: ParamSchema {
                defs: vec![ParamDef::Select {
                    key: "format".into(),
                    label: "输出格式".into(),
                    options: vec![
                        ("tsv".into(), "制表符分隔（Excel）".into()),
                        ("markdown".into(), "Markdown".into()),
                        ("html".into(), "HTML".into()),
                    ],
                    default: "tsv".into(),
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
        let ImagePayload { image, .. } = input.into_image()?;
        let result = table::recognize(
            &image,
            &|fraction, message| progress.report(fraction, message),
            &|| cancel.is_cancelled(),
        )
        .map_err(|e| fail(e, cancel))?;

        progress.report(1.0, "完成");
        Ok(Output::Text(format_table(
            &result,
            param_str(params, "format", "tsv"),
        )))
    }
}

/// 按选定的格式输出表格；不认识的格式按制表符分隔处理。
pub(crate) fn format_table(table: &table::Table, format: &str) -> String {
    match format {
        "html" => table.html(),
        "markdown" => table.markdown(),
        _ => table.tsv(),
    }
}
