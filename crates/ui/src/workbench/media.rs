//! 工具产出的卡片：能放的音频、能点开看的图片、文件。对话页用它们把工具产出的文件
//! 直接摆在消息里，不用用户自己去文件夹里找。
//!
//! 卡片要的数据（解码好的缩略图、波形）由页面在后台线程准备好再传进来，这里只管画。

use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::theme::ActiveTheme as _;
use gpui_kit::component::{Disableable as _, Icon};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::audio::waveform_with_height;
use super::format_duration;
use crate::app::{h_flex, v_flex};

type Handler = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

fn open_button(id: String, on_open: Handler) -> Button {
    Button::new(SharedString::from(id))
        .ghost()
        .compact()
        .icon(IconName::FolderOpen)
        .label("打开")
        .on_click(move |event, window, cx| on_open(event, window, cx))
}

/// 音频卡：播放 / 暂停 + 波形 + 时间 + 打开。
///
/// `peaks` 是波形，还没解码好时是 `None`（先画一条占位，播放按钮也先不可点）；
/// `playing` 表示这条正在放，`position` 是它已经播到的秒数。
#[allow(clippy::too_many_arguments)]
pub(crate) fn audio_card(
    id: String,
    label: &str,
    seconds: f64,
    peaks: Option<Arc<Vec<f32>>>,
    playing: bool,
    position: f64,
    on_toggle: Handler,
    on_open: Handler,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme().clone();
    let id = |suffix: &str| format!("{id}-{suffix}");
    let ready = peaks.is_some();
    let played = playing.then(|| (position / seconds.max(0.01)) as f32);
    let body: AnyElement = match peaks {
        Some(peaks) => waveform_with_height(peaks, played, px(28.), cx),
        None => div().h(px(28.)).rounded_full().bg(theme.muted).into_any_element(),
    };
    h_flex()
        .w_full()
        .max_w(px(420.))
        .gap_3()
        .py_2()
        .pl_2()
        .pr_3()
        .rounded_lg()
        .border_1()
        .border_color(theme.border)
        .bg(theme.background)
        .child(
            Button::new(SharedString::from(id("play")))
                .primary()
                .compact()
                .icon(if playing {
                    IconName::Pause
                } else {
                    IconName::Play
                })
                .disabled(!ready)
                // 卡片上显示的是时间，说明文字放到提示里
                .tooltip(label.to_string())
                .on_click(move |event, window, cx| on_toggle(event, window, cx)),
        )
        .child(div().flex_1().min_w_0().child(body))
        .child(
            div()
                .flex_none()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(format!(
                    "{} / {}",
                    format_duration(if playing { position } else { 0.0 }),
                    format_duration(seconds)
                )),
        )
        .child(open_button(id("open"), on_open))
        .into_any_element()
}

/// 图片卡：缩略图，点一下用系统看图工具打开。解码好之前按真实比例留出一块占位，
/// 图出来时卡片不会跳一下。
pub(crate) fn image_card(
    id: String,
    label: &str,
    width: u32,
    height: u32,
    preview: Option<Arc<RenderImage>>,
    on_open: Handler,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme().clone();
    // 显示区域最长 360×270；本来就不大的图按原尺寸显示
    let fit = (360.0 / f64::from(width.max(1)))
        .min(270.0 / f64::from(height.max(1)))
        .min(1.0);
    let shown_width = px((f64::from(width) * fit).round().max(1.0) as f32);
    let shown_height = px((f64::from(height) * fit).round().max(1.0) as f32);
    let id = |suffix: &str| format!("{id}-{suffix}");
    let picture: AnyElement = match preview {
        Some(preview) => img(preview)
            .size_full()
            .object_fit(ObjectFit::Contain)
            .into_any_element(),
        None => div().size_full().into_any_element(),
    };
    v_flex()
        .max_w(px(360.))
        .gap_1p5()
        .child(
            div()
                .id(SharedString::from(id("open")))
                .cursor_pointer()
                .flex_none()
                .w(shown_width)
                .h(shown_height)
                .overflow_hidden()
                .rounded_md()
                .border_1()
                .border_color(theme.border)
                .bg(theme.muted)
                .when(theme.shadow, |this| {
                    this.shadow(vec![BoxShadow {
                        color: hsla(0., 0., 0., 0.06),
                        offset: point(px(0.), px(1.)),
                        blur_radius: px(3.),
                        spread_radius: px(0.),
                        inset: false,
                    }])
                })
                .child(picture)
                .on_click({
                    let on_open = Rc::clone(&on_open);
                    move |event, window, cx| on_open(event, window, cx)
                }),
        )
        .child(
            h_flex()
                .gap_2()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(div().flex_1().min_w_0().truncate().child(label.to_string()))
                .child(open_button(id("open-button"), on_open)),
        )
        .into_any_element()
}

/// 文件卡：图标 + 名字 + 打开。视频也走这个：gpui 没有视频元素，对话里放不了，
/// 先用系统的播放器打开。
pub(crate) fn file_card(
    id: String,
    name: &str,
    label: &str,
    icon: IconName,
    on_open: Handler,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme().clone();
    h_flex()
        .w_full()
        .max_w(px(420.))
        .gap_3()
        .p_2p5()
        .px_3()
        .rounded_lg()
        .border_1()
        .border_color(theme.border)
        .bg(theme.background)
        .child(Icon::new(icon).size_5().flex_none().text_color(theme.muted_foreground))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_0p5()
                .child(div().text_sm().truncate().child(name.to_string()))
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .truncate()
                        .child(label.to_string()),
                ),
        )
        .child(open_button(format!("{id}-open"), on_open))
        .into_any_element()
}
