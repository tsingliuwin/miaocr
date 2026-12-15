//! 屏幕截图 + OCR 统一分发入口，以及对已有图片做识别的入口。

use anyhow::Result;
use image::imageops::FilterType;
use screenshots::Screen;

#[cfg(target_os = "windows")]
use windows::{
    Graphics::Imaging::{BitmapAlphaMode, BitmapPixelFormat, SoftwareBitmap},
    Globalization::Language,
    Media::Ocr::OcrEngine,
    Storage::Streams::Buffer,
    Win32::System::WinRT::IBufferByteAccess,
    core::{HSTRING, Interface},
};

use crate::engines::{clear_engines_except, ocr_oar_ocr, ocr_ocr_rs, ocr_paddle, ocr_rapid};
use crate::native::ocr_baidu_aistudio;
use crate::{binarize_bgra, ocr_tesseract, BackendType};

/// 百度 AI Studio 云端 OCR 的参数。
#[derive(Debug, Clone, Default)]
pub struct BaiduOptions<'a> {
    pub token: &'a str,
    pub model: &'a str,
    pub use_orientation: bool,
    pub use_unwarping: bool,
    pub use_chart: bool,
}

/// 自动挑选本机已装好的最佳本地 OCR 引擎，顺序是 PP-OCRv6、PP-OCRv5、系统原生。
pub fn best_local_backend() -> BackendType {
    if crate::detect_oar_ocr() {
        return BackendType::OarOcr;
    }
    if crate::detect_ocr_rs() {
        return BackendType::OcrRs;
    }
    if cfg!(target_os = "macos") {
        return BackendType::MacNative;
    }
    BackendType::WindowsNative
}

/// 识别一张已有的图片（拖进来的文件、剪贴板里的截图等）。
pub fn ocr_image(img: &image::DynamicImage, backend: BackendType) -> Result<String> {
    ocr_image_with(img, backend, &BaiduOptions::default())
}

/// RGBA 图片转 BGRA 字节。两边都小于 500x400 的小图放大 2 倍，提高识别精度。
fn to_bgra(img: &image::DynamicImage) -> (Vec<u8>, u32, u32) {
    let rgba = if img.width() < 500 && img.height() < 400 {
        img.resize_exact(img.width() * 2, img.height() * 2, FilterType::CatmullRom)
            .to_rgba8()
    } else {
        img.to_rgba8()
    };
    let (width, height) = (rgba.width(), rgba.height());
    let mut bytes = rgba.into_raw();
    for px in bytes.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    (bytes, width, height)
}

/// 识别一张已有的图片，并带上云端引擎的参数。
pub fn ocr_image_with(
    img: &image::DynamicImage,
    backend: BackendType,
    baidu: &BaiduOptions<'_>,
) -> Result<String> {
    let (bgra, width, height) = to_bgra(img);
    ocr_bgra(bgra, width, height, backend, baidu)
}

/// 截取一块屏幕区域，返回 RGBA 图片。坐标和尺寸都是物理像素。
/// 调用方应把它放在后台线程上跑：截屏是阻塞调用。
pub fn capture_region(x: i32, y: i32, width: u32, height: u32) -> Result<image::DynamicImage> {
    let screens = Screen::all()?;
    if screens.is_empty() {
        return Err(anyhow::anyhow!("未检测到任何活动屏幕"));
    }
    let center_x = x + (width as i32) / 2;
    let center_y = y + (height as i32) / 2;

    // Find the screen containing this center point
    let screen = screens
        .iter()
        .find(|s| {
            let info = s.display_info;
            center_x >= info.x
                && center_x < info.x + info.width as i32
                && center_y >= info.y
                && center_y < info.y + info.height as i32
        })
        .unwrap_or(&screens[0]);

    let info = screen.display_info;
    let local_x = (x - info.x).max(0);
    let local_y = (y - info.y).max(0);

    // Clamp width and height to fit inside the screen boundaries
    let capture_width = width.min((info.width as i32 - local_x).max(0) as u32);
    let capture_height = height.min((info.height as i32 - local_y).max(0) as u32);

    if capture_width == 0 || capture_height == 0 {
        return Err(anyhow::anyhow!("SCREEN_REGION_EMPTY"));
    }

    let captured = screen
        .capture_area(local_x, local_y, capture_width, capture_height)
        .map_err(|e| anyhow::anyhow!("SCREEN_CAPTURE_FAILED: {}", e))?;
    let buffer = image::ImageBuffer::<image::Rgba<u8>, _>::from_raw(
        captured.width(),
        captured.height(),
        captured.into_raw(),
    )
    .ok_or_else(|| anyhow::anyhow!("Failed to create image buffer"))?;
    Ok(image::DynamicImage::ImageRgba8(buffer))
}

/// 截取指定屏幕区域并调用所选 OCR 引擎识别，返回文本。
pub fn ocr_region(
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    backend: BackendType,
    baidu_token: &str,
    baidu_model: &str,
    baidu_use_orientation: bool,
    baidu_use_unwarping: bool,
    baidu_use_chart: bool,
) -> Result<String> {
    let img = match capture_region(x, y, width, height) {
        Ok(img) => img,
        // 选区完全落在屏幕之外：没有内容可识别，不算失败。
        Err(e) if e.to_string().contains("SCREEN_REGION_EMPTY") => return Ok(String::new()),
        Err(e) => return Err(e),
    };
    let (bgra, final_width, final_height) = to_bgra(&img);

    ocr_bgra(
        bgra,
        final_width,
        final_height,
        backend,
        &BaiduOptions {
            token: baidu_token,
            model: baidu_model,
            use_orientation: baidu_use_orientation,
            use_unwarping: baidu_use_unwarping,
            use_chart: baidu_use_chart,
        },
    )
}

/// 对一张 BGRA 图纸调用所选引擎识别。屏幕选区和文件图片最终都走这里。
pub fn ocr_bgra(
    mut bgra: Vec<u8>,
    width: u32,
    height: u32,
    backend: BackendType,
    baidu: &BaiduOptions<'_>,
) -> Result<String> {
    // 仅对 WindowsNative 和 Tesseract 应用二值化预处理（深度学习模型直接基于原图推理效果更好）
    if backend == BackendType::WindowsNative || backend == BackendType::Tesseract {
        binarize_bgra(&mut bgra);
    }

    clear_engines_except(backend);

    // 系统原生与 Tesseract 的输出里常有多余空格和空行，统一收拾一下。
    let clean = |text: String| -> String {
        text.lines()
            .map(|l: &str| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    };

    match backend {
        BackendType::WindowsNative => {
            #[cfg(target_os = "windows")]
            {
                let bitmap = SoftwareBitmap::CreateWithAlpha(
                    BitmapPixelFormat::Bgra8,
                    width as i32,
                    height as i32,
                    BitmapAlphaMode::Premultiplied,
                )?;

                let buf = Buffer::Create(bgra.len() as u32)?;
                buf.SetLength(bgra.len() as u32)?;
                unsafe {
                    let byte_access: IBufferByteAccess = buf.cast()?;
                    let data = std::slice::from_raw_parts_mut(byte_access.Buffer()?, bgra.len());
                    data.copy_from_slice(&bgra);
                }
                bitmap.CopyFromBuffer(&buf)?;

                let lang = Language::CreateLanguage(&HSTRING::from("zh-CN"))?;

                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| {
                    if let Ok(supported) = OcrEngine::IsLanguageSupported(&lang) {
                        crate::log(&format!("Windows OCR 'zh-CN' 支持情况: {}", supported));
                    }
                    if let Ok(engine) = OcrEngine::TryCreateFromLanguage(&lang) {
                        if let Ok(rec_lang) = engine.RecognizerLanguage() {
                            if let Ok(tag) = rec_lang.LanguageTag() {
                                crate::log(&format!("当前实际使用的 OCR 语言: {}", tag));
                            }
                        }
                    }
                });

                let engine = OcrEngine::TryCreateFromLanguage(&lang)?;
                let result = engine.RecognizeAsync(&bitmap)?.get()?;
                let text = result.Text()?.to_string();

                // Windows 原生引擎会在汉字之间插空格，这里去掉。
                let no_spaces: String = text
                    .lines()
                    .map(|l: &str| l.replace(' ', ""))
                    .collect::<Vec<_>>()
                    .join("\n");
                Ok(no_spaces)
            }
            #[cfg(not(target_os = "windows"))]
            {
                Err(anyhow::anyhow!("Windows 原生 OCR 仅支持 Windows 系统"))
            }
        }
        BackendType::MacNative => {
            #[cfg(target_os = "macos")]
            {
                Ok(clean(crate::native::ocr_mac_native(
                    &bgra, width, height,
                )?))
            }
            #[cfg(not(target_os = "macos"))]
            {
                Err(anyhow::anyhow!("macOS 原生 OCR 仅支持 macOS 系统"))
            }
        }
        BackendType::Tesseract => Ok(clean(ocr_tesseract(&bgra, width, height)?)),
        BackendType::PaddleOcr => Ok(clean(ocr_paddle(&bgra, width, height)?)),
        BackendType::RapidOcr => Ok(clean(ocr_rapid(&bgra, width, height)?)),
        BackendType::BaiduAiStudio => ocr_baidu_aistudio(
            &bgra,
            width,
            height,
            baidu.token,
            baidu.model,
            baidu.use_orientation,
            baidu.use_unwarping,
            baidu.use_chart,
        ),
        BackendType::OcrRs => Ok(clean(ocr_ocr_rs(&bgra, width, height)?)),
        BackendType::OarOcr => Ok(clean(ocr_oar_ocr(&bgra, width, height)?)),
    }
}
