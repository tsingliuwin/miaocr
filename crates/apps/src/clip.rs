//! 图片分类应用：用中文 CLIP 判断图片与哪些名称最匹配，不需要事先训练。

use std::sync::OnceLock;

use anyhow::Result;
use vision::models::clip::{self, Prediction};

use crate::io::{CancelToken, ImagePayload, Input, Output, Progress};
use crate::{
    fail, param_str, App, AppMeta, Category, Executor, InputKind, OutputKind, ParamDef,
    ParamSchema, Params,
};

pub struct ClassifyApp;

impl App for ClassifyApp {
    fn meta(&self) -> &AppMeta {
        static META: OnceLock<AppMeta> = OnceLock::new();
        META.get_or_init(|| AppMeta {
            id: "classify",
            name: "图片分类",
            category: Category::Vision,
            icon: "sparkles",
            description: "判断图片最像哪些名称（中英文都可以），用于给图片归类",
            input_kinds: &[InputKind::Image, InputKind::ScreenRegion],
            output_kinds: &[OutputKind::Text],
            packs: &["clip-zh"],
            params: ParamSchema {
                defs: vec![ParamDef::Text {
                    key: "labels".into(),
                    label: "候选名称（用逗号分隔）".into(),
                    default: String::new(),
                    placeholder: "留空则使用内置类别。写成描述性的名称更准确，例如：一张猫的照片, 一张风景照片".into(),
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
        let labels = parse_labels(param_str(params, "labels", ""));
        let result = clip::classify(
            &image,
            &labels,
            &|fraction, message| progress.report(fraction, message),
            &|| cancel.is_cancelled(),
        )
        .map_err(|e| fail(e, cancel))?;

        progress.report(1.0, "完成");
        Ok(Output::Text(format_predictions(&result)))
    }
}

/// 把逗号分隔的名称拆开，去掉空白与空项；英文逗号、中文逗号、顿号都可以。
pub(crate) fn parse_labels(text: &str) -> Vec<String> {
    text.split([',', '，', '、'])
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

/// 每个名称一行，前面是百分比，按匹配程度从高到低排列。
pub(crate) fn format_predictions(result: &[Prediction]) -> String {
    if result.is_empty() {
        return "没有可比较的名称".to_string();
    }
    result
        .iter()
        .map(|p| format!("{:5.1}%  {}", p.score * 100.0, p.label))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_are_split_on_any_comma() {
        assert_eq!(
            parse_labels("猫, 狗，兔子、 Hamster"),
            ["猫", "狗", "兔子", "Hamster"]
        );
        assert!(parse_labels("  ,, ").is_empty());
        assert!(parse_labels("").is_empty());
    }

    #[test]
    fn predictions_are_formatted_with_percentages() {
        let result = vec![
            Prediction {
                label: "猫".into(),
                score: 0.6234,
            },
            Prediction {
                label: "狗".into(),
                score: 0.1,
            },
        ];
        let text = format_predictions(&result);
        let lines: Vec<&str> = text.lines().collect();
        assert!(
            lines[0].contains("62.3%") && lines[0].contains("猫"),
            "{text}"
        );
        assert!(
            lines[1].contains("10.0%") && lines[1].contains("狗"),
            "{text}"
        );
        assert_eq!(format_predictions(&[]), "没有可比较的名称");
    }
}
