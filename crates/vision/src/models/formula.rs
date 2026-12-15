//! 公式识别：TexTeller，把公式图片转成 LaTeX。
//!
//! 编码器是 ViT（输入 448×448 的灰度图，输出 785 个视觉标记），解码器逐个词地生成 LaTeX。
//! 这个 ONNX 导出没有 KV 缓存：每生成一个词，都要把已有的整段前缀重新送入解码器，
//! 所以耗时随公式长度按平方增长；常见长度在 CPU 上是几秒。

use std::sync::OnceLock;

use anyhow::{anyhow, Context, Result};
use image::imageops::FilterType;
use image::{DynamicImage, Rgb, RgbImage};

use super::{CancelFn, ProgressFn};

/// 模型的输入边长。
const SIZE: u32 = 448;
/// 解码器最多生成的词数。
const MAX_TOKENS: usize = 512;
/// 解码的起始标记与结束标记（模型配置里的 `decoder_start_token_id`、`eos_token_id`）。
const START: i64 = 2;
const EOS: i64 = 2;
/// 编码器输出的视觉标记数（28×28 个图块加 1 个分类标记）。
const VISION_TOKENS: usize = 785;
const HIDDEN: usize = 768;

/// 把公式图片转成 LaTeX。图片四周的多余留白会被自动裁掉。
pub fn recognize(
    img: &DynamicImage,
    progress: ProgressFn<'_>,
    cancel: CancelFn<'_>,
) -> Result<String> {
    super::check_cancel(cancel)?;
    progress(0.05, "裁剪并缩放公式…");
    // 编码器接收的是单通道灰度图（沿用 LaTeX-OCR 的设计）。
    let data = prepare(img)?;

    progress(0.1, "识别公式图像…");
    // 缓存整体加锁，用完编码器要立刻放手，再去加载解码器。
    let hidden = {
        let mut encoder = infer::SessionCache::global()
            .load(&super::pack_file("formula/encoder.onnx"))
            .context("加载公式识别模型失败")?;
        infer::guarded(|| {
            infer::run(
                &mut encoder,
                "pixel_values",
                vec![1, 1, SIZE as i64, SIZE as i64],
                data,
                0,
            )
        })??
        .1
    };
    if hidden.len() != VISION_TOKENS * HIDDEN {
        return Err(anyhow!(
            "公式识别模型的输出尺寸不对: 期望 {} 个数值，实际 {}",
            VISION_TOKENS * HIDDEN,
            hidden.len()
        ));
    }

    let mut decoder = infer::SessionCache::global()
        .load(&super::pack_file("formula/decoder.onnx"))
        .context("加载公式识别模型失败")?;
    let vocab = Vocab::installed()?;
    let vocab_size = vocab.len();

    let mut ids = vec![START];
    let mut produced = Vec::new();
    loop {
        super::check_cancel(cancel)?;
        let input = infer::tensor_i64(vec![1, ids.len() as i64], ids.clone())?;
        let context =
            infer::tensor_f32(vec![1, VISION_TOKENS as i64, HIDDEN as i64], hidden.clone())?;
        // 解码器在循环里反复使用，闭包只借用它。
        let (_, logits) = infer::guarded(|| {
            infer::run_named(
                &mut decoder,
                vec![
                    ("input_ids", infer::Input::I64(input)),
                    ("encoder_hidden_states", infer::Input::F32(context)),
                ],
                0,
            )
        })??;
        // logits 的形状是 [1, 已有词数, 词表大小]，只看最后一个位置。
        if logits.len() != ids.len() * vocab_size {
            return Err(anyhow!("公式识别模型的输出尺寸不对"));
        }
        let last = &logits[(ids.len() - 1) * vocab_size..];
        let Some(next) = infer::argmax(last) else {
            return Err(anyhow!("公式识别模型没有给出候选词"));
        };
        if next as i64 == EOS {
            break;
        }
        ids.push(next as i64);
        produced.push(next as i64);
        if ids.len() >= MAX_TOKENS {
            break;
        }
        // 公式长短事先未知，进度按已生成的词数逐渐逼近 1。
        progress(
            0.1 + 0.9 * (1.0 - (-(ids.len() as f32) / 60.0).exp()),
            &format!("生成 LaTeX… 已 {} 个词", produced.len()),
        );
    }

    progress(1.0, "完成");
    let latex = balance_braces(&vocab.decode(&produced));
    if latex.trim().is_empty() {
        return Err(anyhow!("没有识别出公式，请确认图片里是清晰的公式"));
    }
    Ok(latex)
}

/// 修正花括号的配对：去掉多出来的 `}`，在末尾补上缺的 `}`。
/// 模型偶尔会多输出一个右花括号，这样的 LaTeX 无法渲染。
/// `\{` 和 `\}` 是转义的字面括号，不参与配对。
fn balance_braces(latex: &str) -> String {
    let mut out = String::with_capacity(latex.len());
    let mut depth = 0usize;
    let mut chars = latex.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                out.push(c);
                if let Some(&next) = chars.peek() {
                    out.push(next);
                    chars.next();
                }
            }
            '{' => {
                depth += 1;
                out.push(c);
            }
            '}' => {
                // 已经在最外层时，这个右括号是多余的。
                if depth > 0 {
                    depth -= 1;
                    out.push(c);
                }
            }
            _ => out.push(c),
        }
    }
    for _ in 0..depth {
        out.push('}');
    }
    out
}

/// 灰度归一化参数。这套 ONNX 权重沿用 LaTeX-OCR 的统计值；
/// TexTeller 新版代码里的常数（0.9545 / 0.1539）用在这套权重上会把笔画认成粗体。
const MEAN: f32 = 0.793_1;
const STD: f32 = 0.173_8;

/// 公式四周补的背景色边宽（像素）。训练时公式周围都留着空白，
/// 内容紧贴边缘会让模型认错开头。
const MARGIN: u32 = 12;

/// 裁掉公式四周的留白，转成灰度并归一化，等比缩放到 448×448 以内，
/// 放在画布的左上角，右侧和下方补 0（与原模型的处理一致：模型把 0 当作留白，所以不能补白）。
/// 深色底、浅色字的图片会先反色成白底黑字。
///
/// 返回的就是编码器的输入：`1×1×448×448`。
fn prepare(img: &DynamicImage) -> Result<Vec<f32>> {
    let rgb = img.to_rgb8();
    let (width, height) = rgb.dimensions();
    // 与背景色的灰度差超过这个值算作笔迹。
    const INK: i32 = 15;

    // 取四个角里出现最多的颜色作为背景色。
    let corners = [
        *rgb.get_pixel(0, 0),
        *rgb.get_pixel(width - 1, 0),
        *rgb.get_pixel(0, height - 1),
        *rgb.get_pixel(width - 1, height - 1),
    ];
    let background = *corners
        .iter()
        .max_by_key(|c| corners.iter().filter(|o| *o == *c).count())
        .expect("图片至少有一个角");

    let luma = |p: Rgb<u8>| p[0] as i32 * 299 + p[1] as i32 * 587 + p[2] as i32 * 114;
    let background_luma = luma(background);
    let dark = background_luma < 128_000;

    // 与背景色差得多的像素算作「笔迹」，取它们的外接矩形。
    let (mut x0, mut y0, mut x1, mut y1) = (width, height, 0, 0);
    for (x, y, p) in rgb.enumerate_pixels() {
        if (luma(*p) - background_luma).abs() > INK * 1000 {
            x0 = x0.min(x);
            y0 = y0.min(y);
            x1 = x1.max(x);
            y1 = y1.max(y);
        }
    }
    if x1 < x0 || y1 < y0 {
        return Err(anyhow!("图片里没有检测到内容，请确认公式清晰可见"));
    }
    let mut crop = image::imageops::crop_imm(&rgb, x0, y0, x1 - x0 + 1, y1 - y0 + 1).to_image();
    let background = if dark {
        // 把内容反色成白底深色字。
        for p in crop.pixels_mut() {
            *p = Rgb([255 - p[0], 255 - p[1], 255 - p[2]]);
        }
        Rgb([255, 255, 255])
    } else {
        background
    };
    // 四周补一圈背景色，让内容不贴着图片边缘。
    let crop = {
        let mut padded = RgbImage::from_pixel(
            crop.width() + MARGIN * 2,
            crop.height() + MARGIN * 2,
            background,
        );
        image::imageops::replace(&mut padded, &crop, MARGIN as i64, MARGIN as i64);
        padded
    };

    // 等比缩放到 448×448 以内：短边先按 447 算；长边超过 448 时改成按长边 448 算，
    // 宽高比始终保持不变。
    let (cw, ch) = crop.dimensions();
    let (short, long) = (cw.min(ch), cw.max(ch));
    let long_side = (SIZE - 1) as u64 * long as u64 / short as u64;
    let (short_side, long_side) = if long_side > SIZE as u64 {
        (SIZE as u64 * (SIZE - 1) as u64 / long_side, SIZE as u64)
    } else {
        ((SIZE - 1) as u64, long_side)
    };
    let (short_side, long_side) = (short_side.max(1) as u32, long_side as u32);
    let (nw, nh) = if cw >= ch {
        (long_side, short_side)
    } else {
        (short_side, long_side)
    };
    let scaled = image::imageops::resize(&crop, nw, nh, FilterType::CatmullRom);

    // 转灰度并归一化。灰度按亮度的加权平均计算，和原模型用的系数一致。
    let mut data = vec![0f32; (SIZE * SIZE) as usize];
    for (y, row) in scaled.rows().enumerate() {
        for (x, p) in row.enumerate() {
            let gray =
                (p[0] as u32 * 299 + p[1] as u32 * 587 + p[2] as u32 * 114) as f32 / 255_000.0;
            data[y * SIZE as usize + x] = (gray - MEAN) / STD;
        }
    }
    Ok(data)
}

// ── 词表 ───────────────────────────────────────────────────────────────────

/// 词表：把词元编号还原成文字。
///
/// 前 11500 个词元是字节级 BPE，词元里的字符经过 GPT-2 的「字节到可见字符」映射，
/// 需要映射回原始字节再拼成 UTF-8；之后的词元（编号 11500 起）直接就是字面内容
/// （主要是单个汉字）。
struct Vocab {
    /// 词元编号对应的字面内容；字节级 BPE 词元已经还原成文字。
    tokens: Vec<String>,
}

impl Vocab {
    /// 读取模型包里的分词器文件，只读一次。
    fn installed() -> Result<&'static Self> {
        static VOCAB: OnceLock<Result<Vocab, String>> = OnceLock::new();
        match VOCAB.get_or_init(|| {
            let path = super::pack_file("formula/tokenizer.json");
            let result = std::fs::read(&path)
                .with_context(|| format!("读取词表失败: {}", path.display()))
                .and_then(|bytes| {
                    serde_json::from_slice::<serde_json::Value>(&bytes).context("解析词表失败")
                })
                .and_then(|json| Vocab::parse(&json));
            match result {
                Ok(vocab) => Ok(vocab),
                Err(e) => Err(format!("{e:#}")),
            }
        }) {
            Ok(vocab) => Ok(vocab),
            Err(message) => Err(anyhow!("{message}")),
        }
    }

    fn parse(json: &serde_json::Value) -> Result<Self> {
        let mut tokens: Vec<Option<String>> = Vec::new();
        let put = |id: usize, text: String, tokens: &mut Vec<Option<String>>| {
            if id >= tokens.len() {
                tokens.resize(id + 1, None);
            }
            tokens[id] = Some(text);
        };
        let vocab = json
            .pointer("/model/vocab")
            .and_then(|v| v.as_object())
            .ok_or_else(|| anyhow!("词表文件里没有 vocab"))?;
        for (token, id) in vocab {
            let id = id.as_u64().ok_or_else(|| anyhow!("词表里的编号不是整数"))? as usize;
            put(id, decode_byte_level(token), &mut tokens);
        }
        let added = json
            .get("added_tokens")
            .and_then(|v| v.as_array())
            .ok_or_else(|| anyhow!("词表文件里没有 added_tokens"))?;
        for entry in added {
            let id = entry
                .get("id")
                .and_then(|v| v.as_u64())
                .ok_or_else(|| anyhow!("added_tokens 里缺少编号"))?;
            let content = entry
                .get("content")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("added_tokens 里缺少内容"))?;
            put(id as usize, content.to_string(), &mut tokens);
        }
        // 空位填成空串，对应模型词表里没有用到的编号。
        Ok(Self {
            tokens: tokens.into_iter().map(|t| t.unwrap_or_default()).collect(),
        })
    }

    fn len(&self) -> usize {
        self.tokens.len()
    }

    /// 把词元编号序列拼成文字；超出词表范围的编号被忽略。
    fn decode(&self, ids: &[i64]) -> String {
        let mut out = String::new();
        for id in ids {
            if let Ok(id) = usize::try_from(*id) {
                if let Some(token) = self.tokens.get(id) {
                    out.push_str(token);
                }
            }
        }
        out
    }
}

/// GPT-2 的字节到可见字符映射的逆映射：把一个字符还原成它代表的字节。
fn byte_for(ch: char) -> Option<u8> {
    let code = ch as u32;
    match code {
        // 可打印的 ASCII 与部分 Latin-1 字符映射到自身。
        0x21..=0x7E | 0xA1..=0xAC | 0xAE..=0xFF => Some(code as u8),
        // 其余字节映射到 256 起的编号。
        0x100..=0x1FF => Some((code - 0x100) as u8),
        _ => None,
    }
}

/// 把一个字节级 BPE 词元还原成文字。遇到映射表以外的字符时原样保留。
fn decode_byte_level(token: &str) -> String {
    let mut bytes = Vec::new();
    let mut text = String::new();
    for ch in token.chars() {
        match byte_for(ch) {
            Some(byte) => bytes.push(byte),
            None => {
                flush_bytes(&mut bytes, &mut text);
                text.push(ch);
            }
        }
    }
    flush_bytes(&mut bytes, &mut text);
    text
}

fn flush_bytes(bytes: &mut Vec<u8>, text: &mut String) {
    if !bytes.is_empty() {
        text.push_str(&String::from_utf8_lossy(bytes));
        bytes.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::test_support;
    use image::RgbImage;

    #[test]
    fn byte_level_tokens_decode_to_text() {
        // "Ġ" 代表空格（字节 0x20 映射到 U+0120），"ł" 代表数字 2 的另一种写法（0x142 → 字符"ł"?）
        assert_eq!(decode_byte_level("Ġfrac"), " frac");
        assert_eq!(decode_byte_level("\\sqrt"), "\\sqrt");
        assert_eq!(decode_byte_level("x"), "x");
        // 0x142 - 0x100 = 0x42，即字母 B。
        assert_eq!(decode_byte_level("\u{142}"), "B");
        // 映射表以外的字符原样保留。
        assert_eq!(decode_byte_level("一"), "一");
    }

    #[test]
    fn vocab_combines_bpe_and_added_tokens() {
        let json = serde_json::json!({
            "model": { "vocab": { "<s>": 0, "Ġfrac": 1, "x": 2 } },
            "added_tokens": [
                { "id": 5, "content": "一", "special": false },
                { "id": 3, "content": "</s>", "special": true }
            ]
        });
        let vocab = Vocab::parse(&json).unwrap();
        assert_eq!(vocab.len(), 6);
        assert_eq!(vocab.tokens[1], " frac");
        assert_eq!(vocab.tokens[5], "一");
        // 没有用到的编号是空串。
        assert_eq!(vocab.tokens[4], "");
        assert_eq!(vocab.decode(&[2, 1, 5, 999, -1]), "x frac一");
        assert!(Vocab::parse(&serde_json::json!({})).is_err());
    }

    fn white(w: u32, h: u32) -> DynamicImage {
        DynamicImage::ImageRgb8(RgbImage::from_pixel(w, h, Rgb([255, 255, 255])))
    }

    /// 深色笔迹归一化后的数值（黑色减均值再除以标准差）。
    const INK: f32 = (0.0 - MEAN) / STD;
    /// 白色背景归一化后的数值。
    const PAPER: f32 = (1.0 - MEAN) / STD;

    /// 含有笔迹的行号范围（第一行和最后一行）。
    fn ink_rows(data: &[f32]) -> Option<(usize, usize)> {
        let rows: Vec<usize> = (0..SIZE as usize)
            .filter(|&y| {
                data[y * SIZE as usize..y * SIZE as usize + SIZE as usize]
                    .iter()
                    .any(|&v| v < INK / 2.0)
            })
            .collect();
        Some((*rows.first()?, *rows.last()?))
    }

    #[test]
    fn prepare_crops_and_pads_with_zeros() {
        // 200×100 的白图，中间有一条 20×10 的黑线。
        let mut img = white(200, 100).to_rgb8();
        for y in 45..55 {
            for x in 90..110 {
                img.put_pixel(x, y, Rgb([0, 0, 0]));
            }
        }
        let data = prepare(&DynamicImage::ImageRgb8(img)).unwrap();
        assert_eq!(data.len(), (SIZE * SIZE) as usize);
        // 裁剪后只剩黑线本身，四周再补 12 像素背景（共 44×34）。
        // 等比缩放到 448×346：第一行是背景色，最下面一行是补的 0。
        assert!(
            (data[0] - PAPER).abs() < 0.05,
            "左上角应是背景色: {}",
            data[0]
        );
        assert!(data[(SIZE - 1) as usize * SIZE as usize..]
            .iter()
            .all(|&v| v == 0.0));
        assert!(
            data[345 * SIZE as usize] != 0.0,
            "缩放后的图片应到第 346 行为止"
        );
        // 笔迹在中间的几行里（原来第 12 到 22 行，缩放后约 122 到 224 行）。
        let (first, last) = ink_rows(&data).unwrap();
        assert!((110..=135).contains(&first), "笔迹起始行 {first}");
        assert!((215..=235).contains(&last), "笔迹结束行 {last}");
    }

    #[test]
    fn tall_content_leaves_the_right_columns_empty() {
        // 白图上一条竖线：宽 10、高 40，加上边距后是 34×64，等比缩放成 238×448。
        let mut img = white(100, 100).to_rgb8();
        for y in 30..70 {
            for x in 45..55 {
                img.put_pixel(x, y, Rgb([0, 0, 0]));
            }
        }
        let data = prepare(&DynamicImage::ImageRgb8(img)).unwrap();
        for y in 0..SIZE {
            assert_eq!(data[y as usize * SIZE as usize + SIZE as usize - 1], 0.0);
        }
        // 第一列是补的背景色，笔迹从中间的列开始。
        assert!((data[0] - PAPER).abs() < 0.05, "左上角应是背景色");
        assert!(ink_rows(&data).is_some(), "应有笔迹");
    }

    #[test]
    fn dark_background_is_inverted() {
        // 深色底、浅色字。
        let mut img = RgbImage::from_pixel(80, 60, Rgb([10, 10, 10]));
        for y in 20..40 {
            for x in 20..60 {
                img.put_pixel(x, y, Rgb([240, 240, 240]));
            }
        }
        let data = prepare(&DynamicImage::ImageRgb8(img)).unwrap();
        // 内容反色后是深色，周围补的是白色背景；画布的其余部分补的是 0。
        assert!(
            (data[0] - PAPER).abs() < 0.05,
            "边距应是背景色: {}",
            data[0]
        );
        assert!(ink_rows(&data).is_some(), "反色后应有深色笔迹");
        assert_eq!(data[data.len() - 1], 0.0);
    }

    #[test]
    fn blank_image_is_rejected() {
        let err = prepare(&white(64, 64)).unwrap_err();
        assert!(err.to_string().contains("没有检测到内容"), "{err}");
    }

    #[test]
    fn braces_are_balanced() {
        assert_eq!(
            balance_braces("\\lim_{x\\to 0}}\\frac{a}{b}"),
            "\\lim_{x\\to 0}\\frac{a}{b}"
        );
        assert_eq!(balance_braces("\\sqrt{2+\\sqrt{3}}"), "\\sqrt{2+\\sqrt{3}}");
        // 缺少的右括号补在末尾；`\{`、`\}` 不参与配对。
        assert_eq!(balance_braces("\\frac{a{b \\{ c"), "\\frac{a{b \\{ c}}");
        assert_eq!(balance_braces("x = 1"), "x = 1");
    }

    /// 需要真实模型：批量识别一个目录里的公式图片，与 `expected.txt` 里的参考答案比较，
    /// 报告每张图的相似度。`MIAOCR_TEST_FORMULA_DIR` 指向这个目录。
    #[test]
    fn batch_formulas() {
        if !test_support::enabled() {
            return;
        }
        test_support::init_runtime();
        let Ok(dir) = std::env::var("MIAOCR_TEST_FORMULA_DIR") else {
            return;
        };
        let expected: Vec<(String, String)> =
            std::fs::read_to_string(format!("{dir}/expected.txt"))
                .unwrap()
                .lines()
                .filter_map(|line| line.split_once('\t'))
                .map(|(name, latex)| (name.to_string(), latex.to_string()))
                .collect();
        let (mut total, mut exact) = (0.0, 0);
        for (name, want) in &expected {
            let img = image::open(format!("{dir}/{name}.png")).unwrap();
            let latex = recognize(&img, &|_, _| {}, &|| false).unwrap();
            let (got, want) = (normalize(&latex), normalize(want));
            let score = similarity(&got, &want);
            total += score;
            exact += usize::from(got == want);
            println!(
                "{name} {score:.3} {}\n     got  {latex}\n     want {want}",
                if got == want { "==" } else { "!=" }
            );
        }
        println!(
            "exact {exact}/{}  mean similarity {:.3}",
            expected.len(),
            total / expected.len() as f32
        );
    }

    /// 去掉空白、首尾的 `\[` `\]`，以及只影响排版的记号（`\left`、`\Bigg`、`\,` 等），
    /// 便于比较：同一个公式有多种等价的写法。
    fn normalize(latex: &str) -> String {
        const STYLE: [&str; 13] = [
            "\\left", "\\right", "\\Bigg", "\\bigg", "\\Big", "\\big", "\\!", "\\,", "\\;", "\\:",
            "\\ ", "\\quad", "\\qquad",
        ];
        let mut text = latex.to_string();
        for token in STYLE {
            text = text.replace(token, "");
        }
        text.chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
            .trim_start_matches("\\[")
            .trim_end_matches("\\]")
            .to_string()
    }

    /// 两个字符串的相似度：最长公共子序列的长度除以较长一方的长度。
    fn similarity(a: &str, b: &str) -> f32 {
        let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
        let mut previous = vec![0u32; b.len() + 1];
        for x in &a {
            let mut current = vec![0u32; b.len() + 1];
            for (j, y) in b.iter().enumerate() {
                current[j + 1] = if x == y {
                    previous[j] + 1
                } else {
                    previous[j + 1].max(current[j])
                };
            }
            previous = current;
        }
        previous[b.len()] as f32 / a.len().max(b.len()).max(1) as f32
    }

    /// 需要真实模型：识别 `MIAOCR_TEST_FORMULA` 指定的公式图片。
    /// 同时设置了 `MIAOCR_TEST_FORMULA_EXPECT`（参考 LaTeX）时核对结果（忽略排版上的差异）。
    /// 用 `-- --nocapture` 运行可以看到识别结果与耗时。
    #[test]
    fn recognizes_a_formula() {
        if !test_support::enabled() {
            return;
        }
        test_support::init_runtime();
        let Ok(path) = std::env::var("MIAOCR_TEST_FORMULA") else {
            return;
        };
        let img = image::open(&path).unwrap();
        let started = std::time::Instant::now();
        let latex = recognize(&img, &|_, _| {}, &|| false).unwrap();
        println!("{:?} -> {latex}", started.elapsed());
        assert_eq!(balance_braces(&latex), latex, "花括号应当是配对的");
        if let Ok(expected) = std::env::var("MIAOCR_TEST_FORMULA_EXPECT") {
            assert_eq!(normalize(&latex), normalize(&expected));
        }
    }
}
