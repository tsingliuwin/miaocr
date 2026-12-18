//! 工具产出的卡片：能放的音频、能看的图片、文件。对话页用它们把工具产出的文件
//! 直接摆在消息里，不用用户自己去文件夹里找。
//!
//! 卡片要的数据（解码好的缩略图、波形）由页面在后台线程准备好再传进来，这里只管画。
//! 音频和图片在卡片上就能用（放、看），不再调用系统的程序打开；要去文件夹里找文件，
//! 把鼠标停在卡片上，卡片外侧会出现操作按钮（见 [`HoverBar`]）。
//! 文件（含视频）没有别的看法，卡片上带着「打开」。

use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::theme::ActiveTheme as _;
use gpui_kit::component::{Disableable as _, Icon, Sizable as _};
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
        .icon(IconName::ExternalLink)
        .label("打开")
        .on_click(move |event, window, cx| on_open(event, window, cx))
}

/// 卡片靠在哪一边：工具产出的卡片靠左，用户消息带的附件靠右。悬停时出现的操作区画在另一边。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CardSide {
    Left,
    Right,
}

/// 鼠标进出「卡片 + 操作区」时告诉页面：页面记下停在哪一张上，重画时把 `hovered` 传回来。
pub(crate) type HoverHandler = Rc<dyn Fn(bool, &mut Window, &mut App)>;

/// 操作区里的一个图标按钮。
pub(crate) struct CardAction {
    pub icon: IconName,
    pub tooltip: String,
    pub on_click: Handler,
}

/// 卡片外侧那条悬停才出现的操作区。数据由页面给，这里只管画。
/// 现在只有「打开所在文件夹」一个按钮，以后要加别的操作就往 `actions` 里放。
pub(crate) struct HoverBar {
    pub side: CardSide,
    pub hovered: bool,
    pub on_hover: HoverHandler,
    pub actions: Vec<CardAction>,
    /// 悬停时显示的说明（选区的尺寸、文件名……）；`None` 就只有按钮
    pub info: Option<String>,
}

/// 操作区里图标按钮的边长（像素；组件的 small 图标按钮就是这么大）
const ACTION_SIZE: f32 = 24.;
/// 操作区里各项之间的间距（像素，等于 `gap_1p5`）
const ACTION_GAP: f32 = 6.;
/// 悬停时说明文字最多占这么宽（像素），再长就截断
const INFO_WIDTH: f32 = 240.;

/// 一张卡片加上它外侧的操作区：鼠标停在卡片或操作区上时，操作区才看得见、点得了。
/// 没悬停时操作区的位置照样留着（按钮按最终大小占位），出现时卡片不会挪动。
fn hover_row(id: String, bar: &HoverBar, card: AnyElement, cx: &App) -> AnyElement {
    let theme = cx.theme().clone();
    let HoverBar {
        side,
        hovered,
        on_hover,
        actions,
        info,
    } = bar;
    let mut group = h_flex().items_center().gap_1p5().h(px(ACTION_SIZE));
    if *hovered {
        let buttons: Vec<AnyElement> = actions
            .iter()
            .enumerate()
            .map(|(n, action)| {
                Button::new(SharedString::from(format!("{id}-action-{n}")))
                    .ghost()
                    .small()
                    .icon(action.icon)
                    .tooltip(action.tooltip.clone())
                    .on_click({
                        let on_click = Rc::clone(&action.on_click);
                        move |event, window, cx| on_click(event, window, cx)
                    })
                    .into_any_element()
            })
            .collect();
        // 说明文字排在按钮后面；靠右的卡片反过来，文字离卡片最远
        let info = info.as_ref().map(|info| {
            div()
                .max_w(px(INFO_WIDTH))
                .min_w_0()
                .truncate()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(info.clone())
                .into_any_element()
        });
        group = match side {
            CardSide::Left => group.children(buttons).children(info),
            CardSide::Right => group.children(info).children(buttons),
        };
    } else {
        // 占位：宽度等于按钮排开之后的宽度
        let reserved = actions.len() as f32 * ACTION_SIZE + actions.len().saturating_sub(1) as f32 * ACTION_GAP;
        group = group.child(div().w(px(reserved)));
    }
    let on_hover = Rc::clone(on_hover);
    let row = h_flex()
        .id(SharedString::from(format!("{id}-hover")))
        .items_center()
        .gap_1p5()
        .on_hover(move |hovered, window, cx| on_hover(*hovered, window, cx));
    match side {
        CardSide::Left => row.child(card).child(group),
        CardSide::Right => row.child(group).child(card),
    }
    .into_any_element()
}

/// 音频卡：播放 / 暂停 + 波形 + 时间，卡片直接放，不调用系统的播放器；不画边框，
/// 用一层底色衬出来。传了 `bar` 的话卡片外侧有悬停才出现的操作区（[`HoverBar`]）；
/// 资产库的预览不传，那一页自己的「打开 / 所在文件夹」在页头上。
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
    bar: Option<HoverBar>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme().clone();
    let ready = peaks.is_some();
    let played = playing.then(|| (position / seconds.max(0.01)) as f32);
    let body: AnyElement = match peaks {
        Some(peaks) => waveform_with_height(peaks, played, px(28.), cx),
        // 卡片自己有底色了，占位条要用另一种灰才看得见
        None => div().h(px(28.)).rounded_full().bg(theme.muted_foreground.opacity(0.3)).into_any_element(),
    };
    let card = h_flex()
        // 卡片连同操作区是按内容排宽度的，卡片自己定宽（最宽 420）
        .w(px(420.))
        .max_w_full()
        .gap_3()
        .py_2()
        .pl_2()
        .pr_3()
        .rounded_lg()
        // 不画边框，用一层底色把卡片从页面里衬出来
        .bg(theme.muted)
        .child(
            Button::new(SharedString::from(format!("{id}-play")))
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
        .into_any_element();
    match bar {
        Some(bar) => hover_row(id, &bar, card, cx),
        None => card,
    }
}

/// 图片卡：缩略图，在对话里直接看，不调用系统的看图程序；给了 `on_open` 的话点一下打开预览
/// （资产库的预览不给，那一页只看缩略图）。解码好之前按真实比例留出一块占位，图出来时卡片不会跳一下。
/// 传了 `bar` 的话，说明（选区的尺寸、文件名，`HoverBar::info`）和操作都在悬停时出现在卡片外侧，
/// 图片下面不常驻文字。
pub(crate) fn image_card(
    id: String,
    width: u32,
    height: u32,
    preview: Option<Arc<RenderImage>>,
    bar: Option<HoverBar>,
    on_open: Option<Handler>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme().clone();
    // 显示区域最长 360×270；本来就不大的图按原尺寸显示
    let fit = (360.0 / f64::from(width.max(1)))
        .min(270.0 / f64::from(height.max(1)))
        .min(1.0);
    let shown_width = px((f64::from(width) * fit).round().max(1.0) as f32);
    let shown_height = px((f64::from(height) * fit).round().max(1.0) as f32);
    let picture: AnyElement = match preview {
        Some(preview) => img(preview)
            .size_full()
            .object_fit(ObjectFit::Contain)
            .into_any_element(),
        None => div().size_full().into_any_element(),
    };
    let card = div()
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
        .child(picture);
    let card: AnyElement = match on_open {
        Some(on_open) => card
            .id(SharedString::from(format!("{id}-open")))
            .cursor_pointer()
            .on_click(move |event, window, cx| on_open(event, window, cx))
            // 登记给 gpui_kit::driver 和界面测试（点卡片打开预览，是预览的入口）；没开 test-support 特性时什么也不做
            .test_support()
            .into_any_element(),
        None => card.into_any_element(),
    };
    match bar {
        Some(bar) => hover_row(id, &bar, card, cx),
        None => card,
    }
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
