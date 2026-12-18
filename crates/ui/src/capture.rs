//! 屏幕截图输入：让用户框选一块屏幕，截成一张图片交给页面。
//!
//! 选区和截屏都是阻塞调用，全部放在常驻的 OCR 工作线程上做
//!（任务经 [`OcrJob`] 投递）；这里只负责等待结果和 macOS 的权限检查。
//! 从对话页发起的截图和选区（[`pick_region_hidden`] / [`capture_screen_hidden`]）会先把主窗口
//! 收起来，这样才截得到被它挡住的内容；截完由调用方把窗口恢复回来。

use std::sync::mpsc::Sender;
use std::time::Duration;

use gpui_kit::*;
use image::DynamicImage;
use smol::Timer;

use crate::ocr_worker::{OcrJob, Region};

/// 调试用：`MIAOCR_SNIP_REGION=x,y,w,h` 直接给一块区域，不弹选区、也不收起窗口
/// （和截图识别的 `--snip` 用的是同一个开关）。
pub(crate) fn debug_region() -> Option<Region> {
    let text = std::env::var("MIAOCR_SNIP_REGION").ok()?;
    let mut numbers = text.split(',').map(|part| part.trim().parse::<i32>().ok());
    let (x, y, w, h) = (numbers.next()??, numbers.next()??, numbers.next()??, numbers.next()??);
    (w > 0 && h > 0).then_some((x, y, w as u32, h as u32))
}

/// 截图前要不要先把主窗口收起来：`MIAOCR_NO_HIDE=1` 或给了调试区域时不收（脚本验证用）。
fn should_hide_window() -> bool {
    std::env::var_os("MIAOCR_NO_HIDE").is_none() && debug_region().is_none()
}

/// 窗口收起之后等这么久再截：等系统把窗口从屏幕上撤掉，免得把它截进去。
const HIDE_SETTLE: Duration = Duration::from_millis(250);

/// 让用户在屏幕上框选一块区域。`Ok(None)` 表示用户取消。
/// Windows 走原生的全局鼠标轮询；其他平台走全屏覆盖层。
#[cfg(target_os = "windows")]
pub(crate) async fn pick_region(
    _cx: &mut AsyncWindowContext,
    jobs: &Sender<OcrJob>,
) -> Result<Option<Region>, String> {
    let (tx, rx) = smol::channel::bounded(1);
    if jobs.send(OcrJob::PickRegion { resp: tx }).is_err() {
        return Err("选区工作线程不可用".into());
    }
    rx.recv()
        .await
        .unwrap_or_else(|_| Err("选区工作线程已退出".into()))
}

#[cfg(not(target_os = "windows"))]
pub(crate) async fn pick_region(
    cx: &mut AsyncWindowContext,
    jobs: &Sender<OcrJob>,
) -> Result<Option<Region>, String> {
    crate::overlay::pick_region(cx, jobs).await
}

/// 截取一块屏幕区域，返回图片。
pub(crate) async fn capture_region(
    jobs: &Sender<OcrJob>,
    region: Region,
) -> Result<DynamicImage, String> {
    let (x, y, w, h) = region;
    // 等选区蒙层完全关闭，免得把它截进图里。
    Timer::after(Duration::from_millis(150)).await;
    let (tx, rx) = smol::channel::bounded(1);
    if jobs
        .send(OcrJob::CaptureRegion { x, y, w, h, resp: tx })
        .is_err()
    {
        return Err("截屏工作线程不可用".into());
    }
    rx.recv()
        .await
        .unwrap_or_else(|_| Err("截屏工作线程已退出".into()))
}

/// 框选 + 截图，一步到位。完成后调用 `on_done`：`Ok(None)` 表示用户取消了选区。
/// 调用方不需要知道中间过程，只需要在回调里收图。
pub(crate) fn screenshot<V: 'static>(
    window: &mut Window,
    cx: &mut Context<V>,
    jobs: &Sender<OcrJob>,
    on_done: impl FnOnce(&mut V, Result<Option<DynamicImage>, String>, &mut Context<V>) + 'static,
) {
    if !crate::mac_perm::ensure() {
        cx.entity().update(cx, |page, cx| {
            on_done(
                page,
                Err("缺少屏幕录制权限，请到 系统设置 → 隐私与安全性 → 屏幕录制 中授权后重试".into()),
                cx,
            )
        });
        return;
    }
    let jobs = jobs.clone();
    let entity = cx.entity();
    window
        .spawn(cx, async move |cx: &mut AsyncWindowContext| {
            let shot = match pick_region(cx, &jobs).await {
                Ok(Some(region)) => capture_region(&jobs, region).await.map(Some),
                Ok(None) => Ok(None),
                Err(e) => Err(e),
            };
            cx.update_entity(&entity, |page: &mut V, cx: &mut Context<V>| on_done(page, shot, cx));
        })
        .detach();
}

/// 收起主窗口 → 框选 → 截图。完成后调用 `on_done`：拿到的是（区域，图片），`Ok(None)` 表示用户取消了选区；
/// 第三个参数说明窗口是不是被收起来了，是的话调用方要把它恢复回来（`AppShell::reveal`）。
pub(crate) fn pick_region_hidden<V: 'static>(
    window: &mut Window,
    cx: &mut Context<V>,
    jobs: &Sender<OcrJob>,
    on_done: impl FnOnce(&mut V, Result<Option<(Region, DynamicImage)>, String>, bool, &mut Context<V>) + 'static,
) {
    if !crate::mac_perm::ensure() {
        cx.entity().update(cx, |page, cx| {
            on_done(
                page,
                Err("缺少屏幕录制权限，请到 系统设置 → 隐私与安全性 → 屏幕录制 中授权后重试".into()),
                false,
                cx,
            )
        });
        return;
    }
    let hidden = should_hide_window();
    if hidden {
        crate::win_top::hide(window);
    }
    let jobs = jobs.clone();
    let entity = cx.entity();
    window
        .spawn(cx, async move |cx: &mut AsyncWindowContext| {
            if hidden {
                Timer::after(HIDE_SETTLE).await;
            }
            let picked = match debug_region() {
                Some(region) => Ok(Some(region)),
                None => pick_region(cx, &jobs).await,
            };
            let shot = match picked {
                Ok(Some(region)) => capture_region(&jobs, region).await.map(|image| Some((region, image))),
                Ok(None) => Ok(None),
                Err(e) => Err(e),
            };
            cx.update_entity(&entity, |page: &mut V, cx: &mut Context<V>| on_done(page, shot, hidden, cx));
        })
        .detach();
}

/// 收起主窗口 → 截下它所在的那块显示器的整屏。回调的约定同 [`pick_region_hidden`]。
pub(crate) fn capture_screen_hidden<V: 'static>(
    window: &mut Window,
    cx: &mut Context<V>,
    jobs: &Sender<OcrJob>,
    on_done: impl FnOnce(&mut V, Result<DynamicImage, String>, bool, &mut Context<V>) + 'static,
) {
    // 显示器的范围要在收起窗口之前算：收起之后就不知道窗口原来在哪了
    let scale = window.scale_factor();
    let bounds = match window.window_bounds() {
        WindowBounds::Windowed(b) | WindowBounds::Maximized(b) | WindowBounds::Fullscreen(b) => b,
    };
    let center = (
        ((f32::from(bounds.origin.x) + f32::from(bounds.size.width) / 2.0) * scale) as i32,
        ((f32::from(bounds.origin.y) + f32::from(bounds.size.height) / 2.0) * scale) as i32,
    );
    let full = crate::platform::monitor_bounds((center.0, center.1, 1, 1))
        .or_else(|| crate::platform::monitor_of(None).map(|((l, t, r, b), _)| (l, t, (r - l) as u32, (b - t) as u32)));
    let hidden = should_hide_window();
    if hidden {
        crate::win_top::hide(window);
    }
    let jobs = jobs.clone();
    let entity = cx.entity();
    window
        .spawn(cx, async move |cx: &mut AsyncWindowContext| {
            if hidden {
                Timer::after(HIDE_SETTLE).await;
            }
            let shot = match full {
                Some((x, y, w, h)) if w > 0 && h > 0 => capture_region(&jobs, (x, y, w, h)).await,
                _ => Err("取不到显示器的范围".to_string()),
            };
            cx.update_entity(&entity, |page: &mut V, cx: &mut Context<V>| on_done(page, shot, hidden, cx));
        })
        .detach();
}
