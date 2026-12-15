//! 图像预处理：缩放、通道重排、归一化。视觉模型送进网络前的那几步都在这里。

use image::{imageops::FilterType, DynamicImage};

/// 缩放到指定尺寸，返回 HWC 排列的 RGB 字节（丢弃 alpha）。
pub fn resize_rgb(img: &DynamicImage, width: u32, height: u32, filter: FilterType) -> Vec<u8> {
    if img.width() == width && img.height() == height {
        img.to_rgb8().into_raw()
    } else {
        img.resize_exact(width, height, filter).to_rgb8().into_raw()
    }
}

/// 缩放到指定尺寸，返回 HWC 排列的单通道字节（丢弃 alpha）。
pub fn resize_gray(img: &DynamicImage, width: u32, height: u32, filter: FilterType) -> Vec<u8> {
    if img.width() == width && img.height() == height {
        img.to_luma8().into_raw()
    } else {
        img.resize_exact(width, height, filter)
            .to_luma8()
            .into_raw()
    }
}

/// 缩放到指定尺寸，返回 HWC 排列的 BGR 字节（丢弃 alpha）。有些模型按 BGR 训练。
pub fn resize_bgr(img: &DynamicImage, width: u32, height: u32, filter: FilterType) -> Vec<u8> {
    let mut rgb = resize_rgb(img, width, height, filter);
    for px in rgb.chunks_exact_mut(3) {
        px.swap(0, 2);
    }
    rgb
}

/// RGB 字节（HWC，每像素 3 字节）转成 CHW 的 f32，并按通道归一化：
/// `(x / scale - mean) / std`。
pub fn rgb_to_chw_normalized(rgb: &[u8], mean: [f32; 3], std: [f32; 3], scale: f32) -> Vec<f32> {
    let pixels = rgb.len() / 3;
    let mut out = vec![0f32; rgb.len()];
    for p in 0..pixels {
        for c in 0..3 {
            out[c * pixels + p] = (rgb[p * 3 + c] as f32 / scale - mean[c]) / std[c];
        }
    }
    out
}

/// RGB 字节（HWC）转成 CHW 的 f32，数值范围保持在 `[0, 1]`。
pub fn rgb_to_chw_f32(rgb: &[u8]) -> Vec<f32> {
    rgb_to_chw_normalized(rgb, [0.0; 3], [1.0; 3], 255.0)
}

/// RGB 字节（HWC）转成 CHW 的 f32，数值范围映射到 `[-1, 1]`。
pub fn rgb_to_chw_pm1(rgb: &[u8]) -> Vec<f32> {
    rgb_to_chw_normalized(rgb, [0.5; 3], [0.5; 3], 255.0)
}

/// 灰度字节（HW）转成 f32，范围 `[0, 1]`。
pub fn gray_to_f32(gray: &[u8]) -> Vec<f32> {
    gray.iter().map(|&v| v as f32 / 255.0).collect()
}

/// CHW 的 f32（范围 `[0, 1]`）转回 RGB 字节（HWC）。越界值会被截断。
pub fn chw_f32_to_rgb(chw: &[f32], channels: usize) -> Vec<u8> {
    let pixels = chw.len() / channels.max(1);
    let mut out = vec![0u8; pixels * channels];
    for p in 0..pixels {
        for c in 0..channels {
            let v = chw[c * pixels + p].clamp(0.0, 1.0);
            out[p * channels + c] = (v * 255.0 + 0.5) as u8;
        }
    }
    out
}

/// ImageNet 的均值与标准差，很多视觉模型用它做归一化。
pub const IMAGENET_MEAN: [f32; 3] = [0.485, 0.456, 0.406];
pub const IMAGENET_STD: [f32; 3] = [0.229, 0.224, 0.225];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hwc_to_chw_reorders_channels() {
        // 两个像素：(R0 G0 B0) (R1 G1 B1)
        let rgb: [u8; 6] = [10, 20, 30, 40, 50, 60];
        let chw = rgb_to_chw_f32(&rgb);
        assert_eq!(chw.len(), 6);
        assert!((chw[0] - 10.0 / 255.0).abs() < 1e-6);
        assert!((chw[1] - 40.0 / 255.0).abs() < 1e-6);
        assert!((chw[2] - 20.0 / 255.0).abs() < 1e-6);
        assert!((chw[5] - 60.0 / 255.0).abs() < 1e-6);
    }

    #[test]
    fn pm1_maps_255_to_one() {
        // R=255、G=128、B=0 映射到 [1, ≈0, -1]。
        let chw = rgb_to_chw_pm1(&[255, 128, 0]);
        assert!((chw[0] - 1.0).abs() < 1e-4);
        assert!(chw[1].abs() < 0.01);
        assert!((chw[2] + 1.0).abs() < 1e-4);
    }

    #[test]
    fn normalized_uses_mean_and_std() {
        let chw = rgb_to_chw_normalized(&[255, 255, 255], IMAGENET_MEAN, IMAGENET_STD, 255.0);
        assert!((chw[0] - (1.0 - 0.485) / 0.229).abs() < 1e-4);
    }

    #[test]
    fn chw_to_rgb_round_trips() {
        let rgb: Vec<u8> = (0..255 * 3).map(|i| (i % 256) as u8).collect();
        let chw = rgb_to_chw_f32(&rgb);
        let back = chw_f32_to_rgb(&chw, 3);
        assert_eq!(back, rgb);
    }

    #[test]
    fn resize_keeps_requested_size() {
        let img = DynamicImage::new_rgb8(8, 4);
        let out = resize_rgb(&img, 16, 16, FilterType::CatmullRom);
        assert_eq!(out.len(), 16 * 16 * 3);
        let same = resize_rgb(&img, 8, 4, FilterType::CatmullRom);
        assert_eq!(same.len(), 8 * 4 * 3);
    }
}
