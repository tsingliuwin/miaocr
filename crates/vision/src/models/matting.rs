//! 图片去背景（人像 / 主体抠图）。
//!
//! 用的是 U²-Net 一族模型：输入 `1×3×N×N`，输出单通道的前景概率图，
//! 缩放回原图尺寸后作为 alpha 通道。预处理与 rembg 保持一致。

use anyhow::{anyhow, Context, Result};
use image::imageops::FilterType;
use image::{ImageBuffer, Luma, Rgba, RgbaImage};

/// 蒙版用的 16 位灰度图。
type MaskImage = ImageBuffer<Luma<u16>, Vec<u16>>;

use super::{CancelFn, ProgressFn};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MattingModel {
    /// IS-Net 通用版：效果最好，速度较慢。
    Isnet,
    /// U²-Netp：4.5MB 的轻量模型，速度快，边缘较粗糙。
    U2netp,
}

impl MattingModel {
    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "isnet" => Some(Self::Isnet),
            "u2netp" => Some(Self::U2netp),
            _ => None,
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Isnet => "isnet",
            Self::U2netp => "u2netp",
        }
    }

    /// 对应的模型包（modelhub 清单里的 id）。
    pub fn pack(self) -> &'static str {
        match self {
            Self::Isnet => "matting-isnet",
            Self::U2netp => "matting-u2netp",
        }
    }

    fn file(self) -> &'static str {
        match self {
            Self::Isnet => "matting/isnet-general-use.onnx",
            Self::U2netp => "matting/u2netp.onnx",
        }
    }

    /// 模型输入张量的名字。两份 ONNX 导出时的命名不一样。
    fn input_name(self) -> &'static str {
        match self {
            Self::Isnet => "input_image",
            Self::U2netp => "input.1",
        }
    }

    /// 模型的输入边长。
    fn side(self) -> u32 {
        match self {
            Self::Isnet => 1024,
            Self::U2netp => 320,
        }
    }

    fn mean(self) -> [f32; 3] {
        match self {
            Self::Isnet => [0.5, 0.5, 0.5],
            Self::U2netp => [0.485, 0.456, 0.406],
        }
    }

    fn std(self) -> [f32; 3] {
        match self {
            Self::Isnet => [1.0, 1.0, 1.0],
            Self::U2netp => [0.229, 0.224, 0.225],
        }
    }
}

/// 抠出前景后垫在下面的背景。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Background {
    Transparent,
    Color([u8; 3]),
}

impl Background {
    pub fn from_id(id: &str) -> Self {
        match id {
            "white" => Self::Color([255, 255, 255]),
            // 证件照常用的红、蓝底色。
            "red" => Self::Color([217, 0, 27]),
            "blue" => Self::Color([67, 142, 219]),
            _ => Self::Transparent,
        }
    }
}

/// 去掉背景，返回带 alpha 通道的图片：前景不透明，背景透明，边缘按概率半透明。
pub fn remove_background(
    img: &image::DynamicImage,
    model: MattingModel,
    progress: ProgressFn<'_>,
    cancel: CancelFn<'_>,
) -> Result<RgbaImage> {
    super::check_cancel(cancel)?;
    progress(0.05, "缩放图片…");
    let (width, height) = (img.width(), img.height());
    let side = model.side();
    let rgb = infer::resize_rgb(img, side, side, FilterType::Lanczos3);
    let input = infer::tensor_f32(
        vec![1, 3, side as i64, side as i64],
        normalize(&rgb, model.mean(), model.std()),
    )?;

    progress(0.15, "模型推理中…");
    let mut session = infer::SessionCache::global()
        .load(&super::pack_file(model.file()))
        .context("加载去背景模型失败")?;
    let name = model.input_name();
    let (_, data) = infer::guarded(move || infer::run_f32(&mut session, name, input, 0))??;
    let mask = to_mask(&data, side)?;

    progress(0.85, "合成结果…");
    let mask = image::imageops::resize(&mask, width, height, FilterType::Lanczos3);
    Ok(apply_mask(img, &mask))
}

/// 换成纯色背景；透明背景时原样返回。
pub fn composite(fore: &RgbaImage, background: Background) -> RgbaImage {
    match background {
        Background::Transparent => fore.clone(),
        Background::Color(rgb) => RgbaImage::from_fn(fore.width(), fore.height(), |x, y| {
            let p = fore.get_pixel(x, y);
            let a = p[3] as u32;
            let mut out = [0u8, 0, 0, 255];
            for c in 0..3 {
                out[c] = ((p[c] as u32 * a + rgb[c] as u32 * (255 - a) + 127) / 255) as u8;
            }
            Rgba(out)
        }),
    }
}

/// RGB 字节（HWC）转成模型的输入：先除以整张图的最大值，再减均值、除标准差，排成 CHW。
fn normalize(rgb: &[u8], mean: [f32; 3], std: [f32; 3]) -> Vec<f32> {
    let max = rgb.iter().copied().fold(1u8, u8::max) as f32;
    let pixels = rgb.len() / 3;
    let mut out = vec![0f32; rgb.len()];
    for p in 0..pixels {
        for c in 0..3 {
            out[c * pixels + p] = (rgb[p * 3 + c] as f32 / max - mean[c]) / std[c];
        }
    }
    out
}

/// 模型输出（CHW，第一通道）转成 0..65535 的 16 位灰度图：先按最小值、最大值拉到 0..1。
/// 用 16 位是为了缩放回原图时不丢精度，最后再压成 8 位的 alpha。
fn to_mask(data: &[f32], side: u32) -> Result<MaskImage> {
    let pixels = (side * side) as usize;
    if data.len() < pixels {
        return Err(anyhow!("去背景模型的输出尺寸不对"));
    }
    let (mut lo, mut hi) = (f32::MAX, f32::MIN);
    for v in &data[..pixels] {
        lo = lo.min(*v);
        hi = hi.max(*v);
    }
    // 用 f64 计算，保证最大值、最小值恰好落在两端，不因舍入差 1。
    let (lo, hi) = (lo as f64, hi as f64);
    let scale = if hi > lo { 65535.0 / (hi - lo) } else { 0.0 };
    Ok(MaskImage::from_fn(side, side, |x, y| {
        let v = (data[(y * side + x) as usize] as f64 - lo) * scale;
        Luma([v.clamp(0.0, 65535.0) as u16])
    }))
}

/// 把蒙版作为 alpha 通道贴回原图。
fn apply_mask(img: &image::DynamicImage, mask: &MaskImage) -> RgbaImage {
    let (width, height) = (img.width(), img.height());
    let rgb = img.to_rgb8();
    let mut out = RgbaImage::new(width, height);
    for (y, row) in out.rows_mut().enumerate() {
        for (x, px) in row.enumerate() {
            let a = (mask.get_pixel(x as u32, y as u32)[0] >> 8) as u8;
            let src = rgb.get_pixel(x as u32, y as u32);
            *px = Rgba([src[0], src[1], src[2], a]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::DynamicImage;

    #[test]
    fn normalize_divides_by_image_max_then_standardizes() {
        // 整张图最大值是 200：各通道先除以 200，再减均值、除标准差。
        let rgb = [200u8, 100, 0];
        let out = normalize(&rgb, [0.5, 0.5, 0.5], [1.0, 1.0, 1.0]);
        assert!((out[0] - 0.5).abs() < 1e-5);
        assert!((out[1] - 0.0).abs() < 1e-5);
        assert!((out[2] + 0.5).abs() < 1e-5);
    }

    #[test]
    fn mask_is_stretched_to_full_range() {
        let side = 2;
        // 4 个像素，值域 0.2..0.8，应拉满到 0..65535。
        let data = vec![0.2, 0.8, 0.5, 0.2];
        let mask = to_mask(&data, side).unwrap();
        assert_eq!(mask.get_pixel(0, 0)[0], 0);
        assert_eq!(mask.get_pixel(1, 0)[0], 65535);
        // 中间值允许浮点误差。
        assert!((mask.get_pixel(0, 1)[0] as i32 - 32768).abs() <= 1);
        assert!(to_mask(&data, 3).is_err(), "数据不够时应报错");
    }

    #[test]
    fn mask_becomes_alpha() {
        let img = DynamicImage::new_rgb8(2, 1);
        let mask = MaskImage::from_fn(2, 1, |x, _| Luma([if x == 0 { 65535 } else { 0 }]));
        let out = apply_mask(&img, &mask);
        assert_eq!(out.get_pixel(0, 0)[3], 255);
        assert_eq!(out.get_pixel(1, 0)[3], 0);
    }

    #[test]
    fn composite_blends_against_solid_color() {
        let fore = RgbaImage::from_fn(2, 1, |x, _| {
            if x == 0 {
                Rgba([0, 0, 0, 128])
            } else {
                Rgba([0, 0, 0, 0])
            }
        });
        let out = composite(&fore, Background::Color([255, 255, 255]));
        assert_eq!(*out.get_pixel(1, 0), Rgba([255, 255, 255, 255]));
        let half = out.get_pixel(0, 0)[0];
        assert!(
            (half as i32 - 127).abs() <= 1,
            "半透明处应与背景对半混合: {half}"
        );
        assert_eq!(out.get_pixel(0, 0)[3], 255);
    }

    #[test]
    fn ids_round_trip() {
        for model in [MattingModel::Isnet, MattingModel::U2netp] {
            assert_eq!(MattingModel::from_id(model.id()), Some(model));
            assert!(
                modelhub::pack(model.pack()).is_some(),
                "{} 的模型包未登记",
                model.id()
            );
        }
        assert_eq!(MattingModel::Isnet.side(), 1024);
        assert_eq!(MattingModel::U2netp.side(), 320);
        assert!(MattingModel::from_id("nope").is_none());
        assert_eq!(
            Background::from_id("white"),
            Background::Color([255, 255, 255])
        );
        assert_eq!(Background::from_id("anything"), Background::Transparent);
    }

    #[test]
    fn composite_keeps_each_channel_of_the_background() {
        // 完全透明的像素应直接等于背景色本身。
        let fore = RgbaImage::from_pixel(1, 1, Rgba([10, 20, 30, 0]));
        let out = composite(&fore, Background::Color([1, 2, 3]));
        assert_eq!(*out.get_pixel(0, 0), Rgba([1u8, 2, 3, 255]));
    }
}

/// 需要真实模型：设置 `MIAOCR_TEST_MODELS`、`MIAOCR_TEST_IMAGE`、`MIAOCR_TEST_OUT` 后才运行。
#[cfg(test)]
mod model_tests {
    use super::*;
    use crate::models::test_support;

    #[test]
    fn removes_background_with_installed_models() {
        if !test_support::enabled() {
            return;
        }
        test_support::init_runtime();
        let img = test_support::test_image();
        let out = test_support::out_dir();
        for model in [MattingModel::U2netp, MattingModel::Isnet] {
            let started = std::time::Instant::now();
            let cut = remove_background(&img, model, &|_, _| {}, &|| false).unwrap();
            assert_eq!((cut.width(), cut.height()), (img.width(), img.height()));
            // 蒙版里应该既有完全透明的前景外区域，也有完全不透明的前景。
            assert!(cut.pixels().any(|p| p[3] == 0), "{:?}: 没有透明像素", model);
            assert!(
                cut.pixels().any(|p| p[3] == 255),
                "{:?}: 没有不透明像素",
                model
            );
            cut.save(out.join(format!("matting-{}.png", model.id())))
                .unwrap();
            composite(&cut, Background::Color([255, 255, 255]))
                .save(out.join(format!("matting-{}-white.png", model.id())))
                .unwrap();
            println!(
                "{}: {:?} ({}x{})",
                model.id(),
                started.elapsed(),
                img.width(),
                img.height()
            );
        }
    }
}
