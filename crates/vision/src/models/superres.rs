//! 图像超分辨率：Real-ESRGAN（紧凑版），4 倍放大。
//!
//! 模型是纯卷积网络，输入输出逐像素对应，所以大图可以切块处理：
//! 每块向外多取一圈上下文，算完只保留中间部分。这样内存占用有上限，
//! 也能在块与块之间报告进度、响应取消。

use anyhow::{anyhow, Context, Result};
use image::{Rgb, RgbImage};

use super::{CancelFn, ProgressFn};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuperresModel {
    /// Real-ESRGAN general-x4v3：通用照片与插画都适用，模型不到 5MB。
    GeneralX4,
}

impl SuperresModel {
    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "general-x4" => Some(Self::GeneralX4),
            _ => None,
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::GeneralX4 => "general-x4",
        }
    }

    /// 对应的模型包（modelhub 清单里的 id）。
    pub fn pack(self) -> &'static str {
        match self {
            Self::GeneralX4 => "superres-realesr",
        }
    }

    fn file(self) -> &'static str {
        match self {
            Self::GeneralX4 => "superres/realesr-general-x4v3.onnx",
        }
    }

    /// 放大倍数。
    pub fn scale(self) -> u32 {
        match self {
            Self::GeneralX4 => 4,
        }
    }
}

/// 每块的核心边长（不含向外多取的部分）。
const TILE: u32 = 512;
/// 每块向外多取的宽度。要不小于模型感受野的一半（约 41 个输入像素），
/// 块与块之间才不会出现接缝。
const MARGIN: u32 = 44;
/// 输入超过这个像素数就拒绝：4 倍放大后的图片会很大，CPU 上也要等很久。
const MAX_INPUT_PIXELS: u64 = 4_000_000;

/// 放大图片，返回放大后的新图片。
pub fn upscale(
    img: &image::DynamicImage,
    model: SuperresModel,
    progress: ProgressFn<'_>,
    cancel: CancelFn<'_>,
) -> Result<image::DynamicImage> {
    super::check_cancel(cancel)?;
    let (width, height) = (img.width(), img.height());
    if width as u64 * height as u64 > MAX_INPUT_PIXELS {
        return Err(anyhow!(
            "图片太大（{width}×{height}），请先缩小到 {} 万像素以内再放大",
            MAX_INPUT_PIXELS / 10_000
        ));
    }
    let scale = model.scale();
    let rgb = img.to_rgb8();
    let mut out = RgbImage::new(width * scale, height * scale);
    let mut session = infer::SessionCache::global()
        .load(&super::pack_file(model.file()))
        .context("加载超分模型失败")?;

    let cols = width.div_ceil(TILE);
    let rows = height.div_ceil(TILE);
    let total = rows * cols;
    for row in 0..rows {
        for col in 0..cols {
            super::check_cancel(cancel)?;
            // 核心区域，以及向外扩到边界的实际取图范围。
            let (x0, y0) = (col * TILE, row * TILE);
            let (x1, y1) = ((x0 + TILE).min(width), (y0 + TILE).min(height));
            let (sx0, sy0) = (x0.saturating_sub(MARGIN), y0.saturating_sub(MARGIN));
            let (sx1, sy1) = ((x1 + MARGIN).min(width), (y1 + MARGIN).min(height));
            upscale_tile(
                &mut session,
                &rgb,
                sx0,
                sy0,
                sx1,
                sy1,
                scale,
                &mut out,
                x0,
                y0,
            )?;
            let done = row * cols + col + 1;
            progress(
                0.05 + 0.95 * done as f32 / total as f32,
                &format!("放大中 {done}/{total} 块"),
            );
        }
    }
    Ok(image::DynamicImage::ImageRgb8(out))
}

/// 处理一块：`sx0..sx1`、`sy0..sy1` 是实际送去模型的范围，
/// 结果中对应 `x0, y0` 起的那一块核心区域写进 `out`。
#[allow(clippy::too_many_arguments)]
fn upscale_tile(
    session: &mut infer::LoadedModel<'_>,
    src: &RgbImage,
    sx0: u32,
    sy0: u32,
    sx1: u32,
    sy1: u32,
    scale: u32,
    out: &mut RgbImage,
    x0: u32,
    y0: u32,
) -> Result<()> {
    let (tw, th) = (sx1 - sx0, sy1 - sy0);
    // 模型要求边长是放大倍数的整数倍：右侧、下侧补几个像素，复制最边缘的一行 / 一列。
    let pad_w = (scale - tw % scale) % scale;
    let pad_h = (scale - th % scale) % scale;
    let (w, h) = (tw + pad_w, th + pad_h);

    let mut buf = vec![0u8; (w * h * 3) as usize];
    for y in 0..h {
        let sy = sy0 + y.min(th - 1);
        for x in 0..w {
            let sx = sx0 + x.min(tw - 1);
            let i = ((y * w + x) * 3) as usize;
            buf[i..i + 3].copy_from_slice(&src.get_pixel(sx, sy).0);
        }
    }

    let input = infer::tensor_f32(vec![1, 3, h as i64, w as i64], infer::rgb_to_chw_f32(&buf))?;
    let (shape, data) = infer::guarded(move || infer::run_f32(session, "input", input, 0))??;

    let (ow, oh) = (w * scale, h * scale);
    if data.len() != (ow * oh * 3) as usize {
        return Err(anyhow!("超分模型的输出尺寸不对: {shape:?}"));
    }
    // 输出是 CHW 排列，每个通道有 ow*oh 个值。
    let plane = (ow * oh) as usize;
    // 核心区域在放大后的结果里的起点与大小。
    let (ox, oy) = ((x0 - sx0) * scale, (y0 - sy0) * scale);
    let (cw, ch) = (
        (TILE.min(src.width() - x0)) * scale,
        (TILE.min(src.height() - y0)) * scale,
    );
    for y in 0..ch {
        let row = oy + y;
        for x in 0..cw {
            let i = (row * ow + ox + x) as usize;
            let channel = |c: usize| ((data[c * plane + i]).clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            out.put_pixel(
                x0 * scale + x,
                y0 * scale + y,
                Rgb([channel(0), channel(1), channel(2)]),
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::DynamicImage;

    #[test]
    fn ids_and_limits_are_consistent() {
        assert_eq!(
            SuperresModel::from_id("general-x4"),
            Some(SuperresModel::GeneralX4)
        );
        assert_eq!(SuperresModel::GeneralX4.scale(), 4);
        assert!(modelhub::pack(SuperresModel::GeneralX4.pack()).is_some());
        assert!(SuperresModel::from_id("nope").is_none());
        assert!(MARGIN >= 41, "外扩宽度要覆盖模型感受野的一半");
    }

    #[test]
    fn oversize_image_is_rejected_before_any_work() {
        let img = DynamicImage::new_rgb8(2100, 2000);
        let err = upscale(&img, SuperresModel::GeneralX4, &|_, _| {}, &|| false).unwrap_err();
        assert!(err.to_string().contains("图片太大"), "{err}");
    }

    #[test]
    fn cancel_is_reported_as_cancelled() {
        let img = DynamicImage::new_rgb8(8, 8);
        let err = upscale(&img, SuperresModel::GeneralX4, &|_, _| {}, &|| true).unwrap_err();
        assert!(err.is::<super::super::Cancelled>(), "{err}");
    }
}

/// 需要真实模型：设置 `MIAOCR_TEST_MODELS`、`MIAOCR_TEST_IMAGE`、`MIAOCR_TEST_OUT` 后才运行。
#[cfg(test)]
mod model_tests {
    use super::*;
    use crate::models::test_support;

    #[test]
    fn upscales_with_installed_model() {
        if !test_support::enabled() {
            return;
        }
        test_support::init_runtime();
        let img = test_support::test_image();
        let out = test_support::out_dir();
        // 取 600x520 的一块：横向、纵向都跨越分块边界（512），边长也不是 4 的倍数。
        // 先放大到足够大再裁，保证裁出的尺寸准确。
        let crop = img
            .resize(1000, 1000, image::imageops::FilterType::Triangle)
            .crop_imm(20, 30, 600, 520);
        assert_eq!((crop.width(), crop.height()), (600, 520));
        crop.save(out.join("superres-input.png")).unwrap();
        let started = std::time::Instant::now();
        let up = upscale(
            &crop,
            SuperresModel::GeneralX4,
            &|f, m| println!("{f:.2} {m}"),
            &|| false,
        )
        .unwrap();
        assert_eq!(
            (up.width(), up.height()),
            (crop.width() * 4, crop.height() * 4)
        );
        up.save(out.join("superres-output.png")).unwrap();
        println!(
            "superres: {:?} ({}x{} -> {}x{})",
            started.elapsed(),
            crop.width(),
            crop.height(),
            up.width(),
            up.height()
        );
    }
}
