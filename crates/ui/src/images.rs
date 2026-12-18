//! 图片在 `image::DynamicImage` 与 GPUI 渲染图之间的转换，以及按扩展名判断文件类型。

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use anyhow::{Context as _, Result};
use gpui_kit::{App, AppContext as _, ClipboardEntry, Context, RenderImage};
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageFormat};
use smallvec::smallvec;

/// 大预览图的最大边长。更大的图先缩一份再上传纹理，免得占满显存。
pub const PREVIEW_EDGE: u32 = 1600;
/// 列表缩略图的最大边长。
pub const THUMB_EDGE: u32 = 128;

/// 文件按内容大致分成三类，首页投放区据此推荐可用的应用。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    Image,
    Audio,
    Other,
}

pub fn file_kind(path: &Path) -> FileKind {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return FileKind::Other;
    };
    let ext = ext.to_ascii_lowercase();
    const IMAGES: &[&str] = &["png", "jpg", "jpeg", "bmp", "gif", "webp", "tif", "tiff"];
    const AUDIO: &[&str] = &["wav", "mp3", "flac", "ogg", "m4a", "aac", "opus", "wma"];
    if IMAGES.contains(&ext.as_str()) {
        FileKind::Image
    } else if AUDIO.contains(&ext.as_str()) {
        FileKind::Audio
    } else {
        FileKind::Other
    }
}

/// 从磁盘读一张图。手机拍的照片会带上 EXIF 方向信息，这里按它摆正。
pub fn load_image(path: &Path) -> Result<DynamicImage> {
    let decoder = image::ImageReader::open(path)
        .with_context(|| format!("无法打开 {}", path.display()))?
        .into_decoder()
        .with_context(|| format!("无法解码 {}", path.display()))?;
    decode_oriented(decoder).with_context(|| format!("无法解码 {}", path.display()))
}

/// 解码并按 EXIF 方向摆正。方向信息挂在解码器上，得在解码前先读出来。
fn decode_oriented(mut decoder: impl ImageDecoder) -> Result<DynamicImage> {
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut image = DynamicImage::from_decoder(decoder)?;
    // 已经摆正的图不做任何变换，避免白白复制一遍像素。
    if orientation != Orientation::NoTransforms {
        image.apply_orientation(orientation);
    }
    Ok(image)
}

/// 转成 GPUI 能直接渲染的图，最长边不超过 `max_edge`。
/// GPUI 约定 BGRA 字节序，这里原地交换 R/B。
pub fn render_image(img: &DynamicImage, max_edge: u32) -> Arc<RenderImage> {
    frame_from_rgba(scaled(img, max_edge).to_rgba8())
}

/// 应用的猫头图标（仓库根目录的 `assets/logo.png`，和 exe、托盘用的是同一个），编进程序里，只解码一次。
/// 最长边 256 像素：首页按 72 逻辑像素显示，高分屏上也够清楚。
pub fn logo() -> Option<Arc<RenderImage>> {
    static LOGO: OnceLock<Option<Arc<RenderImage>>> = OnceLock::new();
    LOGO.get_or_init(|| {
        image::load_from_memory(include_bytes!("../../../assets/logo.png"))
            .ok()
            .map(|img| render_image(&img, 256))
    })
    .clone()
}

/// 同 [`render_image`]，但透明区域下面垫一层灰白棋盘格，让抠图结果里的透明部分看得出来。
/// 只影响显示；保存或复制时仍是带 alpha 通道的原图。
pub fn render_image_visible(img: &DynamicImage, max_edge: u32) -> Arc<RenderImage> {
    let scaled = scaled(img, max_edge).to_rgba8();
    if !has_transparency(img) {
        return frame_from_rgba(scaled);
    }
    const CELL: u32 = 10;
    let mut out =
        image::RgbaImage::from_pixel(scaled.width(), scaled.height(), image::Rgba([0, 0, 0, 0]));
    for (x, y, p) in scaled.enumerate_pixels() {
        let a = p[3] as u32;
        let shade = if ((x / CELL) + (y / CELL)) % 2 == 0 {
            255
        } else {
            204
        };
        let mut px = [0u8; 4];
        for c in 0..3 {
            px[c] = ((p[c] as u32 * a + shade * (255 - a) + 127) / 255) as u8;
        }
        px[3] = 255;
        out.put_pixel(x, y, image::Rgba(px));
    }
    frame_from_rgba(out)
}

fn scaled(img: &DynamicImage, max_edge: u32) -> DynamicImage {
    if img.width() > max_edge || img.height() > max_edge {
        img.resize(max_edge, max_edge, image::imageops::FilterType::Triangle)
    } else {
        img.clone()
    }
}

fn frame_from_rgba(rgba: image::RgbaImage) -> Arc<RenderImage> {
    let (w, h) = rgba.dimensions();
    let mut buf = rgba.into_raw();
    for px in buf.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    let frame =
        image::Frame::new(image::RgbaImage::from_raw(w, h, buf).expect("尺寸不变，缓冲区必然有效"));
    Arc::new(RenderImage::new(smallvec![frame]))
}

/// 图片里是否存在不完全不透明的像素。
pub fn has_transparency(img: &DynamicImage) -> bool {
    match img {
        DynamicImage::ImageRgba8(buf) => buf.pixels().any(|p| p[3] != 255),
        DynamicImage::ImageRgba16(buf) => buf.pixels().any(|p| p[3] != u16::MAX),
        DynamicImage::ImageRgba32F(buf) => buf.pixels().any(|p| p[3] != 1.0),
        _ => false,
    }
}

/// 剪贴板里的图片来源。
#[derive(Debug, Clone)]
pub enum ClipboardImage {
    /// 位图的编码字节（一般是 PNG）。
    Bytes(Vec<u8>),
    /// 复制进剪贴板的图片文件路径。
    Paths(Vec<PathBuf>),
}

/// 读剪贴板，看里面有没有图片：优先位图数据，其次是图片文件路径。
/// 读剪贴板必须在界面线程上做，解码留给 [`decode_source`]。
pub fn clipboard_image_source(cx: &App) -> Option<ClipboardImage> {
    let item = cx.read_from_clipboard()?;
    for entry in item.entries() {
        if let ClipboardEntry::Image(image) = entry {
            return Some(ClipboardImage::Bytes(image.bytes.clone()));
        }
    }
    for entry in item.entries() {
        if let ClipboardEntry::ExternalPaths(paths) = entry {
            let images: Vec<PathBuf> = paths
                .paths()
                .iter()
                .filter(|p| file_kind(p) == FileKind::Image)
                .cloned()
                .collect();
            if !images.is_empty() {
                return Some(ClipboardImage::Paths(images));
            }
        }
    }
    None
}

/// 在后台线程解码剪贴板图片，完成后把结果（解码失败为 `None`）交给 `apply`。
pub fn decode_source<V: 'static>(
    source: ClipboardImage,
    cx: &mut Context<V>,
    apply: impl FnOnce(&mut V, Option<DynamicImage>, &mut Context<V>) + 'static,
) {
    let task = cx.background_spawn(async move {
        match source {
            ClipboardImage::Bytes(bytes) => image::load_from_memory(&bytes).ok(),
            ClipboardImage::Paths(paths) => paths.first().and_then(|p| load_image(p).ok()),
        }
    });
    cx.spawn(async move |this, cx| {
        let image = task.await;
        let _ = this.update(cx, |page, cx| apply(page, image, cx));
    })
    .detach();
}

/// 把图片写进剪贴板（PNG 字节）。
pub fn copy_image_to_clipboard(img: &DynamicImage, cx: &mut App) -> Result<()> {
    let mut png = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut png), ImageFormat::Png)?;
    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_image(&gpui_kit::Image {
        format: gpui_kit::ImageFormat::Png,
        bytes: png,
        id: 0,
    }));
    Ok(())
}

/// 另存为 PNG。
pub fn save_png(img: &DynamicImage, path: &Path) -> Result<()> {
    img.save_with_format(path, ImageFormat::Png)
        .with_context(|| format!("无法写入 {}", path.display()))
}

/// 在系统文件管理器里显示这个文件或目录。调试开关 `MIAOCR_NO_REVEAL=1` 时什么都不做
/// （脚本验证对话里的「所在文件夹」时免得真的在用户屏幕上弹出资源管理器）。
pub fn reveal_path(path: &Path, cx: &App) {
    static DISABLED: OnceLock<bool> = OnceLock::new();
    let disabled = *DISABLED.get_or_init(|| std::env::var_os("MIAOCR_NO_REVEAL").is_some());
    if disabled || !path.exists() {
        return;
    }
    cx.reveal_path(path);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_files_by_extension() {
        assert_eq!(file_kind(Path::new("a.PNG")), FileKind::Image);
        assert_eq!(file_kind(Path::new("a.jpeg")), FileKind::Image);
        assert_eq!(file_kind(Path::new("a.mp3")), FileKind::Audio);
        assert_eq!(file_kind(Path::new("a.flac")), FileKind::Audio);
        assert_eq!(file_kind(Path::new("a.pdf")), FileKind::Other);
        assert_eq!(file_kind(Path::new("noext")), FileKind::Other);
    }
}
