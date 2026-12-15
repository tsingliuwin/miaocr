//! 图片打标：WD14 Tagger，在动漫插图上训练的多标签分类器。
//!
//! 输入 `1×448×448×3`（BGR 通道顺序，数值 0..255），输出 10861 个置信度，顺序与模型包里的 `selected_tags.csv` 一致：
//! 前 4 个是分级（general / sensitive / questionable / explicit），其余是通用标签和角色。

use std::sync::OnceLock;

use anyhow::{anyhow, Context, Result};
use image::imageops::FilterType;
use image::DynamicImage;

use super::{CancelFn, ProgressFn};

/// 标签文件的一行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagName {
    pub name: String,
    pub kind: TagKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagKind {
    Rating,
    General,
    Character,
    Artist,
}

/// `selected_tags.csv` 的内容，顺序与模型输出一致。
#[derive(Debug, Clone, Default)]
pub struct TagList {
    pub tags: Vec<TagName>,
}

impl TagList {
    /// 解析 `tag_id,name,category,count` 格式的标签文件。
    pub fn parse(text: &str) -> Result<Self> {
        let mut tags = Vec::new();
        for (index, line) in text.lines().enumerate() {
            let line = line.trim_end_matches('\r');
            if line.is_empty() {
                continue;
            }
            let mut columns = line.split(',');
            let tag_id = columns.next().unwrap_or_default();
            let name = columns.next().unwrap_or_default().trim();
            let category = columns.next().unwrap_or_default().trim();
            // 第一行是表头。
            if index == 0 && tag_id == "tag_id" {
                continue;
            }
            if name.is_empty() {
                return Err(anyhow!("标签文件第 {} 行没有标签名", index + 1));
            }
            let kind = match category {
                "9" => TagKind::Rating,
                "0" => TagKind::General,
                "4" | "3" => TagKind::Character,
                "1" => TagKind::Artist,
                other => {
                    return Err(anyhow!(
                        "标签文件第 {} 行的类别无法识别: {other}",
                        index + 1
                    ))
                }
            };
            tags.push(TagName {
                name: name.to_string(),
                kind,
            });
        }
        if tags.is_empty() {
            return Err(anyhow!("标签文件是空的"));
        }
        Ok(Self { tags })
    }

    /// 读取模型包里的标签文件，只读一次。
    pub fn installed() -> Result<&'static Self> {
        static LIST: OnceLock<Result<TagList, String>> = OnceLock::new();
        match LIST.get_or_init(|| {
            let path = super::pack_file("tagging/selected_tags.csv");
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("读取标签文件失败: {}", path.display()))
                .and_then(|text| Self::parse(&text));
            match text {
                Ok(list) => Ok(list),
                Err(e) => Err(format!("{e:#}")),
            }
        }) {
            Ok(list) => Ok(list),
            Err(message) => Err(anyhow!("{message}")),
        }
    }
}

/// 一个标签及其置信度。
#[derive(Debug, Clone, PartialEq)]
pub struct Tag {
    pub name: String,
    pub score: f32,
}

/// 打标结果，按类别分组，各自按置信度从高到低排列。
#[derive(Debug, Clone, Default)]
pub struct Tags {
    /// 四个分级标签总是全部返回。
    pub ratings: Vec<Tag>,
    /// 置信度不低于阈值的通用标签。
    pub general: Vec<Tag>,
    /// 置信度不低于阈值的角色标签。
    pub characters: Vec<Tag>,
}

impl Tags {
    /// 最高的那个分级标签。
    pub fn rating(&self) -> Option<&Tag> {
        self.ratings.first()
    }
}

/// 给图片打标签。`threshold` 是通用标签和角色标签的置信度下限。
pub fn tag_image(
    img: &DynamicImage,
    threshold: f32,
    progress: ProgressFn<'_>,
    cancel: CancelFn<'_>,
) -> Result<Tags> {
    super::check_cancel(cancel)?;
    let list = TagList::installed()?;
    progress(0.1, "缩放图片…");
    let pixels = infer::resize_rgb(img, SIZE, SIZE, FilterType::Triangle);

    progress(0.2, "模型推理中…");
    let mut session = infer::SessionCache::global()
        .load(&super::pack_file("tagging/wd14_convnext_v3.onnx"))
        .context("加载打标模型失败")?;
    let data = input(&pixels);
    let (_, scores) = infer::guarded(move || {
        infer::run(
            &mut session,
            "input",
            vec![1, SIZE as i64, SIZE as i64, 3],
            data,
            0,
        )
    })??;

    progress(0.9, "整理标签…");
    let tags = collect(list, &scores, threshold)?;
    progress(1.0, "完成");
    Ok(tags)
}

/// RGB 字节（HWC）转成模型输入：BGR 通道顺序、数值范围 0..255，形状 `1×448×448×3`。
/// 这两点是用纯色图片在模型上实测确定的：按 RGB 输入时红蓝会颠倒，
/// 除以 255 之后输入时所有图片都会被判成黑色背景。
fn input(pixels: &[u8]) -> Vec<f32> {
    let mut data = Vec::with_capacity(pixels.len());
    for px in pixels.chunks_exact(3) {
        data.push(px[2] as f32);
        data.push(px[1] as f32);
        data.push(px[0] as f32);
    }
    data
}

/// 模型的输入边长。
const SIZE: u32 = 448;

/// 把模型输出按类别整理。
fn collect(list: &TagList, scores: &[f32], threshold: f32) -> Result<Tags> {
    if scores.len() != list.tags.len() {
        return Err(anyhow!(
            "打标模型输出了 {} 个分数，标签文件却有 {} 个标签，两者不匹配",
            scores.len(),
            list.tags.len()
        ));
    }
    let mut tags = Tags::default();
    let mut general = Vec::new();
    let mut characters = Vec::new();
    for (tag, &score) in list.tags.iter().zip(scores) {
        // 置信度异常（NaN 或越界）时按 0 处理。
        let score = if score.is_finite() {
            score.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let entry = Tag {
            name: tag.name.clone(),
            score,
        };
        match tag.kind {
            TagKind::Rating => tags.ratings.push(entry),
            TagKind::General => general.push(entry),
            TagKind::Character => characters.push(entry),
            TagKind::Artist => {}
        }
    }
    let keep = |list: &mut Vec<Tag>, min: f32| {
        list.retain(|t| t.score >= min);
        list.sort_by(|a, b| b.score.total_cmp(&a.score));
    };
    keep(&mut tags.ratings, 0.0);
    keep(&mut general, threshold);
    keep(&mut characters, threshold);
    tags.general = general;
    tags.characters = characters;
    Ok(tags)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::test_support;

    const SAMPLE: &str = "tag_id,name,category,count\n9999999,general,9,10\n9999998,sensitive,9,2\n47,a_cat,0,3\n48,red_background,0,4\n12,some_character,4,5\n";

    #[test]
    fn parses_tag_file_in_order() {
        let list = TagList::parse(SAMPLE).unwrap();
        let names: Vec<&str> = list.tags.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "general",
                "sensitive",
                "a_cat",
                "red_background",
                "some_character"
            ]
        );
        assert_eq!(list.tags[0].kind, TagKind::Rating);
        assert_eq!(list.tags[2].kind, TagKind::General);
        assert_eq!(list.tags[4].kind, TagKind::Character);
        // Windows 换行也能解析。
        assert_eq!(
            TagList::parse(&SAMPLE.replace('\n', "\r\n"))
                .unwrap()
                .tags
                .len(),
            5
        );
    }

    #[test]
    fn rejects_broken_tag_files() {
        assert!(TagList::parse("").is_err());
        assert!(TagList::parse("tag_id,name,category,count\n1,a,7,1\n").is_err());
        assert!(TagList::parse("tag_id,name,category,count\n1,,0,1\n").is_err());
    }

    #[test]
    fn scores_are_sorted_and_filtered_by_kind() {
        let list = TagList::parse(SAMPLE).unwrap();
        // 分数顺序与标签文件一致。
        let scores = [0.2, 0.7, 0.9, 0.4, 0.1];
        let tags = collect(&list, &scores, 0.35).unwrap();
        assert_eq!(tags.ratings[0].name, "sensitive");
        assert_eq!(tags.rating().unwrap().score, 0.7);
        let general: Vec<&str> = tags.general.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(general, ["a_cat", "red_background"], "低于阈值的不应出现");
        assert!(tags.characters.is_empty());
        // 分数个数与标签数不符时报错。
        assert!(collect(&list, &[0.1; 3], 0.35).is_err());
    }

    #[test]
    fn odd_scores_are_treated_as_zero() {
        let list = TagList::parse(SAMPLE).unwrap();
        let scores = [f32::NAN, 0.5, 2.0, -1.0, 0.9];
        let tags = collect(&list, &scores, 0.35).unwrap();
        assert_eq!(tags.ratings[0].name, "sensitive");
        assert_eq!(tags.general[0].name, "a_cat");
        assert_eq!(tags.general[0].score, 1.0, "越界的分数截到 1");
        assert_eq!(tags.general.len(), 1);
    }

    #[test]
    fn input_is_bgr_with_original_range() {
        // 一个纯红色的像素（R=255）：应输出 B=0、G=0、R=255，数值不做缩放。
        assert_eq!(input(&[255, 0, 0]), [0.0, 0.0, 255.0]);
        assert_eq!(input(&[0, 0, 255]), [255.0, 0.0, 0.0]);
        assert_eq!(input(&[51, 102, 153]), [153.0, 102.0, 51.0]);
    }

    /// 需要真实模型：用纯色图片验证输入约定（BGR、0..255）与模型一致。
    /// 用 `--nocapture` 运行可以看到识别出的标签。
    #[test]
    fn solid_colors_get_matching_tags() {
        if !test_support::enabled() {
            return;
        }
        test_support::init_runtime();
        let list = TagList::installed().unwrap();
        assert_eq!(list.tags.len(), 10861, "v3 模型应有 10861 个标签");
        let mut session = infer::SessionCache::global()
            .load(&super::super::pack_file("tagging/wd14_convnext_v3.onnx"))
            .unwrap();
        for (label, rgb, expected) in [
            ("red", [255u8, 0, 0], "red_background"),
            ("blue", [0, 0, 255], "blue_background"),
        ] {
            let mut pixels = Vec::new();
            for _ in 0..SIZE * SIZE {
                pixels.extend_from_slice(&rgb);
            }
            let tensor =
                infer::tensor_f32(vec![1, SIZE as i64, SIZE as i64, 3], input(&pixels)).unwrap();
            let (_, scores) = infer::run_f32(&mut session, "input", tensor, 0).unwrap();
            let tags = collect(&list, &scores, 0.35).unwrap();
            let names: Vec<&str> = tags.general.iter().map(|t| t.name.as_str()).collect();
            println!("{label}: {}", names.join(", "));
            assert!(
                names.iter().any(|n| *n == expected),
                "{label} 图片的标签里应有 {expected}，实际: {names:?}"
            );
        }
    }
}
