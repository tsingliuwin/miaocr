//! 截图识别的结果浮窗：一小块无边框窗口贴着选区弹出来，里面是识别到的文字，
//! 底下一排按钮：复制、问 AI、关闭。Esc 关闭。
//!
//! 它是独立于主窗口的另一个窗口（主窗口缩在托盘里时也能弹出来）。
//! 同一时间只保留一个：新的结果来了，旧的那个先关掉。

use std::sync::{LazyLock, Mutex};

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::theme::ActiveTheme;
use gpui_kit::assets::IconName;
use gpui_kit::*;

use crate::app::{h_flex, v_flex};
use crate::ocr_worker::Region;

/// 浮窗的内容：识别到的文字，或者一句提示（没识别到文字、识别失败）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PopupKind {
    Text,
    Notice,
}

/// 正在显示的浮窗。
static OPEN: LazyLock<Mutex<Option<AnyWindowHandle>>> = LazyLock::new(|| Mutex::new(None));

/// 浮窗的宽度（逻辑像素）；高度随文字行数变化。
const WIDTH: f32 = 460.;
const MIN_HEIGHT: f32 = 132.;
const MAX_HEIGHT: f32 = 460.;

/// 按文字量估一个高度（逻辑像素）：中文一个字约 14 像素宽、英文约一半，每行能放多少
/// 要按宽度折算成几行，再留出标题和按钮的位置。估少了可以滚动，不至于放不下。
fn height_for(text: &str) -> f32 {
    const CHAR: f32 = 14.;
    const LINE: f32 = 24.;
    const CHROME: f32 = 84.;
    const AVAILABLE: f32 = WIDTH - 48.;
    let rows: f32 = text
        .lines()
        .map(|line| {
            let width: f32 = line
                .chars()
                .map(|c| if c.is_ascii() { CHAR / 2. } else { CHAR })
                .sum();
            (width / AVAILABLE).ceil().max(1.)
        })
        .sum();
    (CHROME + rows.max(1.) * LINE).clamp(MIN_HEIGHT, MAX_HEIGHT)
}

/// 关掉正在显示的浮窗（如果有）。
pub fn close(cx: &mut App) {
    let handle = OPEN.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(handle) = handle {
        let _ = handle.update(cx, |_, window, _| window.remove_window());
    }
}

/// 弹出结果浮窗。`region` 是刚识别的屏幕区域（物理像素），浮窗贴着它放；
/// `None` 时放在屏幕中间。`focus` 为假时窗口不抢前台焦点。
pub fn show(
    text: String,
    kind: PopupKind,
    region: Option<Region>,
    focus: bool,
    cx: &mut App,
) {
    close(cx);
    let bounds = place(region, height_for(&text), cx);
    cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(WIDTH), px(MIN_HEIGHT))),
            kind: WindowKind::PopUp,
            titlebar: None,
            focus,
            ..Default::default()
        },
        move |window, cx| {
            window.set_window_title("截图识别");
            let view = cx.new(|cx| ResultPopup::new(text.clone(), kind, cx));
            let focus_handle = view.read(cx).focus.clone();
            focus_handle.focus(window, cx);
            *OPEN.lock().unwrap_or_else(|e| e.into_inner()) = Some(window.window_handle());
            view
        },
    )
    .detach_and_log_err(cx);
}

/// 算浮窗的位置：优先放在选区正下方，下面放不下就放正上方，都不行再夹进屏幕。
/// 选区的坐标是物理像素，窗口位置要的是逻辑像素，中间按所在显示器的缩放换算。
fn place(region: Option<Region>, height: f32, cx: &App) -> Bounds<Pixels> {
    let popup = size(px(WIDTH), px(height));
    let Some(((left, top, right, bottom), scale)) = crate::platform::monitor_of(region) else {
        // 取不到显示器信息（非 Windows）：放到主显示器中间
        let screen = cx
            .primary_display()
            .map(|display| display.visible_bounds())
            .unwrap_or_else(|| Bounds::new(point(px(0.), px(0.)), size(px(1280.), px(720.))));
        return Bounds::new(
            point(
                screen.origin.x + (screen.size.width - popup.width) / 2.,
                screen.origin.y + (screen.size.height - popup.height) / 2.,
            ),
            popup,
        );
    };
    let popup_w = (WIDTH * scale).round() as i32;
    let popup_h = (height * scale).round() as i32;
    let (x, y) = match region {
        Some((x, y, _w, h)) => {
            let below = y + h as i32 + 12;
            let above = y - popup_h - 12;
            let vertical = if below + popup_h <= bottom || above < top {
                below
            } else {
                above
            };
            (
                x.clamp(left, (right - popup_w).max(left)),
                vertical.clamp(top, (bottom - popup_h).max(top)),
            )
        }
        None => (
            left + (right - left - popup_w) / 2,
            top + (bottom - top - popup_h) / 2,
        ),
    };
    Bounds::new(
        point(px(x as f32 / scale), px(y as f32 / scale)),
        popup,
    )
}

pub struct ResultPopup {
    text: String,
    kind: PopupKind,
    focus: FocusHandle,
}

impl ResultPopup {
    fn new(text: String, kind: PopupKind, cx: &mut Context<Self>) -> Self {
        Self {
            text,
            kind,
            focus: cx.focus_handle(),
        }
    }

    fn copy(&self, window: &mut Window, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(self.text.clone()));
        window.remove_window();
    }

    /// 带着这段文字去「问 AI」：主窗口缩在托盘里的话先把它叫出来。
    fn ask_ai(&self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.text.clone();
        window.remove_window();
        let Some(shell) = crate::app::AppShell::global() else {
            return;
        };
        shell.update(cx, |shell, cx| shell.reveal_and_ask_ai(Some(text), cx));
    }
}

impl Render for ResultPopup {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let focus = self.focus.clone();
        let is_text = self.kind == PopupKind::Text;
        let text_color = if is_text { theme.foreground } else { theme.muted_foreground };

        let header = h_flex()
            .w_full()
            .justify_between()
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(if is_text { "截图识别" } else { "截图识别 · 提示" }.to_string()),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!("{} 字", self.text.chars().count())),
            );

        let body = div()
            .id("popup-text")
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .child(
                div()
                    .w_full()
                    .text_sm()
                    .text_color(text_color)
                    .line_height(relative(1.6))
                    .child(self.text.clone()),
            );

        let mut actions = h_flex().w_full().justify_end().gap_2().child(
            div()
                .flex_1()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("Esc 关闭"),
        );
        if is_text {
            actions = actions
                .child(
                    Button::new("popup-ask-ai")
                        .outline()
                        .compact()
                        .icon(IconName::Sparkles)
                        .label("问 AI")
                        .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                            this.ask_ai(window, cx)
                        })),
                )
                .child(
                    Button::new("popup-copy")
                        .primary()
                        .compact()
                        .icon(IconName::Copy)
                        .label("复制")
                        .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                            this.copy(window, cx)
                        })),
                );
        } else {
            actions = actions.child(
                Button::new("popup-close")
                    .primary()
                    .compact()
                    .label("关闭")
                    .on_click(|_ev, window, _cx| window.remove_window()),
            );
        }

        v_flex()
            .id("popup-root")
            .size_full()
            .track_focus(&focus)
            .on_key_down(|event: &KeyDownEvent, window, _cx| {
                if event.keystroke.key == "escape" {
                    window.remove_window();
                }
            })
            .bg(theme.background)
            .border_1()
            .border_color(theme.border)
            .p_3()
            .gap_2()
            .child(header)
            .child(body)
            .child(actions)
    }
}

#[cfg(test)]
mod tests {
    use super::{height_for, MAX_HEIGHT, MIN_HEIGHT};

    #[test]
    fn height_follows_the_amount_of_text_within_bounds() {
        assert_eq!(height_for("一行"), MIN_HEIGHT);
        // 一长段会折成几行，高度要跟着涨
        let long = "字".repeat(120);
        assert!(height_for(&long) > height_for("短句"), "{}", height_for(&long));
        let ten = height_for(&"字\n".repeat(10));
        assert!(ten > MIN_HEIGHT && ten < MAX_HEIGHT, "{ten}");
        assert_eq!(height_for(&"字\n".repeat(100)), MAX_HEIGHT);
    }
}
