//! 表格识别：SLANet-plus 找出表格的结构和每个单元格的位置，
//! 再用现有的文字识别读出各个单元格的内容，拼成表格。
//!
//! 模型输入 `1×3×488×488`（BGR 通道、ImageNet 归一化，右侧和下方补 0），输出两路：
//! 每个时间步一个单元格位置（四个角点，共 8 个数，相对 488×488 的画布归一化）
//! 和一组结构标记的概率（如 `<tr>`、`<td>`、`colspan="2"`）。

use anyhow::{anyhow, Context, Result};
use image::imageops::FilterType;
use image::{DynamicImage, Rgb, RgbImage};

use super::{CancelFn, ProgressFn};

/// 模型输入的画布边长。
const SIZE: u32 = 488;
/// 结构标记的类别数：48 个表格标记，加上起始和结束标记。
const TOKENS: usize = 50;
/// 结束标记：出现后后面的时间步都不再看。
const END: usize = 49;
/// `<tr>`、`<td`（后面可以跟跨度属性）、`<td></td>`（不带属性的单元格）。
const ROW: usize = 5;
const CELL_OPEN: usize = 7;
const CELL_EMPTY: usize = 48;
/// ` colspan="2"` 到 ` colspan="20"`，以及 ` rowspan="2"` 到 ` rowspan="20"` 的编号范围。
const COLSPAN: std::ops::RangeInclusive<usize> = 10..=28;
const ROWSPAN: std::ops::RangeInclusive<usize> = 29..=47;

/// 表格里的一个单元格。位置是原图上的像素坐标（左上角和右下角）。
#[derive(Debug, Clone)]
pub struct Cell {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
    pub rowspan: u32,
    pub colspan: u32,
    pub text: String,
    /// 单元格里是否有内容（文字或边框线）。表格外的空白处偶尔会被多认出一个单元格，
    /// 靠这个标记把它和表格里真正的空单元格区分开。
    ink: bool,
}

/// 表格的一行。
#[derive(Debug, Clone)]
pub struct Row {
    /// 是否在表头（`<thead>`）里。
    pub header: bool,
    pub cells: Vec<Cell>,
}

/// 识别出的表格。
#[derive(Debug, Clone)]
pub struct Table {
    pub rows: Vec<Row>,
}

/// 把图片里的表格识别出来：先分析结构，再逐个单元格读取文字。
pub fn recognize(
    img: &DynamicImage,
    progress: ProgressFn<'_>,
    cancel: CancelFn<'_>,
) -> Result<Table> {
    super::check_cancel(cancel)?;
    progress(0.05, "分析表格结构…");
    let (data, ratio) = prepare(img);
    let outputs = {
        let mut session = infer::SessionCache::global()
            .load(&super::pack_file("table/slanet_plus.onnx"))
            .context("加载表格识别模型失败")?;
        infer::guarded(|| {
            infer::run_multi(
                &mut session,
                "x",
                vec![1, 3, SIZE as i64, SIZE as i64],
                data,
                &[0, 1],
            )
        })??
    };
    let (boxes, structure) = (&outputs[0].1, &outputs[1].1);
    let steps = structure.len() / TOKENS;
    if steps == 0 || boxes.len() < steps * 8 {
        return Err(anyhow!("表格识别模型的输出尺寸不对"));
    }
    let mut table = Table {
        rows: parse(&structure[..steps * TOKENS], &boxes[..steps * 8], ratio),
    };
    if table.rows.is_empty() {
        return Err(anyhow!("没有在图片里找到表格"));
    }
    tighten_boxes(&mut table);

    read_cells(&mut table, img, progress, cancel)?;
    drop_cells_outside_table(&mut table);
    repair_colspans(&mut table);
    Ok(table)
}

/// 补上漏掉的跨列标记。模型偶尔会把一个横跨几列的单元格认成普通单元格，
/// 这一行的列数就比别的行少。如果这一行恰好只有一个明显偏宽、却没有标跨列的单元格，
/// 就把缺少的列数补到它的跨列数上。
fn repair_colspans(table: &mut Table) {
    let counts: Vec<usize> = table.grid().iter().map(|row| row.len()).collect();
    let Some(&widest) = counts.iter().max() else {
        return;
    };
    let mut widths: Vec<f32> = table
        .rows
        .iter()
        .flat_map(|row| row.cells.iter())
        .map(|cell| cell.x1 - cell.x0)
        .collect();
    widths.sort_unstable_by(|a, b| a.partial_cmp(b).unwrap());
    let median = widths[widths.len() / 2];
    for (row, &count) in table.rows.iter_mut().zip(&counts) {
        if count >= widest {
            continue;
        }
        let wide: Vec<usize> = row
            .cells
            .iter()
            .enumerate()
            .filter(|(_, cell)| cell.colspan == 1 && cell.x1 - cell.x0 >= median * 1.5)
            .map(|(index, _)| index)
            .collect();
        // 只在确实有一个偏宽的单元格可以解释缺少的列时才补。
        if let [only] = wide[..] {
            row.cells[only].colspan = 1 + (widest - count) as u32;
        }
    }
}

/// 把图片缩放并补齐到 488×488，返回模型的输入张量数据和缩放比例。
fn prepare(img: &DynamicImage) -> (Vec<f32>, f32) {
    let (width, height) = (img.width(), img.height());
    let ratio = SIZE as f32 / width.max(height) as f32;
    let (nw, nh) = (
        ((width as f32 * ratio).round() as u32).clamp(1, SIZE),
        ((height as f32 * ratio).round() as u32).clamp(1, SIZE),
    );
    let resized = img.resize_exact(nw, nh, FilterType::Triangle);
    // 模型按 BGR 通道、ImageNet 均值与标准差归一化，再补零到 488×488。
    let bgr = infer::resize_bgr(&resized, nw, nh, FilterType::Triangle);
    let mut data = vec![0f32; (3 * SIZE * SIZE) as usize];
    let plane = (SIZE * SIZE) as usize;
    for (i, v) in bgr.iter().enumerate() {
        let pixel = i / 3;
        let channel = i % 3;
        data[channel * plane + pixel] =
            (*v as f32 / 255.0 - infer::IMAGENET_MEAN[channel]) / infer::IMAGENET_STD[channel];
    }
    (data, ratio)
}

/// 解读模型的输出：每个时间步取概率最大的结构标记，遇到结束标记就停；
/// 单元格标记所在的时间步同时给出这个单元格的位置。
///
/// 编号与 PaddleOCR 加载字典的方式一致：48 个表格标记前面加一个起始标记，
/// 后面加一个结束标记，并且用 `<td></td>` 取代原来的 `<td>`。
fn parse(structure: &[f32], boxes: &[f32], ratio: f32) -> Vec<Row> {
    let mut rows: Vec<Row> = Vec::new();
    let mut header = false;
    for step in 0..structure.len() / TOKENS {
        let Some(id) = infer::argmax(&structure[step * TOKENS..step * TOKENS + TOKENS]) else {
            continue;
        };
        if step > 0 && id == END {
            break;
        }
        if id == 1 {
            // `<thead>`
            header = true;
        } else if id == 2 {
            // `</thead>`
            header = false;
        } else if id == ROW {
            rows.push(Row {
                header,
                cells: Vec::new(),
            });
        } else if id == CELL_OPEN || id == CELL_EMPTY {
            let [x0, y0, x1, y1] = cell_box(&boxes[step * 8..step * 8 + 8], ratio);
            let cell = Cell {
                x0,
                y0,
                x1,
                y1,
                rowspan: 1,
                colspan: 1,
                text: String::new(),
                ink: false,
            };
            match rows.last_mut() {
                Some(row) => row.cells.push(cell),
                // 结构不完整时（单元格出现在行外面），补一行来放它。
                None => rows.push(Row {
                    header,
                    cells: vec![cell],
                }),
            }
        } else if let Some(cell) = rows.last_mut().and_then(|row| row.cells.last_mut()) {
            // 跨度属性跟在 `<td` 的后面，记到最近开始的那个单元格上。
            if COLSPAN.contains(&id) {
                cell.colspan = (id - COLSPAN.start() + 2) as u32;
            } else if ROWSPAN.contains(&id) {
                cell.rowspan = (id - ROWSPAN.start() + 2) as u32;
            }
        }
    }
    rows
}

/// 把一个时间步的 8 个数（四个角点，相对画布归一化）换算成原图上的外接矩形。
fn cell_box(values: &[f32], ratio: f32) -> [f32; 4] {
    let scale = SIZE as f32 / ratio;
    let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for point in values.chunks_exact(2) {
        x0 = x0.min(point[0]);
        y0 = y0.min(point[1]);
        x1 = x1.max(point[0]);
        y1 = y1.max(point[1]);
    }
    [x0 * scale, y0 * scale, x1 * scale, y1 * scale]
}

/// 逐个单元格读取文字。
fn read_cells(
    table: &mut Table,
    img: &DynamicImage,
    progress: ProgressFn<'_>,
    cancel: CancelFn<'_>,
) -> Result<()> {
    let backend = crate::best_local_backend();
    let rgb = img.to_rgb8();
    let total: usize = table.rows.iter().map(|row| row.cells.len()).sum();
    let mut done = 0usize;
    for row in &mut table.rows {
        for cell in &mut row.cells {
            super::check_cancel(cancel)?;
            done += 1;
            progress(
                0.1 + 0.9 * done as f32 / total.max(1) as f32,
                &format!("读取单元格… {done}/{total}"),
            );
            let Some(crop) = crop_cell(&rgb, cell, WIDE_MARGIN) else {
                continue;
            };
            cell.ink = has_ink(&crop);
            if !cell.ink {
                continue;
            }
            // 单个单元格读不出来不影响整张表，留空即可。
            if let Ok(text) = crate::ocr_image(&DynamicImage::ImageRgb8(crop), backend) {
                cell.text = text.trim().to_string();
            }
            // 有内容却没读出文字：多半是检测模型在这块小图上漏检了。
            // 单元格的位置是已知的，可以把内容直接当作一行文字交给识别模型。
            if cell.text.is_empty() && backend == crate::BackendType::OarOcr {
                if let Some(tight) = crop_cell(&rgb, cell, TIGHT_MARGIN) {
                    if let Ok(text) = crate::engines::ocr_line(&DynamicImage::ImageRgb8(tight)) {
                        cell.text = text.trim().to_string();
                    }
                }
            }
        }
    }
    Ok(())
}

/// 取出单元格里的图案：先略向内收并裁掉四周的边框线，再在外面留一圈白边。
/// 文字检测模型对贴着图片边缘的大字和表格线都不稳定，清理之后文字就像在普通文档里一样。
fn crop_cell(img: &RgbImage, cell: &Cell, margin: u32) -> Option<RgbImage> {
    let (width, height) = img.dimensions();
    let inset = (cell.x1 - cell.x0).min(cell.y1 - cell.y0) * 0.08;
    let x0 = ((cell.x0 + inset).max(0.0) as u32).min(width - 1);
    let y0 = ((cell.y0 + inset).max(0.0) as u32).min(height - 1);
    let x1 = ((cell.x1 - inset).max(0.0) as u32).clamp(x0 + 1, width);
    let y1 = ((cell.y1 - inset).max(0.0) as u32).clamp(y0 + 1, height);
    let (left, top, cw, ch) = trim_border_lines(&img, x0, y0, x1, y1);
    if cw == 0 || ch == 0 {
        return None;
    }
    let crop = image::imageops::crop_imm(img, left, top, cw, ch).to_image();
    let mut out = RgbImage::from_pixel(
        crop.width() + margin * 2,
        crop.height() + margin * 2,
        Rgb([255, 255, 255]),
    );
    image::imageops::replace(&mut out, &crop, margin as i64, margin as i64);
    Some(out)
}

/// 检测加识别时留的白边：留足空白，文字检测才稳定。
const WIDE_MARGIN: u32 = 32;
/// 直接识别时留的白边：白边太宽会把文字挤小。
const TIGHT_MARGIN: u32 = 4;

/// 裁掉一块区域四周的边框线，返回裁剪后的左上角位置和宽高。
///
/// 单元格的位置框是贴着边框线画的，裁出来的小图四边常带着线。从每条边往里看：
/// 完全空白的行（列）跳过；紧接着如果是一整行（或一列）深色，就当作边框线裁掉；
/// 遇到其它内容（也就是文字，包括很淡的笔画边缘）就停，不动它。
///
/// 「一整行」按区域的原始宽度（高度）来量：边框线横贯整个单元格，而文字里的竖笔画、
/// 横笔画只占单元格的一部分，占不满。只在靠近边缘的五分之一范围内这样裁。
fn trim_border_lines(img: &RgbImage, x0: u32, y0: u32, x1: u32, y1: u32) -> (u32, u32, u32, u32) {
    /// 一行（列）里深色像素占到这个比例以上，才算是一条线。
    const LINE: f32 = 0.6;
    let dark = |x: u32, y: u32| luma(*img.get_pixel(x, y)) < 200;
    let visible = |x: u32, y: u32| luma(*img.get_pixel(x, y)) < 245;
    // 比例始终按原始的整行、整列来算。
    let row_line =
        |y: u32| (x0..x1).filter(|&x| dark(x, y)).count() as f32 / (x1 - x0).max(1) as f32 >= LINE;
    let col_line =
        |x: u32| (y0..y1).filter(|&y| dark(x, y)).count() as f32 / (y1 - y0).max(1) as f32 >= LINE;
    // 横线和竖线交叉时，竖线会让每一行都「有内容」，横线会让每一列都「有内容」，
    // 互相挡住谁也裁不掉。所以判断一行是否空白时，忽略落在整列竖线上的像素，反之亦然。
    let row_blank = |y: u32| !(x0..x1).any(|x| visible(x, y) && !col_line(x));
    let col_blank = |x: u32| !(y0..y1).any(|y| visible(x, y) && !row_line(y));
    // 从每条边算起，最多裁到这里。
    let band = |extent: u32| ((extent as f32 * 0.2) as u32).max(6);

    // 从 `start` 沿 `step` 方向看过去，到 `stop`（对面的边）或 `limit` 为止。
    // 右边和下边的下标是「边界减一」。
    let scan = |start: u32,
                stop: u32,
                limit: u32,
                step: i64,
                blank: &dyn Fn(u32) -> bool,
                line: &dyn Fn(u32) -> bool|
     -> u32 {
        let mut edge = start as i64;
        while edge != stop as i64 && edge != limit as i64 {
            let index = if step > 0 { edge } else { edge - 1 } as u32;
            if blank(index) || line(index) {
                edge += step;
            } else {
                break;
            }
        }
        edge as u32
    };

    let (mut left, mut top, mut right, mut bottom) = (x0, y0, x1, y1);
    let (limit_left, limit_top) = (x0 + band(x1 - x0), y0 + band(y1 - y0));
    let (limit_right, limit_bottom) = (x1 - band(x1 - x0), y1 - band(y1 - y0));
    // 每条边看两轮：横线裁掉之后，竖线才露到边上。
    for _ in 0..2 {
        top = scan(top, bottom, limit_top, 1, &row_blank, &row_line);
        bottom = scan(bottom, top, limit_bottom, -1, &row_blank, &row_line);
        left = scan(left, right, limit_left, 1, &col_blank, &col_line);
        right = scan(right, left, limit_right, -1, &col_blank, &col_line);
    }
    (left, top, right - left, bottom - top)
}

fn luma(p: Rgb<u8>) -> u32 {
    (p[0] as u32 * 299 + p[1] as u32 * 587 + p[2] as u32 * 114) / 1000
}

/// 收紧合并单元格的位置框。合并单元格的位置框常比真实的单元格大，
/// 会把旁边的表格线也框进来，读出「上」「1:」这样的多余文字。
/// 普通单元格的位置框是准的，就用它们把合并单元格的四条边夹紧。
fn tighten_boxes(table: &mut Table) {
    /// 与相邻单元格之间留的间隙（像素）。
    const GAP: f32 = 4.0;
    let rows: Vec<Vec<Cell>> = table.rows.iter().map(|row| row.cells.clone()).collect();
    for (r, row) in table.rows.iter_mut().enumerate() {
        for cell in &mut row.cells {
            if cell.rowspan < 2 && cell.colspan < 2 {
                continue;
            }
            let mid = (cell.x0 + cell.x1) / 2.0;
            let (mut x0, mut y0, mut x1, mut y1) = (cell.x0, cell.y0, cell.x1, cell.y1);
            // 左右：同一行（跨行时还包括下面几行）里、横向留在一侧的普通单元格。
            for cells in rows.iter().take(r + cell.rowspan as usize).skip(r) {
                for other in cells {
                    if other.rowspan > 1 || other.colspan > 1 {
                        continue;
                    }
                    if other.x0 > mid {
                        x1 = x1.min(other.x0 - GAP);
                    }
                    if other.x1 < mid {
                        x0 = x0.max(other.x1 + GAP);
                    }
                }
            }
            // 上下：上下相邻的行里、横向与本单元格重叠的普通单元格。
            let mut tighten_vertical = |cells: &Vec<Cell>, from_top: bool| {
                for other in cells {
                    if other.rowspan > 1 || other.colspan > 1 {
                        continue;
                    }
                    if other.x1 > cell.x0 && other.x0 < cell.x1 {
                        if from_top {
                            y0 = y0.max(other.y1 + GAP);
                        } else {
                            y1 = y1.min(other.y0 - GAP);
                        }
                    }
                }
            };
            if let Some(above) = r.checked_sub(1).and_then(|index| rows.get(index)) {
                tighten_vertical(above, true);
            }
            if let Some(below) = rows.get(r + cell.rowspan as usize) {
                tighten_vertical(below, false);
            }
            // 夹得太小就不采用（说明邻居的位置本身不可靠）。
            if x1 - x0 > 8.0 && y1 - y0 > 8.0 {
                (cell.x0, cell.y0, cell.x1, cell.y1) = (x0, y0, x1, y1);
            }
        }
    }
}

/// 一块区域里是否有明显的内容：明暗差足够大（纯色视为空白）。
fn has_ink(img: &RgbImage) -> bool {
    let (mut dark, mut bright) = (u8::MAX, u8::MIN);
    for p in img.pixels() {
        let value = luma(*p) as u8;
        dark = dark.min(value);
        bright = bright.max(value);
    }
    bright - dark > 48
}

/// 去掉「飘」在表格外面的空单元格。模型偶尔会在表格旁的空白处多认出一个单元格：
/// 它既没有文字也没有边框线，而且基本落在有内容的单元格范围之外。
/// 表格内部和边缘的空单元格紧挨着其它单元格，不受影响。
fn drop_cells_outside_table(table: &mut Table) {
    let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for row in &table.rows {
        for cell in &row.cells {
            if cell.ink {
                x0 = x0.min(cell.x0);
                y0 = y0.min(cell.y0);
                x1 = x1.max(cell.x1);
                y1 = y1.max(cell.y1);
            }
        }
    }
    // 整张表都没读到内容时不动它，免得把结果清空。
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    // 有内容的范围向外扩四分之三个单元格：表格边缘的空单元格紧挨着它，也算在表格里。
    let median = |values: &mut Vec<f32>| {
        values.sort_unstable_by(|a, b| a.partial_cmp(b).unwrap());
        values.get(values.len() / 2).copied().unwrap_or(0.0)
    };
    let mut widths: Vec<f32> = Vec::new();
    let mut heights: Vec<f32> = Vec::new();
    for row in &table.rows {
        for cell in &row.cells {
            widths.push(cell.x1 - cell.x0);
            heights.push(cell.y1 - cell.y0);
        }
    }
    let (pad_x, pad_y) = (median(&mut widths) * 0.75, median(&mut heights) * 0.75);
    let bounds = [x0 - pad_x, y0 - pad_y, x1 + pad_x, y1 + pad_y];
    for row in &mut table.rows {
        row.cells
            .retain(|cell| cell.ink || covered_fraction(cell, bounds) >= 0.5);
    }
    table.rows.retain(|row| !row.cells.is_empty());
}

/// 单元格落在给定范围内的面积比例。
fn covered_fraction(cell: &Cell, [x0, y0, x1, y1]: [f32; 4]) -> f32 {
    let overlap_x = cell.x1.min(x1) - cell.x0.max(x0);
    let overlap_y = cell.y1.min(y1) - cell.y0.max(y0);
    if overlap_x <= 0.0 || overlap_y <= 0.0 {
        return 0.0;
    }
    let area = (cell.x1 - cell.x0) * (cell.y1 - cell.y0);
    if area <= 0.0 {
        return 0.0;
    }
    overlap_x * overlap_y / area
}

impl Table {
    /// HTML。表头里的单元格用 `<th>`，跨行、跨列写成属性。
    pub fn html(&self) -> String {
        let escape = |text: &str| {
            text.replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")
                .replace('\n', "<br>")
        };
        let mut out = String::from("<table>\n");
        let mut in_header = false;
        for row in &self.rows {
            if row.header != in_header {
                if in_header {
                    out.push_str("</thead>\n");
                } else {
                    out.push_str("<thead>\n");
                }
                in_header = row.header;
            }
            if !in_header && !out.ends_with("<tbody>\n") {
                out.push_str("<tbody>\n");
            }
            out.push_str("<tr>");
            let tag = if row.header { "th" } else { "td" };
            for cell in &row.cells {
                out.push_str(&format!("<{tag}"));
                if cell.rowspan > 1 {
                    out.push_str(&format!(" rowspan=\"{}\"", cell.rowspan));
                }
                if cell.colspan > 1 {
                    out.push_str(&format!(" colspan=\"{}\"", cell.colspan));
                }
                out.push('>');
                out.push_str(&escape(&cell.text));
                out.push_str(&format!("</{tag}>"));
            }
            out.push_str("</tr>\n");
        }
        if in_header {
            out.push_str("</thead>\n");
        } else {
            out.push_str("</tbody>\n");
        }
        out.push_str("</table>");
        out
    }

    /// 制表符分隔的文本：一行一条记录，可以直接粘贴到 Excel 等表格软件。
    pub fn tsv(&self) -> String {
        self.grid()
            .iter()
            .map(|row| {
                row.iter()
                    .map(|slot| {
                        slot.map(|cell| cell.text.replace('\n', " "))
                            .unwrap_or_default()
                    })
                    .collect::<Vec<_>>()
                    .join("\t")
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Markdown 表格。模型没有标出表头时，把第一行当作表头。
    pub fn markdown(&self) -> String {
        let grid = self.grid();
        let mut lines = Vec::new();
        let head_at = self.rows.iter().position(|row| row.header).unwrap_or(0);
        for (index, row) in grid.iter().enumerate() {
            let cells: Vec<String> = row
                .iter()
                .map(|slot| {
                    slot.map(|cell| cell.text.replace('|', "\\|").replace('\n', "<br>"))
                        .unwrap_or_default()
                })
                .collect();
            lines.push(format!("| {} |", cells.join(" | ")));
            if index == head_at {
                let width = row.len().max(1);
                lines.push(format!("|{}|", vec![" --- "; width].join("|")));
            }
        }
        lines.join("\n")
    }

    /// 按行列摆好的单元格：每个单元格出现在它自己的位置上，
    /// 被跨行、跨列的单元格盖住的位置是 `None`。
    fn grid(&self) -> Vec<Vec<Option<&Cell>>> {
        // 被上面各行跨行单元格占住的格子。
        let mut covered: Vec<Vec<bool>> = Vec::new();
        let mut grid = Vec::new();
        for (r, row) in self.rows.iter().enumerate() {
            let (mut col, mut slots) = (0usize, Vec::new());
            for cell in &row.cells {
                while covered
                    .get(r)
                    .and_then(|line| line.get(col))
                    .is_some_and(|&taken| taken)
                {
                    col += 1;
                }
                if slots.len() < col + cell.colspan as usize {
                    slots.resize(col + cell.colspan as usize, None);
                }
                slots[col] = Some(cell);
                for rr in r + 1..r + cell.rowspan as usize {
                    if covered.len() <= rr {
                        covered.resize(rr + 1, Vec::new());
                    }
                    let line = &mut covered[rr];
                    if line.len() < col + cell.colspan as usize {
                        line.resize(col + cell.colspan as usize, false);
                    }
                    for slot in &mut line[col..col + cell.colspan as usize] {
                        *slot = true;
                    }
                }
                col += cell.colspan as usize;
            }
            grid.push(slots);
        }
        grid
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::test_support;

    /// 构造一份模型输出：每个时间步在指定编号上给出概率 1，单元格位置是给定的角点
    /// （相对画布归一化）。`ratio` 是 1，这样原图坐标就等于画布坐标。
    fn model_output(steps: &[(usize, Option<[f32; 4]>)]) -> (Vec<f32>, Vec<f32>) {
        let mut structure = Vec::new();
        let mut boxes = Vec::new();
        for (id, bbox) in steps {
            let mut logits = vec![0f32; TOKENS];
            logits[*id] = 1.0;
            structure.extend(logits);
            match bbox {
                Some([x0, y0, x1, y1]) => {
                    boxes.extend_from_slice(&[*x0, *y0, *x1, *y0, *x1, *y1, *x0, *y1]);
                }
                None => boxes.extend_from_slice(&[0.0; 8]),
            }
        }
        (structure, boxes)
    }

    /// `<tbody><tr><td></td> × 2</tr><tr><td></td> × 2</tr></tbody>` 加上结束标记。
    fn simple_table() -> Vec<Row> {
        let (structure, boxes) = model_output(&[
            (3, None),
            (ROW, None),
            (CELL_EMPTY, Some([0.1, 0.1, 0.3, 0.2])),
            (CELL_EMPTY, Some([0.3, 0.1, 0.5, 0.2])),
            (6, None),
            (ROW, None),
            (CELL_EMPTY, Some([0.1, 0.2, 0.3, 0.3])),
            (CELL_EMPTY, Some([0.3, 0.2, 0.5, 0.3])),
            (6, None),
            (4, None),
            (END, None),
            (CELL_EMPTY, Some([0.9, 0.9, 1.0, 1.0])),
        ]);
        parse(&structure, &boxes, 1.0)
    }

    #[test]
    fn parse_reads_rows_until_the_end_token() {
        let rows = simple_table();
        assert_eq!(rows.len(), 2, "结束标记之后的单元格不再读取");
        assert_eq!(rows[0].cells.len(), 2);
        assert!(!rows[0].header);
        let cell = &rows[1].cells[1];
        let close = |a: f32, b: f32| (a - b).abs() < 0.01;
        assert!(
            close(cell.x0, 146.4)
                && close(cell.y0, 97.6)
                && close(cell.x1, 244.0)
                && close(cell.y1, 146.4),
            "({}, {}, {}, {})",
            cell.x0,
            cell.y0,
            cell.x1,
            cell.y1
        );
        assert_eq!((cell.rowspan, cell.colspan), (1, 1));
    }

    #[test]
    fn parse_attaches_spans_to_the_cell_they_follow() {
        let (structure, boxes) = model_output(&[
            (ROW, None),
            (CELL_OPEN, Some([0.0, 0.0, 0.5, 0.5])),
            (COLSPAN.start() + 1, None), // colspan="3"
            (ROWSPAN.start() + 1, None), // rowspan="3"
            (8, None),                   // '>'
            (9, None),                   // '</td>'
            (CELL_EMPTY, Some([0.5, 0.0, 1.0, 0.5])),
            (END, None),
        ]);
        let rows = parse(&structure, &boxes, 1.0);
        assert_eq!(rows.len(), 1);
        let (first, second) = (&rows[0].cells[0], &rows[0].cells[1]);
        assert_eq!((first.colspan, first.rowspan), (3, 3));
        assert_eq!((second.colspan, second.rowspan), (1, 1));
    }

    #[test]
    fn parse_marks_header_rows() {
        let (structure, boxes) = model_output(&[
            (1, None),
            (ROW, None),
            (CELL_EMPTY, None),
            (2, None),
            (ROW, None),
            (CELL_EMPTY, None),
            (END, None),
        ]);
        let rows = parse(&structure, &boxes, 1.0);
        assert!(rows[0].header);
        assert!(!rows[1].header);
    }

    /// 2×2 的表，左上角的单元格跨 2 列。
    fn table_with_spans() -> Table {
        let mut rows = simple_table();
        rows[0].cells[0].colspan = 2;
        rows[0].cells.remove(1);
        rows[0].cells[0].text = "标题".into();
        rows[0].cells[0].ink = true;
        rows[1].cells[0].text = "甲".into();
        rows[1].cells[0].ink = true;
        rows[1].cells[1].text = "乙".into();
        rows[1].cells[1].ink = true;
        Table { rows }
    }

    fn names<'a>(row: &[Option<&'a Cell>]) -> Vec<&'a str> {
        row.iter()
            .map(|slot| slot.map(|cell| cell.text.as_str()).unwrap_or(""))
            .collect()
    }

    #[test]
    fn grid_honours_colspan() {
        let table = table_with_spans();
        let grid = table.grid();
        assert_eq!(grid.len(), 2);
        // 第一行：跨两列的标题占满两个格子；第二行：两个单元格各占一格。
        assert_eq!(names(&grid[0]), ["标题", ""]);
        assert_eq!(names(&grid[1]), ["甲", "乙"]);
    }

    #[test]
    fn grid_honours_rowspan() {
        let mut table = table_with_spans();
        table.rows[0].cells[0].colspan = 1;
        table.rows[0].cells[0].rowspan = 2;
        let grid = table.grid();
        // 标题跨两行，第二行的「甲」被挤到第二列，「乙」跟着往后排。
        assert_eq!(names(&grid[1]), ["", "甲", "乙"]);
    }

    #[test]
    fn html_marks_header_and_spans() {
        let mut table = table_with_spans();
        table.rows[0].header = true;
        assert_eq!(
            table.html(),
            "<table>\n<thead>\n<tr><th colspan=\"2\">标题</th></tr>\n</thead>\n\
             <tbody>\n<tr><td>甲</td><td>乙</td></tr>\n</tbody>\n</table>"
        );
    }

    #[test]
    fn tsv_and_markdown_keep_columns_aligned() {
        let table = table_with_spans();
        assert_eq!(table.tsv(), "标题\t\n甲\t乙");
        assert_eq!(table.markdown(), "| 标题 |  |\n| --- | --- |\n| 甲 | 乙 |");
    }

    #[test]
    fn cell_text_is_escaped_in_html() {
        let mut rows = simple_table();
        rows[0].cells[0].text = "a<b & c\nd".into();
        let html = Table { rows }.html();
        assert!(html.contains("<td>a&lt;b &amp; c<br>d</td>"), "{html}");
    }

    #[test]
    fn cells_outside_the_table_are_dropped_but_empty_ones_inside_stay() {
        let mut rows = simple_table();
        // 表格右边的空白处多出来的一个单元格。
        rows[1].cells.push(Cell {
            x0: 400.0,
            y0: 200.0,
            x1: 488.0,
            y1: 300.0,
            rowspan: 8,
            colspan: 1,
            text: String::new(),
            ink: false,
        });
        for cell in &mut rows[0].cells {
            cell.ink = true;
        }
        let mut table = Table { rows };
        drop_cells_outside_table(&mut table);
        assert_eq!(table.rows[0].cells.len(), 2, "表格里的空单元格保留");
        assert_eq!(table.rows[1].cells.len(), 2, "表格外面的空单元格被去掉");
    }

    #[test]
    fn table_without_any_content_is_left_alone() {
        let mut table = Table {
            rows: simple_table(),
        };
        table.rows[1].cells[0].x0 = 400.0;
        table.rows[1].cells[0].x1 = 488.0;
        let before = table.rows.len();
        drop_cells_outside_table(&mut table);
        assert_eq!(table.rows.len(), before);
    }

    #[test]
    fn missing_colspan_is_restored_from_the_cell_width() {
        // 表头「标题」横跨两列，但模型漏标了跨列：这一行只剩一个普通单元格。
        let mut table = table_with_spans();
        table.rows[0].cells[0].colspan = 1;
        table.rows[0].cells[0].x0 = 48.8;
        table.rows[0].cells[0].x1 = 244.0;
        repair_colspans(&mut table);
        assert_eq!(table.rows[0].cells[0].colspan, 2, "偏宽的单元格补上跨列");
        assert_eq!(table.tsv(), "标题\t\n甲\t乙");

        // 列数本来就说得通时不改动：宽单元格保持原来的跨列数。
        let mut table = table_with_spans();
        repair_colspans(&mut table);
        assert_eq!(table.rows[0].cells[0].colspan, 2);
    }

    #[test]
    fn a_short_row_without_a_wide_cell_is_left_alone() {
        // 第一行只有一个普通宽度的单元格：没有证据说明它跨列，保持原样。
        let mut rows = simple_table();
        rows[0].cells.remove(1);
        let mut table = Table { rows };
        repair_colspans(&mut table);
        assert_eq!(table.rows[0].cells[0].colspan, 1);
    }

    #[test]
    fn blank_crop_has_no_ink() {
        assert!(!has_ink(&RgbImage::from_pixel(
            20,
            20,
            Rgb([240, 240, 240])
        )));
        let mut img = RgbImage::from_pixel(20, 20, Rgb([255, 255, 255]));
        img.put_pixel(10, 10, Rgb([0, 0, 0]));
        assert!(has_ink(&img));
    }

    #[test]
    fn crop_keeps_text_and_drops_border_lines() {
        // 单元格居中一个 10×10 的黑块（模拟一行文字），四周是空白。
        let mut img = RgbImage::from_pixel(200, 100, Rgb([255, 255, 255]));
        for y in 45..55 {
            for x in 95..105 {
                img.put_pixel(x, y, Rgb([0, 0, 0]));
            }
        }
        // 单元格的下边缘上横着一条贯穿整个单元格的线，右边缘上竖着一条。
        for x in 50..150 {
            img.put_pixel(x, 70, Rgb([0, 0, 0]));
        }
        for y in 20..80 {
            img.put_pixel(140, y, Rgb([0, 0, 0]));
        }
        let cell = Cell {
            x0: 50.0,
            y0: 20.0,
            x1: 150.0,
            y1: 80.0,
            rowspan: 1,
            colspan: 1,
            text: String::new(),
            ink: false,
        };
        let crop = crop_cell(&img, &cell, WIDE_MARGIN).unwrap();
        // 两条线都贴着单元格的边缘，被裁掉：小图里剩下的深色内容只有中间那块。
        let mut ink = (u32::MAX, u32::MAX, 0, 0);
        for (x, y, p) in crop.enumerate_pixels() {
            if luma(*p) < 128 {
                ink.0 = ink.0.min(x);
                ink.1 = ink.1.min(y);
                ink.2 = ink.2.max(x);
                ink.3 = ink.3.max(y);
            }
        }
        assert!(
            ink.2 - ink.0 < 12 && ink.3 - ink.1 < 12,
            "只剩中间的黑块: {ink:?} 尺寸 {:?}",
            crop.dimensions()
        );
        assert_eq!(*crop.get_pixel(0, 0), Rgb([255, 255, 255]));
    }

    #[test]
    fn boxes_are_tightened_against_neighbours() {
        // 左边一个跨两行的单元格，位置框偏大（伸进了右边的单元格）；
        // 右边上下各一个普通单元格。
        let cell = |x0: f32, y0: f32, x1: f32, y1: f32, rowspan: u32| Cell {
            x0,
            y0,
            x1,
            y1,
            rowspan,
            colspan: 1,
            text: String::new(),
            ink: false,
        };
        let mut table = Table {
            rows: vec![
                Row {
                    header: false,
                    cells: vec![
                        cell(8.0, 86.0, 171.0, 187.0, 2),
                        cell(135.0, 82.0, 265.0, 132.0, 1),
                    ],
                },
                Row {
                    header: false,
                    cells: vec![cell(125.0, 120.0, 255.0, 184.0, 1)],
                },
            ],
        };
        tighten_boxes(&mut table);
        let (merged, upper) = (&table.rows[0].cells[0], &table.rows[0].cells[1]);
        let lower = &table.rows[1].cells[0];
        // 合并单元格的右边界被夹到右邻居的左边界（两行里靠里的那一条），再留出间隙。
        assert_eq!(merged.x1, 121.0);
        // 普通单元格的位置框保持不变。
        assert_eq!((upper.x0, upper.y1), (135.0, 132.0));
        assert_eq!(lower.y0, 120.0);
    }

    /// 需要真实模型：识别 `MIAOCR_TEST_TABLE` 指定的表格图片，打印三种格式的结果。
    /// 同时设置了 `MIAOCR_TEST_TABLE_EXPECT`（制表符分隔的文本）时，核对识别结果。
    /// 用 `-- --nocapture` 运行可以看到结果与耗时。
    #[test]
    fn recognizes_a_table() {
        if !test_support::enabled() {
            return;
        }
        test_support::init_runtime();
        let Ok(path) = std::env::var("MIAOCR_TEST_TABLE") else {
            return;
        };
        let img = image::open(&path).unwrap();
        let started = std::time::Instant::now();
        let table = recognize(&img, &|_, _| {}, &|| false).unwrap();
        println!("--- {:?} ---", started.elapsed());
        for row in &table.rows {
            for cell in &row.cells {
                println!(
                    "  [{:>4.0},{:>4.0} → {:>4.0},{:>4.0}] span {}x{} {:?}",
                    cell.x0, cell.y0, cell.x1, cell.y1, cell.rowspan, cell.colspan, cell.text
                );
            }
        }
        println!(
            "--- html\n{}\n--- tsv\n{}\n--- markdown\n{}",
            table.html(),
            table.tsv(),
            table.markdown()
        );
        if let Ok(expected) = std::env::var("MIAOCR_TEST_TABLE_EXPECT") {
            assert_eq!(table.tsv(), expected);
        }
    }
}
