//! 证件照：人像抠图 → 换底色 → 按规格裁切 →（可选）排版到相纸。
//!
//! 裁切靠人像主体在图里的位置来定，没有人脸检测：按主体的宽高比估计头部大小，
//! 把头顶放在照片顶部附近、水平居中。半身照最准；全身照只能近似。

use std::sync::OnceLock;

use anyhow::Result;
use image::imageops::{self, FilterType};
use image::{DynamicImage, Rgba, RgbaImage};
use vision::models::matting::{self, Background, MattingModel};

use crate::io::{CancelToken, ImagePayload, Input, Output, Progress};
use crate::{
    fail, param_bool, param_str, App, AppMeta, Category, Executor, InputKind, OutputKind, ParamDef,
    ParamSchema, Params,
};

/// 一种证件照规格，尺寸按毫米计。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PhotoSpec {
    pub id: &'static str,
    pub name: &'static str,
    pub width_mm: f32,
    pub height_mm: f32,
}

pub const SPECS: &[PhotoSpec] = &[
    PhotoSpec { id: "one", name: "一寸", width_mm: 25.0, height_mm: 35.0 },
    PhotoSpec { id: "small-two", name: "小二寸", width_mm: 35.0, height_mm: 45.0 },
    PhotoSpec { id: "two", name: "二寸", width_mm: 35.0, height_mm: 49.0 },
];

/// 按取值找规格；不认识的回落到一寸。
pub fn spec(id: &str) -> &'static PhotoSpec {
    SPECS.iter().find(|s| s.id == id).unwrap_or(&SPECS[0])
}

/// 冲印用的分辨率。
pub const DPI: f32 = 300.0;

pub fn mm_to_px(mm: f32) -> u32 {
    (mm * DPI / 25.4).round() as u32
}

/// 一张证件照的像素尺寸。
pub fn photo_pixels(spec: &PhotoSpec) -> (u32, u32) {
    (mm_to_px(spec.width_mm), mm_to_px(spec.height_mm))
}

/// 5 寸相纸（3R）：宽 × 高，毫米。排版时横放竖放都会试。
pub const SHEET_MM: (f32, f32) = (89.0, 127.0);
/// 相纸四周留白和照片之间的间隔（像素，300 dpi）。
pub const SHEET_MARGIN_PX: u32 = 36;
pub const SHEET_GAP_PX: u32 = 24;

/// 证件照常用的底色。
pub const BACKGROUNDS: &[(&str, &str, [u8; 3])] = &[
    ("blue", "蓝色（最常用）", [67, 142, 219]),
    ("white", "白色", [255, 255, 255]),
    ("red", "红色", [217, 0, 27]),
];

pub fn background_options() -> Vec<(String, String)> {
    BACKGROUNDS
        .iter()
        .map(|(id, name, _)| (id.to_string(), name.to_string()))
        .collect()
}

pub fn background_rgb(id: &str) -> [u8; 3] {
    BACKGROUNDS
        .iter()
        .find(|(key, _, _)| *key == id)
        .map(|(_, _, rgb)| *rgb)
        .unwrap_or(BACKGROUNDS[0].2)
}

/// 相纸上的排法。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SheetLayout {
    pub width: u32,
    pub height: u32,
    pub cols: u32,
    pub rows: u32,
    pub photo_w: u32,
    pub photo_h: u32,
    pub gap: u32,
    /// 网格左上角在相纸上的位置。
    pub start_x: u32,
    pub start_y: u32,
}

impl SheetLayout {
    pub fn count(&self) -> u32 {
        self.cols * self.rows
    }
}

/// 算一张相纸排得下几张：横放竖放都试，取放得多的那种（一样多就横放），网格居中。
/// 相纸太小放不下一张时，直接按单张照片的尺寸输出。
pub fn layout_sheet(photo_w: u32, photo_h: u32) -> SheetLayout {
    let (short, long) = (mm_to_px(SHEET_MM.0), mm_to_px(SHEET_MM.1));
    let margin = SHEET_MARGIN_PX;
    let gap = SHEET_GAP_PX;
    let mut best: Option<SheetLayout> = None;
    for (width, height) in [(long, short), (short, long)] {
        let cols = (width - 2 * margin + gap) / (photo_w + gap);
        let rows = (height - 2 * margin + gap) / (photo_h + gap);
        if cols == 0 || rows == 0 {
            continue;
        }
        if best.is_some_and(|b| b.count() >= cols * rows) {
            continue;
        }
        let grid_w = cols * photo_w + (cols - 1) * gap;
        let grid_h = rows * photo_h + (rows - 1) * gap;
        best = Some(SheetLayout {
            width,
            height,
            cols,
            rows,
            photo_w,
            photo_h,
            gap,
            start_x: (width - grid_w) / 2,
            start_y: (height - grid_h) / 2,
        });
    }
    best.unwrap_or(SheetLayout {
        width: photo_w,
        height: photo_h,
        cols: 1,
        rows: 1,
        photo_w,
        photo_h,
        gap: 0,
        start_x: 0,
        start_y: 0,
    })
}

/// 把同一条照片按排法铺满相纸（白底）。
pub fn render_sheet(photo: &RgbaImage, layout: &SheetLayout) -> RgbaImage {
    let mut sheet = RgbaImage::from_pixel(layout.width, layout.height, Rgba([255, 255, 255, 255]));
    for row in 0..layout.rows {
        for col in 0..layout.cols {
            let x = layout.start_x + col * (layout.photo_w + layout.gap);
            let y = layout.start_y + row * (layout.photo_h + layout.gap);
            imageops::replace(&mut sheet, photo, x as i64, y as i64);
        }
    }
    sheet
}

// ── 裁切 ───────────────────────────────────────────────────────────────────

/// 头顶到照片顶端的留白，占照片高度的比例。
const TOP_MARGIN: f32 = 0.08;
/// 头部（头顶到下巴）在照片里占的高度比例。
const HEAD_HEIGHT: f32 = 0.56;
/// 透明度不低于这个值的像素才算人像主体。
const ALPHA_THRESHOLD: u8 = 96;

/// 主体（不透明部分）的外接框：(左, 上, 宽, 高)。
fn subject_bbox(cut: &RgbaImage) -> Option<(u32, u32, u32, u32)> {
    let mut min_x = cut.width();
    let mut min_y = cut.height();
    let mut max_x = 0;
    let mut max_y = 0;
    let mut seen = false;
    for (x, y, pixel) in cut.enumerate_pixels() {
        if pixel[3] < ALPHA_THRESHOLD {
            continue;
        }
        seen = true;
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }
    seen.then(|| (min_x, min_y, max_x - min_x + 1, max_y - min_y + 1))
}

/// 按主体的宽高比（宽 / 高）估计头部占主体高度的比例。
/// 半身照主体很宽（肩膀撑开），全身照主体又高又窄，头大约只占七分之一。
fn head_fraction(aspect: f32) -> f32 {
    let t = ((aspect - 0.30) / (0.65 - 0.30)).clamp(0.0, 1.0);
    0.14 + t * (0.47 - 0.14)
}

/// 把抠好的人像放进一张证件照：头部大小和位置按规格来，其余部分由 `background` 垫底。
/// 抠图里找不到主体时，退回到把原图按比例裁满。
pub fn fit_portrait(
    original: &DynamicImage,
    cut: &RgbaImage,
    width: u32,
    height: u32,
    background: [u8; 3],
) -> RgbaImage {
    let Some((x, y, subject_w, subject_h)) = subject_bbox(cut) else {
        return cover(original, width, height, background);
    };
    let head = head_fraction(subject_w as f32 / subject_h as f32);
    let scale = HEAD_HEIGHT * height as f32 / (head * subject_h as f32);
    let scaled_w = ((cut.width() as f32 * scale).round() as u32).max(1);
    let scaled_h = ((cut.height() as f32 * scale).round() as u32).max(1);
    let scaled = resize_premultiplied(cut, scaled_w, scaled_h);
    // 主体水平居中，头顶留一小段空白
    let offset_x = width as f32 / 2.0 - (x as f32 + subject_w as f32 / 2.0) * scale;
    let offset_y = TOP_MARGIN * height as f32 - y as f32 * scale;
    blend_onto(&scaled, offset_x, offset_y, width, height, background)
}

/// 按比例缩放到刚好盖满，居中裁切。
fn cover(image: &DynamicImage, width: u32, height: u32, background: [u8; 3]) -> RgbaImage {
    let scale = (width as f32 / image.width() as f32).max(height as f32 / image.height() as f32);
    let scaled_w = ((image.width() as f32 * scale).round() as u32).max(width);
    let scaled_h = ((image.height() as f32 * scale).round() as u32).max(height);
    let scaled = resize_premultiplied(&image.to_rgba8(), scaled_w, scaled_h);
    blend_onto(
        &scaled,
        -(((scaled_w - width) / 2) as f32),
        -(((scaled_h - height) / 2) as f32),
        width,
        height,
        background,
    )
}

/// 缩放带透明通道的图：先把颜色乘上透明度再缩，免得透明像素的黑色把轮廓染出一圈灰边。
fn resize_premultiplied(img: &RgbaImage, width: u32, height: u32) -> RgbaImage {
    if img.width() == width && img.height() == height {
        return img.clone();
    }
    let pre = RgbaImage::from_fn(img.width(), img.height(), |x, y| {
        let p = img.get_pixel(x, y);
        let a = u32::from(p[3]);
        Rgba([
            ((u32::from(p[0]) * a + 127) / 255) as u8,
            ((u32::from(p[1]) * a + 127) / 255) as u8,
            ((u32::from(p[2]) * a + 127) / 255) as u8,
            p[3],
        ])
    });
    let small = imageops::resize(&pre, width, height, FilterType::Lanczos3);
    RgbaImage::from_fn(width, height, |x, y| {
        let p = small.get_pixel(x, y);
        let a = u32::from(p[3]);
        if a == 0 {
            return Rgba([0, 0, 0, 0]);
        }
        let mut out = [0u8; 4];
        for c in 0..3 {
            out[c] = ((u32::from(p[c]) * 255 + a / 2) / a).min(255) as u8;
        }
        out[3] = p[3];
        Rgba(out)
    })
}

/// 把 `fore` 按像素偏移叠在纯色底上，超出画布的部分丢掉。
fn blend_onto(
    fore: &RgbaImage,
    offset_x: f32,
    offset_y: f32,
    width: u32,
    height: u32,
    background: [u8; 3],
) -> RgbaImage {
    let mut out = RgbaImage::from_pixel(width, height, Rgba([background[0], background[1], background[2], 255]));
    let ox = offset_x.round() as i64;
    let oy = offset_y.round() as i64;
    for y in 0..fore.height() as i64 {
        let ty = y + oy;
        if ty < 0 || ty >= i64::from(height) {
            continue;
        }
        for x in 0..fore.width() as i64 {
            let tx = x + ox;
            if tx < 0 || tx >= i64::from(width) {
                continue;
            }
            let p = fore.get_pixel(x as u32, y as u32);
            let a = u32::from(p[3]);
            if a == 0 {
                continue;
            }
            let dst = out.get_pixel_mut(tx as u32, ty as u32);
            for c in 0..3 {
                dst[c] = ((u32::from(p[c]) * a + u32::from(dst[c]) * (255 - a) + 127) / 255) as u8;
            }
        }
    }
    out
}

// ── 应用 ───────────────────────────────────────────────────────────────────

pub struct IdPhotoApp;

impl App for IdPhotoApp {
    fn meta(&self) -> &AppMeta {
        static META: OnceLock<AppMeta> = OnceLock::new();
        META.get_or_init(|| AppMeta {
            id: "idphoto",
            name: "证件照",
            category: Category::Composite,
            icon: "id-card",
            description: "人像换成证件照底色，按一寸 / 二寸裁切并排版到相纸，可以直接打印",
            input_kinds: &[InputKind::Image],
            output_kinds: &[OutputKind::Image],
            packs: &["matting-isnet", "matting-u2netp"],
            params: ParamSchema {
                defs: vec![
                    ParamDef::Select {
                        key: "spec".into(),
                        label: "规格".into(),
                        options: SPECS.iter().map(|s| (s.id.to_string(), s.name.to_string())).collect(),
                        default: SPECS[0].id.to_string(),
                    },
                    ParamDef::Select {
                        key: "background".into(),
                        label: "底色".into(),
                        options: background_options(),
                        default: BACKGROUNDS[0].0.to_string(),
                    },
                    ParamDef::Switch {
                        key: "sheet".into(),
                        label: "排版到相纸".into(),
                        default: true,
                    },
                    ParamDef::Select {
                        key: "model".into(),
                        label: "抠图模型".into(),
                        options: vec![
                            ("isnet".into(), "IS-Net（通用，推荐）".into()),
                            ("u2netp".into(), "U²-Netp（轻量，快速）".into()),
                        ],
                        default: "isnet".into(),
                    },
                ],
            },
            executor: Executor::Pool,
        })
    }

    fn required_packs(&self, params: &Params) -> Vec<&'static str> {
        vec![MattingModel::from_id(param_str(params, "model", "isnet"))
            .unwrap_or(MattingModel::Isnet)
            .pack()]
    }

    fn run(
        &self,
        input: Input,
        params: &Params,
        progress: &dyn Progress,
        cancel: &CancelToken,
    ) -> Result<Output> {
        let ImagePayload { image, source } = input.into_image()?;
        let model = MattingModel::from_id(param_str(params, "model", "isnet")).unwrap_or(MattingModel::Isnet);
        let background = match Background::from_id(param_str(params, "background", "blue")) {
            Background::Color(rgb) => rgb,
            Background::Transparent => background_rgb("blue"),
        };

        progress.report(0.02, "正在抠出人像");
        let cut = matting::remove_background(
            &image,
            model,
            &|fraction, message| progress.report(0.02 + 0.8 * fraction, message),
            &|| cancel.is_cancelled(),
        )
        .map_err(|e| fail(e, cancel))?;

        progress.report(0.88, "正在裁切排版");
        let (photo_w, photo_h) = photo_pixels(spec(param_str(params, "spec", "one")));
        let photo = fit_portrait(&image, &cut, photo_w, photo_h, background);
        let result = if param_bool(params, "sheet", true) {
            render_sheet(&photo, &layout_sheet(photo_w, photo_h))
        } else {
            photo
        };
        progress.report(1.0, "完成");
        Ok(Output::Image(ImagePayload {
            image: DynamicImage::ImageRgba8(result),
            source,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn photo_sizes_match_the_standard_at_300_dpi() {
        assert_eq!(photo_pixels(spec("one")), (295, 413));
        assert_eq!(photo_pixels(spec("small-two")), (413, 531));
        assert_eq!(photo_pixels(spec("two")), (413, 579));
        assert_eq!(spec("unknown").id, "one");
    }

    /// 相纸横竖都试：一寸 8 张以上，二寸在竖放的相纸上排得更多。
    #[test]
    fn sheet_layout_tries_both_orientations() {
        let (w, h) = (mm_to_px(SHEET_MM.1), mm_to_px(SHEET_MM.0));
        assert_eq!((w, h), (1500, 1051));
        let one = layout_sheet(295, 413);
        assert!(one.count() >= 8, "一寸只排下 {} 张", one.count());
        let two = layout_sheet(413, 579);
        assert_eq!((two.cols, two.rows), (2, 2));
        assert!(two.height > two.width, "二寸应该在竖放的相纸上");
        let small_two = layout_sheet(413, 531);
        assert_eq!((small_two.cols, small_two.rows), (2, 2));
        // 网格不能越出相纸
        for layout in [one, two, small_two] {
            let right = layout.start_x + layout.cols * layout.photo_w + (layout.cols - 1) * layout.gap;
            let bottom = layout.start_y + layout.rows * layout.photo_h + (layout.rows - 1) * layout.gap;
            assert!(right <= layout.width && bottom <= layout.height, "{layout:?}");
        }
    }

    /// 相纸比照片还小的时候按单张输出，不能算出 0 列。
    #[test]
    fn oversized_photo_falls_back_to_single() {
        let layout = layout_sheet(4000, 3000);
        assert_eq!((layout.cols, layout.rows), (1, 1));
        assert_eq!((layout.width, layout.height), (4000, 3000));
    }

    #[test]
    fn sheet_is_filled_with_copies() {
        let layout = SheetLayout {
            width: 300,
            height: 200,
            cols: 3,
            rows: 2,
            photo_w: 80,
            photo_h: 80,
            gap: 10,
            start_x: 15,
            start_y: 10,
        };
        let photo = RgbaImage::from_pixel(80, 80, Rgba([10, 20, 30, 255]));
        let sheet = render_sheet(&photo, &layout);
        assert_eq!(*sheet.get_pixel(16, 11), Rgba([10, 20, 30, 255]));
        assert_eq!(*sheet.get_pixel(296, 11), Rgba([255, 255, 255, 255]));
        assert_eq!(*sheet.get_pixel(100, 100), Rgba([255, 255, 255, 255])); // 间隔里是白底
    }

    fn cutout(width: u32, height: u32, subject: (u32, u32, u32, u32)) -> RgbaImage {
        let mut img = RgbaImage::from_pixel(width, height, Rgba([0, 0, 0, 0]));
        let (x, y, w, h) = subject;
        for py in y..y + h {
            for px in x..x + w {
                img.put_pixel(px, py, Rgba([200, 150, 120, 255]));
            }
        }
        img
    }

    /// 半身照：主体居中，头顶上方留一小段空白，四角是底色。
    #[test]
    fn portrait_is_centered_with_margin_above_the_head() {
        // 800×1000 的原图，主体（肩宽 500，高 700）在中间
        let cut = cutout(800, 1000, (150, 150, 500, 700));
        let (w, h) = photo_pixels(spec("one"));
        let photo = fit_portrait(&DynamicImage::new_rgba8(8, 8), &cut, w, h, [67, 142, 219]);
        assert_eq!(photo.dimensions(), (w, h));
        // 上方两个角是底色（肩膀以下会被身体占满，这是正常的）
        assert_eq!(*photo.get_pixel(0, 0), Rgba([67, 142, 219, 255]));
        assert_eq!(*photo.get_pixel(w - 1, 0), Rgba([67, 142, 219, 255]));
        // 主体最上面一行的位置 ≈ 8% 高度；左右对称
        let first_row = (0..h)
            .find(|y| photo.get_pixel(w / 2, *y)[3] == 255 && photo.get_pixel(w / 2, *y)[0] != 67)
            .unwrap();
        assert!((first_row as i64 - (0.08 * h as f32) as i64).abs() <= 3, "头顶在第 {first_row} 行");
        let left = (0..w).find(|x| photo.get_pixel(*x, first_row + 5)[2] != 219).unwrap();
        let right = (0..w).rev().find(|x| photo.get_pixel(*x, first_row + 5)[2] != 219).unwrap();
        assert!((left as i64 - (w - 1 - right) as i64).abs() <= 4, "左边 {left}，右边 {right}");
    }

    /// 抠图里没有主体时，退回原图按比例裁满，而不是输出一张空白的底色。
    #[test]
    fn no_subject_falls_back_to_the_original_image() {
        let empty = RgbaImage::from_pixel(100, 100, Rgba([0, 0, 0, 0]));
        let original = DynamicImage::ImageRgba8(RgbaImage::from_pixel(400, 200, Rgba([255, 0, 0, 255])));
        let photo = fit_portrait(&original, &empty, 295, 413, [0, 0, 255]);
        assert_eq!(*photo.get_pixel(10, 10), Rgba([255, 0, 0, 255]));
    }

    #[test]
    fn head_estimate_follows_build() {
        // 又高又窄的全身照，头只占一小部分；宽的半身照，头接近一半
        assert!((head_fraction(0.2) - 0.14).abs() < 1e-4);
        assert!((head_fraction(0.8) - 0.47).abs() < 1e-4);
        assert!(head_fraction(0.45) > head_fraction(0.3));
    }

    #[test]
    fn background_lookup_falls_back_to_blue() {
        assert_eq!(background_rgb("white"), [255, 255, 255]);
        assert_eq!(background_rgb("nope"), [67, 142, 219]);
    }

    /// 缺哪个模型包只取决于选的抠图模型。
    #[test]
    fn required_pack_follows_the_matting_model() {
        let app = IdPhotoApp;
        let params = app.meta().params.normalize(
            &serde_json::from_value(serde_json::json!({ "model": "u2netp" })).unwrap(),
        );
        assert_eq!(app.required_packs(&params), vec!["matting-u2netp"]);
    }
}
