//! 屏幕截图输入：让用户框选一块屏幕，截成一张图片交给页面。
//!
//! 选区和截屏都是阻塞调用，全部放在常驻的 OCR 工作线程上做
//!（任务经 [`OcrJob`] 投递）；这里只负责等待结果和 macOS 的权限检查。

use std::sync::mpsc::Sender;
use std::time::Duration;

use gpui_kit::*;
use image::DynamicImage;
use smol::Timer;

use crate::ocr_worker::{OcrJob, Region};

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
