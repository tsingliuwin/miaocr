//! 非 Windows 平台的选区覆盖层：整屏截图铺满窗口，拖拽框选一块区域。
//!
//! Windows 走 `region_picker.rs` 的原生实现（全局轮询鼠标 + 细边框），不走这里。
//! 覆盖窗口与主窗口不直接互调，而是通过一个进程内的共享状态交接结果：
//! 覆盖层只写 `done` / `cancelled`，主窗口由调用方的等待任务轮询读取。
#![cfg(not(target_os = "windows"))]

use std::sync::{Arc, Mutex, OnceLock};

use gpui_kit::*;
use smol::Timer;

use crate::logging::tlog;
use crate::ocr_worker::{CaptureResult, OcrJob, Region};

/// 选区覆盖窗口与主窗口共享的状态。
struct SelectShared {
    image: Option<Arc<RenderImage>>,
    screen_size: (u32, u32),
    screen_origin: (i32, i32),
    drag_start: Option<Point<Pixels>>,
    drag_end: Option<Point<Pixels>>,
    /// 当前鼠标位置（画十字参考线用）。
    hover: Option<Point<Pixels>>,
    done: Option<Region>,
    /// 用户按 Esc / 右键取消。
    cancelled: bool,
}

static SELECT: OnceLock<Mutex<SelectShared>> = OnceLock::new();

fn select_shared() -> &'static Mutex<SelectShared> {
    SELECT.get_or_init(|| {
        Mutex::new(SelectShared {
            image: None,
            screen_size: (0, 0),
            screen_origin: (0, 0),
            drag_start: None,
            drag_end: None,
            hover: None,
            done: None,
            cancelled: false,
        })
    })
}

/// 覆盖层是否已经结束：`Some(Some(区域))` 选好了，`Some(None)` 取消，`None` 还在选。
/// 结果只取一次。
pub(crate) fn take_outcome() -> Option<Option<Region>> {
    let mut g = select_shared().lock().unwrap();
    if std::mem::take(&mut g.cancelled) {
        return Some(None);
    }
    g.done.take().map(Some)
}

/// 等待覆盖层结束，最多等 5 分钟。
async fn wait_outcome() -> Result<Option<Region>, String> {
    let mut waited_ms = 0u32;
    loop {
        Timer::after(std::time::Duration::from_millis(50)).await;
        waited_ms += 50;
        if let Some(outcome) = take_outcome() {
            return Ok(outcome);
        }
        if waited_ms > 300_000 {
            return Err("等待选区超时".into());
        }
    }
}

/// 打开覆盖层让用户框选一块屏幕，等到选完或取消。
/// 截屏在常驻线程上做（阻塞调用），`jobs` 是那个线程的投递端。
pub(crate) async fn pick_region(
    cx: &mut AsyncWindowContext,
    jobs: &std::sync::mpsc::Sender<OcrJob>,
) -> Result<Option<Region>, String> {
    let (tx, rx) = smol::channel::bounded::<Result<CaptureResult, String>>(1);
    if jobs
        .send(OcrJob::CaptureForSelect {
            cursor: (0, 0),
            resp: tx,
        })
        .is_err()
    {
        return Err("截屏工作线程不可用".into());
    }
    let captured = rx
        .recv()
        .await
        .map_err(|_| "截屏工作线程已退出".to_string())??;
    show_overlay(cx, captured, (0, 0));
    tlog("pick_region: 覆盖窗口已打开, 等待选区完成");
    wait_outcome().await
}

/// 选区遮罩：选区内保持原图亮度，选区外压暗。
fn mask_panel(x: f32, y: f32, w: f32, h: f32) -> Div {
    div()
        .absolute()
        .left(px(x))
        .top(px(y))
        .w(px(w.max(0.0)))
        .h(px(h.max(0.0)))
        .bg(rgba(0x000000a0))
}

/// 四个角上的方形手柄。
fn corner_handles(x: f32, y: f32, w: f32, h: f32) -> Vec<Div> {
    let s = 3.0f32;
    vec![(x, y), (x + w, y), (x, y + h), (x + w, y + h)]
        .into_iter()
        .map(|(cx, cy)| {
            div()
                .absolute()
                .left(px(cx - s))
                .top(px(cy - s))
                .w(px(s * 2.0))
                .h(px(s * 2.0))
                .bg(rgb(0xffffff))
                .border_1()
        })
        .collect()
}

/// 1px 十字参考线。
fn crosshair(hover: Point<Pixels>, vw: f32, vh: f32) -> [Div; 2] {
    let hx: f32 = hover.x.into();
    let hy: f32 = hover.y.into();
    [
        div()
            .absolute()
            .left_0()
            .top(px(hy))
            .w(px(vw))
            .h(px(1.0))
            .bg(rgba(0xffffff40)),
        div()
            .absolute()
            .top_0()
            .left(px(hx))
            .w(px(1.0))
            .h(px(vh))
            .bg(rgba(0xffffff40)),
    ]
}

/// 顶部居中的操作提示胶囊。
fn hint_pill(text: &str) -> Div {
    div()
        .absolute()
        .top(px(18.0))
        .left_0()
        .w_full()
        .flex()
        .justify_center()
        .child(
            div()
                .px_3()
                .py_1()
                .rounded_full()
                .bg(rgba(0x000000aa))
                .text_sm()
                .text_color(rgb(0xffffff))
                .child(text.to_string()),
        )
}

/// 选区覆盖窗口的视图。
struct SelectView {
    /// 键盘焦点：覆盖窗口没有可聚焦元素时 Esc 收不到，必须自己持有一个。
    focus: FocusHandle,
}

impl Render for SelectView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (shot, drag_start, drag_end, hover, screen_size) = {
            let g = select_shared().lock().unwrap();
            (
                g.image.clone(),
                g.drag_start,
                g.drag_end,
                g.hover,
                g.screen_size,
            )
        };

        let viewport = window.viewport_size();
        let vw: f32 = viewport.width.into();
        let vh: f32 = viewport.height.into();
        let (sw, sh) = screen_size;

        // 视口坐标 -> 屏幕物理像素
        let to_screen = |p: Point<Pixels>| -> (i32, i32) {
            let x: f32 = p.x.into();
            let y: f32 = p.y.into();
            (
                (x * sw as f32 / vw.max(1.0)) as i32,
                (y * sh as f32 / vh.max(1.0)) as i32,
            )
        };

        let mut el = div().size_full().bg(rgb(0x000000)).track_focus(&self.focus);
        if let Some(image) = shot {
            el = el.child(img(image).size_full().object_fit(ObjectFit::Fill));
        }

        // 当前选区（视口逻辑坐标）
        let sel = match (drag_start, drag_end) {
            (Some(s), Some(e)) => {
                let sx: f32 = s.x.into();
                let sy: f32 = s.y.into();
                let ex: f32 = e.x.into();
                let ey: f32 = e.y.into();
                Some((sx.min(ex), sy.min(ey), (ex - sx).abs(), (ey - sy).abs()))
            }
            _ => None,
        };

        // ── 遮罩：选区内不盖，选区外压暗 ──
        match sel {
            Some((x, y, w, h)) => {
                el = el
                    .child(mask_panel(0.0, 0.0, vw, y))
                    .child(mask_panel(0.0, y + h, vw, vh - (y + h)))
                    .child(mask_panel(0.0, y, x, h))
                    .child(mask_panel(x + w, y, vw - (x + w), h));
            }
            None => {
                el = el.child(mask_panel(0.0, 0.0, vw, vh));
            }
        }

        // ── 十字参考线（拖拽时淡出，避免干扰）──
        if let Some(hover) = hover {
            if drag_start.is_none() {
                for line in crosshair(hover, vw, vh) {
                    el = el.child(line);
                }
            }
        }

        // ── 选区框 + 手柄 + 尺寸徽标 ──
        if let Some((x, y, w, h)) = sel {
            // 换算成物理像素，徽标显示的是用户真正框到的屏幕尺寸
            let (px1, py1) = to_screen(point(px(x), px(y)));
            let (px2, py2) = to_screen(point(px(x + w), px(y + h)));
            let phys_w = (px2 - px1).unsigned_abs();
            let phys_h = (py2 - py1).unsigned_abs();
            let too_small = phys_w <= 10 || phys_h <= 10;
            let accent = if too_small { rgb(0xff5c5c) } else { rgb(0x2b8cff) };

            el = el.child(
                div()
                    .absolute()
                    .left(px(x))
                    .top(px(y))
                    .w(px(w))
                    .h(px(h))
                    .border_2()
                    .border_color(accent),
            );

            for handle in corner_handles(x, y, w, h) {
                el = el.child(handle.border_color(accent));
            }

            // 徽标贴在选区上方，顶部空间不够时落到下方
            let label = if too_small {
                format!("{phys_w} × {phys_h}  太小")
            } else {
                format!("{phys_w} × {phys_h}")
            };
            let badge_top = if y > 34.0 { y - 28.0 } else { y + h + 8.0 };
            el = el.child(
                div()
                    .absolute()
                    .left(px(x))
                    .top(px(badge_top))
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(if too_small { rgb(0x7f1d1d) } else { rgb(0x1d4ed8) })
                    .text_xs()
                    .text_color(rgb(0xffffff))
                    .child(label),
            );
        }

        el = el.child(hint_pill(if drag_start.is_some() {
            "松开完成选区"
        } else {
            "按住左键拖拽框选 · 右键 / Esc 取消"
        }));

        // ── 交互 ──
        // 延迟关窗：不能在鼠标/键盘事件派发中直接 remove_window，
        // 否则 Win32 DestroyWindow 会在输入派发期间阻塞前台队列（未响应）。
        let cancel_overlay = move |window: &mut Window, cx: &mut Context<SelectView>| {
            select_shared().lock().unwrap().cancelled = true;
            window
                .spawn(cx, async move |cx: &mut AsyncWindowContext| {
                    Timer::after(std::time::Duration::from_millis(30)).await;
                    cx.update(|window, _cx| {
                        window.remove_window();
                    })
                    .ok();
                })
                .detach();
        };

        el.on_mouse_down(
            MouseButton::Left,
            cx.listener(|_this, ev: &MouseDownEvent, _w, cx| {
                let mut g = select_shared().lock().unwrap();
                g.drag_start = Some(ev.position);
                g.drag_end = None;
                g.hover = Some(ev.position);
                drop(g);
                cx.notify();
            }),
        )
        .on_mouse_move(cx.listener(|_this, ev: &MouseMoveEvent, _w, cx| {
            let mut g = select_shared().lock().unwrap();
            g.hover = Some(ev.position);
            if g.drag_start.is_some() {
                g.drag_end = Some(ev.position);
            }
            drop(g);
            cx.notify();
        }))
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |_this, _ev: &MouseDownEvent, window, cx| {
                cancel_overlay(window, cx);
            }),
        )
        .on_key_down(cx.listener(move |_this, ev: &KeyDownEvent, window, cx| {
            if ev.keystroke.key == "escape" {
                cancel_overlay(window, cx);
            }
        }))
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(move |_this, ev: &MouseUpEvent, window, cx| {
                let result = {
                    let mut g = select_shared().lock().unwrap();
                    if let Some(start) = g.drag_start.take() {
                        let viewport = window.viewport_size();
                        let (sw, sh) = g.screen_size;
                        let vw: f32 = viewport.width.into();
                        let vh: f32 = viewport.height.into();
                        let to_screen = |p: Point<Pixels>| -> (i32, i32) {
                            let px: f32 = p.x.into();
                            let py: f32 = p.y.into();
                            (
                                (px * sw as f32 / vw.max(1.0)) as i32,
                                (py * sh as f32 / vh.max(1.0)) as i32,
                            )
                        };
                        let (x1, y1) = to_screen(start);
                        let (x2, y2) = to_screen(ev.position);
                        let (ox, oy) = g.screen_origin;
                        let (sx, sy) = (x1.min(x2) + ox, y1.min(y2) + oy);
                        let (w, h) = ((x2 - x1).unsigned_abs(), (y2 - y1).unsigned_abs());
                        if w > 10 && h > 10 {
                            g.done = Some((sx, sy, w, h));
                            Some(())
                        } else {
                            // 太小：退回未选区状态，让用户重来
                            g.drag_end = None;
                            None
                        }
                    } else {
                        None
                    }
                };
                if result.is_some() {
                    // 不能在鼠标事件派发中直接销毁窗口（前台队列停摆 = 未响应），
                    // 也不能跨窗口 update 主窗口实体（输入回调里同步重入渲染同样卡死）；
                    // 主窗口由调用方的等待任务轮询 done 后自行继续。
                    tlog("overlay: 计划延迟关闭覆盖窗口");
                    window
                        .spawn(cx, async move |cx: &mut AsyncWindowContext| {
                            Timer::after(std::time::Duration::from_millis(30)).await;
                            cx.update(|window, _cx| {
                                window.remove_window();
                            })
                            .ok();
                        })
                        .detach();
                } else {
                    tlog("overlay: 选区过小, 已重置");
                    cx.notify();
                }
            }),
        )
    }
}

/// 写入选区共享状态，并在「截屏所在的那块显示器」上打开全屏覆盖窗口。
///
/// 注意：不要用 `app.displays()` 反查显示器——GPUI 的 display 坐标与 Win32 的
/// 多显示器原点不一定同源，实测会开错屏。截屏时 `screenshots::Screen::from_point`
/// 已经给出了正确的屏幕原点与尺寸，直接用它构造 `Fullscreen(bounds)` 最稳。
pub(crate) fn show_overlay(cx: &mut AsyncApp, captured: CaptureResult, _cursor: (i32, i32)) {
    let (sw, sh) = captured.screen_size;
    let (ox, oy) = captured.origin;
    let _ = cx.update(|_app| {
        let mut g = select_shared().lock().unwrap();
        g.image = Some(captured.render);
        g.screen_size = captured.screen_size;
        g.screen_origin = captured.origin;
        g.drag_start = None;
        g.drag_end = None;
        g.hover = None;
        g.done = None;
        g.cancelled = false;
    });
    tlog("show_overlay: 共享状态已写入");
    let bounds = Bounds {
        origin: point(px(ox as f32), px(oy as f32)),
        size: size(px(sw as f32), px(sh as f32)),
    };
    tlog(&format!("show_overlay: 打开覆盖窗口于 {bounds:?}"));
    // gpui-kit 0.13 起 open_window 是异步的：返回的 Task 被丢弃就等于取消开窗，
    // 所以必须放进一个前台任务里 await 它。
    cx.update(|app| {
        app.spawn(async move |cx: &mut AsyncApp| {
            let opened = cx.update(|app| {
                gpui_kit::open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Fullscreen(bounds)),
                        titlebar: None,
                        focus: true,
                        ..Default::default()
                    },
                    app,
                    |window, cx| {
                        let view = cx.new(|cx| SelectView {
                            focus: cx.focus_handle(),
                        });
                        // 让覆盖层自己拿到键盘焦点，否则 Esc 无处可投递
                        let handle = view.read(cx).focus.clone();
                        handle.focus(window, cx);
                        view
                    },
                )
            });
            match opened {
                Ok(task) => match task.await {
                    Ok(_) => tlog("show_overlay: 覆盖窗口已打开"),
                    Err(e) => tlog(&format!("show_overlay: 覆盖窗口打开失败: {e:?}")),
                },
                Err(e) => tlog(&format!("show_overlay: 无法打开覆盖窗口: {e:?}")),
            }
        })
        .detach();
    });
}
