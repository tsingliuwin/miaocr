//! 图片打标应用：识别图片里的人物特征、服饰、场景与风格，输出标签。

use std::sync::OnceLock;

use anyhow::Result;
use vision::models::tagging::{self, Tag};

use crate::io::{CancelToken, ImagePayload, Input, Output, Progress};
use crate::{
    fail, param_f32, App, AppMeta, Category, Executor, InputKind, OutputKind, ParamDef,
    ParamSchema, Params,
};

pub struct TaggingApp;

impl App for TaggingApp {
    fn meta(&self) -> &AppMeta {
        static META: OnceLock<AppMeta> = OnceLock::new();
        META.get_or_init(|| AppMeta {
            id: "tagging",
            name: "图片打标",
            category: Category::Vision,
            icon: "tags",
            description: "识别图片中的人物特征、服饰、场景与风格，输出标签（面向动漫插画）",
            input_kinds: &[InputKind::Image, InputKind::ScreenRegion],
            output_kinds: &[OutputKind::Text],
            packs: &["tagging-wd14"],
            params: ParamSchema {
                defs: vec![ParamDef::Slider {
                    key: "threshold".into(),
                    label: "阈值（%）".into(),
                    min: 5.0,
                    max: 95.0,
                    step: 5.0,
                    default: 35.0,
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
        // 参数按百分比取值（5..95）。
        let threshold = param_f32(params, "threshold", 35.0) / 100.0;
        let tags = tagging::tag_image(
            &image,
            threshold,
            &|fraction, message| progress.report(fraction, message),
            &|| cancel.is_cancelled(),
        )
        .map_err(|e| fail(e, cancel))?;

        progress.report(1.0, "完成");
        Ok(Output::Text(format_tags(&tags, threshold)))
    }
}

/// 把打标结果排成便于阅读和复制的几行文字。
pub(crate) fn format_tags(tags: &tagging::Tags, threshold: f32) -> String {
    let names = |list: &[Tag]| {
        list.iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut lines = Vec::new();
    if !tags.ratings.is_empty() {
        let ratings: Vec<String> = tags
            .ratings
            .iter()
            .map(|t| format!("{} {:.1}%", t.name, t.score * 100.0))
            .collect();
        lines.push(format!("分级：{}", ratings.join(" · ")));
    }
    if !tags.characters.is_empty() {
        lines.push(format!("角色：{}", names(&tags.characters)));
    }
    if tags.general.is_empty() {
        lines.push(format!(
            "没有置信度达到 {:.0}% 的标签，可以调低阈值再试",
            threshold * 100.0
        ));
    } else {
        lines.push(format!("标签：{}", names(&tags.general)));
        lines.push(format!(
            "共 {} 个标签（阈值 {:.0}%）",
            tags.general.len(),
            threshold * 100.0
        ));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_lists_each_group_in_order() {
        let tag = |name: &str, score: f32| Tag {
            name: name.into(),
            score,
        };
        let tags = tagging::Tags {
            ratings: vec![tag("general", 0.99), tag("sensitive", 0.01)],
            characters: vec![tag("some_character", 0.8)],
            general: vec![tag("1girl", 0.9), tag("solo", 0.6)],
        };
        let text = format_tags(&tags, 0.35);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "分级：general 99.0% · sensitive 1.0%");
        assert_eq!(lines[1], "角色：some_character");
        assert_eq!(lines[2], "标签：1girl, solo");
        assert_eq!(lines[3], "共 2 个标签（阈值 35%）");
    }

    #[test]
    fn empty_result_tells_how_to_adjust() {
        let text = format_tags(&tagging::Tags::default(), 0.35);
        assert!(text.contains("调低阈值"), "{text}");
        assert!(
            !text.contains("分级："),
            "没有分级信息时不应输出空行: {text}"
        );
    }
}
