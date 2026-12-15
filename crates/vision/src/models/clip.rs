//! 图片分类（零样本）：中文 CLIP。
//!
//! 给一组名称（中文或英文，例如「猫、狗、兔子」），模型判断图片最像其中的哪一个，
//! 不需要事先针对这些类别训练。文字端是 BERT 的 WordPiece 分词器，
//! 这里直接按词表文件实现，不依赖外部分词库。

use std::collections::HashMap;
use std::sync::OnceLock;

use anyhow::{anyhow, Context, Result};
use image::imageops::FilterType;
use image::DynamicImage;

use super::{CancelFn, ProgressFn};

/// 没有给出候选名称时使用的内置类别。
///
/// 名称要写成有描述性的短语：实测「抽象的彩色图形」这种写法能准确区分图片，
/// 而单独一个词（如「标志」）的区分度很差。
pub const BUILTIN_LABELS: &[&str] = &[
    "一张电脑屏幕截图",
    "一份文档",
    "一张表格",
    "一张图表",
    "一个表情包",
    "一幅动漫插画",
    "一幅卡通画",
    "一张海报",
    "一个图标",
    "一个标志",
    "一张人物照片",
    "一张美食照片",
    "一张猫的照片",
    "一张狗的照片",
    "一张野生动物的照片",
    "一张汽车照片",
    "一张建筑照片",
    "一个室内场景",
    "一处自然风景",
    "一张花朵的照片",
    "一张植物的照片",
    "一件商品的展示图",
    "一件衣服",
    "一个玩具",
    "一件电子产品",
    "一本书",
    "手写的文字",
    "印刷的文字",
    "一幅抽象的彩色图形",
];

/// 一个候选名称及其匹配程度（0..1，全部候选加起来等于 1）。
#[derive(Debug, Clone, PartialEq)]
pub struct Prediction {
    pub label: String,
    pub score: f32,
}

/// 模型的输入边长。
const SIZE: u32 = 224;
/// 文字序列的最大长度（模型训练时的上限）。
const MAX_TEXT: usize = 52;

/// 判断图片最像 `labels` 里的哪些名称，结果按匹配程度从高到低排列。
/// `labels` 为空时使用 [`BUILTIN_LABELS`]。
pub fn classify(
    img: &DynamicImage,
    labels: &[String],
    progress: ProgressFn<'_>,
    cancel: CancelFn<'_>,
) -> Result<Vec<Prediction>> {
    super::check_cancel(cancel)?;
    let labels: Vec<String> = if labels.is_empty() {
        BUILTIN_LABELS.iter().map(|s| s.to_string()).collect()
    } else {
        labels.to_vec()
    };

    progress(0.1, "准备图片与文字…");
    let rgb = infer::resize_rgb(img, SIZE, SIZE, FilterType::CatmullRom);
    let pixels = infer::rgb_to_chw_normalized(&rgb, MEAN, STD, 255.0);

    let tokenizer = Tokenizer::installed()?;
    let encoded: Vec<Vec<u32>> = labels.iter().map(|l| tokenizer.encode(l)).collect();
    // 各序列补齐到这一批里最长的长度；不固定填满上限，文字短时推理快得多。
    let max_len = encoded
        .iter()
        .map(Vec::len)
        .max()
        .unwrap_or(2)
        .clamp(2, MAX_TEXT);
    let mut ids = Vec::with_capacity(encoded.len() * max_len);
    let mut mask = Vec::with_capacity(encoded.len() * max_len);
    for seq in &encoded {
        for i in 0..max_len {
            match seq.get(i) {
                Some(id) => {
                    ids.push(*id as i64);
                    mask.push(1);
                }
                None => {
                    ids.push(tokenizer.pad as i64);
                    mask.push(0);
                }
            }
        }
    }
    let count = encoded.len() as i64;
    let image = infer::tensor_f32(vec![1, 3, SIZE as i64, SIZE as i64], pixels)?;
    let ids = infer::tensor_i64(vec![count, max_len as i64], ids)?;
    let mask = infer::tensor_i64(vec![count, max_len as i64], mask)?;

    progress(0.3, "模型比对中…");
    let mut session = infer::SessionCache::global()
        .load(&super::pack_file("clip/model_quantized.onnx"))
        .context("加载图片分类模型失败")?;
    let (_, logits) = infer::guarded(move || {
        infer::run_named(
            &mut session,
            vec![
                ("input_ids", infer::Input::I64(ids)),
                ("pixel_values", infer::Input::F32(image)),
                ("attention_mask", infer::Input::I64(mask)),
            ],
            0,
        )
    })??;

    progress(0.95, "整理结果…");
    let mut predictions = predictions_from(&labels, &logits)?;
    predictions.sort_by(|a, b| b.score.total_cmp(&a.score));
    progress(1.0, "完成");
    Ok(predictions)
}

/// 把模型输出的匹配分数（`logits_per_image`，一行）转成归一化的概率。
fn predictions_from(labels: &[String], logits: &[f32]) -> Result<Vec<Prediction>> {
    if logits.len() != labels.len() {
        return Err(anyhow!(
            "模型输出了 {} 个分数，但有 {} 个候选名称",
            logits.len(),
            labels.len()
        ));
    }
    let mut scores: Vec<f32> = logits
        .iter()
        .map(|v| if v.is_finite() { *v } else { f32::NEG_INFINITY })
        .collect();
    infer::softmax_in_place(&mut scores);
    Ok(labels
        .iter()
        .zip(scores)
        .map(|(label, score)| Prediction {
            label: label.clone(),
            score,
        })
        .collect())
}

/// CLIP 的图像归一化参数。
const MEAN: [f32; 3] = [0.48145466, 0.4578275, 0.40821073];
const STD: [f32; 3] = [0.26862954, 0.26130258, 0.27577711];

// ── 分词 ───────────────────────────────────────────────────────────────────

/// BERT WordPiece 分词器：把一段文字变成词表里的编号，首尾加上 [CLS]、[SEP]。
#[derive(Debug)]
struct Tokenizer {
    vocab: HashMap<String, u32>,
    cls: u32,
    sep: u32,
    pad: u32,
    unk: u32,
}

impl Tokenizer {
    /// 读取模型包里的词表文件，只读一次。
    fn installed() -> Result<&'static Self> {
        static TOKENIZER: OnceLock<Result<Tokenizer, String>> = OnceLock::new();
        match TOKENIZER.get_or_init(|| {
            let path = super::pack_file("clip/vocab.txt");
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("读取词表失败: {}", path.display()))
                .and_then(|text| Self::parse(&text).map_err(Into::into));
            match text {
                Ok(tokenizer) => Ok(tokenizer),
                Err(e) => Err(format!("{e:#}")),
            }
        }) {
            Ok(tokenizer) => Ok(tokenizer),
            Err(message) => Err(anyhow!("{message}")),
        }
    }

    /// 解析词表文件：每行一个词，行号就是编号。
    fn parse(text: &str) -> Result<Self> {
        let mut vocab = HashMap::new();
        for (index, line) in text.lines().enumerate() {
            let word = line.trim_end_matches('\r');
            if !word.is_empty() {
                vocab.insert(word.to_string(), index as u32);
            }
        }
        let id = |name: &str| {
            vocab
                .get(name)
                .copied()
                .ok_or_else(|| anyhow!("词表里缺少特殊符号 {name}"))
        };
        Ok(Self {
            cls: id("[CLS]")?,
            sep: id("[SEP]")?,
            pad: id("[PAD]")?,
            unk: id("[UNK]")?,
            vocab,
        })
    }

    fn encode(&self, text: &str) -> Vec<u32> {
        let mut ids = vec![self.cls];
        for word in split_words(text) {
            ids.extend(self.wordpiece(&word));
        }
        ids.push(self.sep);
        ids
    }

    /// 把一个词切成词表里最长的片段；切不开时整个词记为未知。
    fn wordpiece(&self, word: &str) -> Vec<u32> {
        let chars: Vec<char> = word.chars().collect();
        if chars.is_empty() || chars.len() > 100 {
            return vec![self.unk];
        }
        let mut out = Vec::new();
        let mut start = 0;
        while start < chars.len() {
            let mut end = chars.len();
            let mut found = None;
            while start < end {
                let piece: String = chars[start..end].iter().collect();
                let key = if start == 0 {
                    piece
                } else {
                    format!("##{piece}")
                };
                if let Some(&id) = self.vocab.get(&key) {
                    found = Some((id, end));
                    break;
                }
                end -= 1;
            }
            match found {
                Some((id, end)) => {
                    out.push(id);
                    start = end;
                }
                None => return vec![self.unk],
            }
        }
        out
    }
}

/// 文本切分：转小写，按空白分开，中文单字、标点各自成词（与 BERT 的做法一致）。
fn split_words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let flush = |current: &mut String, words: &mut Vec<String>| {
        if !current.is_empty() {
            words.push(std::mem::take(current));
        }
    };
    for ch in text.chars() {
        // 控制字符丢弃（换行等空白除外），空白统一成空格。
        if ch == '\0' || ch == '\u{FFFD}' || (ch.is_control() && !ch.is_whitespace()) {
            continue;
        }
        for lower in ch.to_lowercase() {
            if lower.is_whitespace() {
                flush(&mut current, &mut words);
            } else if is_cjk(lower) || !lower.is_alphanumeric() {
                flush(&mut current, &mut words);
                words.push(lower.to_string());
            } else {
                current.push(lower);
            }
        }
    }
    flush(&mut current, &mut words);
    words
}

/// 是否中日韩文字（每个字单独成词）。
fn is_cjk(ch: char) -> bool {
    matches!(ch as u32,
        0x4E00..=0x9FFF
            | 0x3400..=0x4DBF
            | 0x20000..=0x2A6DF
            | 0x2A700..=0x2B73F
            | 0x2B740..=0x2B81F
            | 0x2B820..=0x2CEAF
            | 0xF900..=0xFAFF
            | 0x2F800..=0x2FA1F
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::test_support;

    #[test]
    fn words_are_split_like_bert() {
        assert_eq!(split_words("Hello World"), ["hello", "world"]);
        // 中文按字切分，中英文之间的空格不影响结果。
        assert_eq!(split_words("一只 Cat"), ["一", "只", "cat"]);
        // 标点单独成词。
        assert_eq!(split_words("a,b."), ["a", ",", "b", "."]);
        assert_eq!(split_words("猫，狗"), ["猫", "，", "狗"]);
        // 控制字符被丢弃，换行当作空白。
        assert_eq!(split_words("a\u{1}b\nc"), ["ab", "c"]);
        assert!(split_words("   ").is_empty());
    }

    #[test]
    fn wordpiece_uses_longest_pieces() {
        // 行号就是编号，所以把特殊符号和单词放到各自的位置上。
        let mut lines: Vec<String> = (0..103).map(|i| format!("[unused{i}]")).collect();
        for (index, word) in [
            (0usize, "[PAD]"),
            (100, "[UNK]"),
            (101, "[CLS]"),
            (102, "[SEP]"),
            (5, "hello"),
            (6, "world"),
            (7, "##s"),
            (8, "cat"),
        ] {
            lines[index] = word.to_string();
        }
        let tokenizer = Tokenizer::parse(&lines.join("\n")).unwrap();
        assert_eq!(tokenizer.wordpiece("hello"), [5]);
        assert_eq!(tokenizer.wordpiece("cats"), [8, 7], "cat + ##s");
        assert_eq!(
            tokenizer.wordpiece("xyz"),
            [100],
            "词表里没有的词记为 [UNK]"
        );
        assert_eq!(tokenizer.wordpiece(""), [100]);
        assert_eq!(tokenizer.encode("Hello cats"), [101, 5, 8, 7, 102]);
    }

    #[test]
    fn missing_special_tokens_are_reported() {
        let err = Tokenizer::parse("hello\nworld\n").unwrap_err();
        assert!(err.to_string().contains("[CLS]"), "{err}");
    }

    #[test]
    fn logits_become_sorted_probabilities() {
        let labels = ["a".to_string(), "b".to_string()];
        let out = predictions_from(&labels, &[2.0, 0.0]).unwrap();
        let sum: f32 = out.iter().map(|p| p.score).sum();
        assert!((sum - 1.0).abs() < 1e-6);
        assert!((out[0].score - 0.8808).abs() < 1e-3, "{out:?}");
        assert!(
            predictions_from(&labels, &[1.0]).is_err(),
            "分数个数应与名称个数一致"
        );
    }

    #[test]
    fn builtin_labels_are_distinct() {
        let mut sorted = BUILTIN_LABELS.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), BUILTIN_LABELS.len(), "内置类别不应重复");
        assert!(BUILTIN_LABELS.len() >= 20);
    }

    /// 需要真实模型：验证图像预处理（RGB 通道顺序、CLIP 归一化）与模型一致。
    ///
    /// 红色图片必须最匹配「红色」——通道顺序写反时它会被判成蓝色。
    /// 量化模型对并列分数的区分有误差（纯蓝图片有时被判成绿色），所以蓝色只要求
    /// 明显不像红色。用 `-- --nocapture` 运行可以看到具体分数。
    #[test]
    fn solid_colors_match_their_names() {
        if !test_support::enabled() {
            return;
        }
        test_support::init_runtime();
        let labels: Vec<String> = ["红色", "蓝色", "绿色", "白色", "黑色"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let score = |out: &[Prediction], label: &str| {
            out.iter()
                .find(|p| p.label == label)
                .map(|p| p.score)
                .unwrap_or(0.0)
        };
        let red =
            DynamicImage::ImageRgb8(image::RgbImage::from_pixel(64, 64, image::Rgb([255, 0, 0])));
        let out = classify(&red, &labels, &|_, _| {}, &|| false).unwrap();
        println!("红色图片 -> {out:?}");
        assert_eq!(out[0].label, "红色", "{out:?}");

        let blue =
            DynamicImage::ImageRgb8(image::RgbImage::from_pixel(64, 64, image::Rgb([0, 0, 255])));
        let out = classify(&blue, &labels, &|_, _| {}, &|| false).unwrap();
        println!("蓝色图片 -> {out:?}");
        assert!(score(&out, "蓝色") > score(&out, "红色"), "{out:?}");

        // 内置类别应能全部走通。
        let photo = test_support::test_image();
        let out = classify(&photo, &[], &|_, _| {}, &|| false).unwrap();
        println!("内置类别前 5 名: {:?}", &out[..5]);
        assert_eq!(out.len(), BUILTIN_LABELS.len());
    }
}
