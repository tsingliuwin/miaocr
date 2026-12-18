//! 工作台页面共用的小部件：页头、卡片、输入按钮条、拖放目标、线程数步进器、另存为。
//! 音频页面用的小部件在 `audio` 里；对话里展示工具产出（音频、图片、文件）的卡片在 `media` 里。

use std::path::PathBuf;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::Button;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::theme::{ActiveTheme, Theme};
use gpui_kit::component::Icon;
use gpui_kit::{prelude::FluentBuilder as _, *};
use modelhub::PackStatus;

use crate::app::{h_flex, v_flex};
use crate::logging::tlog;
use crate::settings::AppSettings;

mod audio;
mod media;

pub(crate) use audio::{
    engine_banner, format_duration, labeled_row, level_meter, packs_banner, select_control,
    status_chips, track_file_drops, waveform, AudioHost, AudioPlayer, WAVE_BUCKETS, FileDrop,
    ParamPick,
};
pub(crate) use media::{audio_card, file_card, image_card, CardAction, CardSide, HoverBar};

/// 页面顶部的标题行：左边是标题和说明，右边放这个页面的主要操作。
///
/// 宽度不够时先让左边的说明折行，右边（状态标签、按钮）保持完整；左边要被挤到 300px 以下时，
/// 右边整块换到下一行靠右，说明拿回整行宽度。
pub(crate) fn page_header(
    title: &str,
    description: &str,
    right: AnyElement,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    h_flex()
        .w_full()
        .flex_wrap()
        .justify_end()
        .gap_3()
        .child(
            v_flex()
                .min_w_0()
                .flex_grow_1()
                .flex_basis(px(300.))
                .gap_0p5()
                .child(div().text_lg().text_color(theme.foreground).child(title.to_string()))
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(description.to_string()),
                ),
        )
        .child(div().flex_none().child(right))
        .into_any_element()
}

/// 带边框的卡片容器。
pub(crate) fn card(cx: &App) -> Div {
    let theme = cx.theme();
    v_flex()
        .rounded_lg()
        .border_1()
        .border_color(theme.border)
        .bg(theme.group_box)
}

/// 分组小标题。
pub(crate) fn section_title(text: &str, cx: &App) -> Div {
    let theme = cx.theme();
    div()
        .text_sm()
        .text_color(theme.foreground)
        .child(text.to_string())
}

/// 一条 1px 的分隔线。
pub(crate) fn divider(theme: &Theme) -> Div {
    div()
        .w_full()
        .h(px(1.))
        .flex_none()
        .bg(theme.border)
}

/// 模型包状态对应的标签文字与颜色。
pub(crate) fn pack_tag(status: &PackStatus) -> Tag {
    match status {
        PackStatus::Ready => Tag::success().child("已就绪"),
        PackStatus::Downloading { done, total, .. } => {
            let pct = if *total > 0 {
                (*done as f32 / *total as f32 * 100.0) as u32
            } else {
                0
            };
            Tag::info().child(format!("下载中 {pct}%"))
        }
        PackStatus::Missing { partial } if *partial > 0 => Tag::warning().child("已暂停"),
        PackStatus::Missing { .. } => Tag::secondary().child("未下载"),
        PackStatus::Failed(_) => Tag::danger().child("下载失败"),
        PackStatus::Unknown => Tag::secondary().child("检测中"),
    }
}

/// 推理线程数控件：`[−] 自动（8） [+]`，改完立即生效并保存。
pub(crate) fn threads_stepper(
    settings: &Entity<AppSettings>,
    id: &'static str,
    cx: &mut App,
) -> AnyElement {
    let theme = cx.theme();
    let current = settings.read(cx).threads;
    let shown = if current == 0 {
        format!("自动（{}）", infer::default_threads())
    } else {
        current.to_string()
    };
    let dec = settings.clone();
    let inc = settings.clone();
    h_flex()
        .gap_1()
        .child(
            Button::new(SharedString::from(format!("{id}-threads-dec")))
                .outline()
                .compact()
                .icon(IconName::Minus)
                // 图标按钮的无障碍名字（读屏软件念出来用），界面上不显示
                .accessibility_label("减少线程数")
                .on_click(move |_ev, _w, cx| adjust_threads(&dec, -1, cx)),
        )
        .child(
            div()
                .min_w(px(72.))
                .text_center()
                .text_sm()
                .text_color(theme.foreground)
                .child(shown),
        )
        .child(
            Button::new(SharedString::from(format!("{id}-threads-inc")))
                .outline()
                .compact()
                .icon(IconName::Plus)
                .accessibility_label("增加线程数")
                .on_click(move |_ev, _w, cx| adjust_threads(&inc, 1, cx)),
        )
        .into_any_element()
}

fn adjust_threads(settings: &Entity<AppSettings>, delta: i32, cx: &mut App) {
    let auto = infer::default_threads() as i32;
    let base = {
        let current = settings.read(cx).threads as i32;
        if current == 0 {
            auto
        } else {
            current
        }
    };
    settings.update(cx, |s, _| {
        s.threads = (base + delta).clamp(1, 32) as usize;
        s.save();
    });
    // 已经加载的模型用的是旧线程数，卸载后下次使用按新设置加载。
    infer::SessionCache::global().unload_all();
    infer::init(settings.read(cx).threads_or_default());
}

/// 弹出「另存为」并把文本写进去。返回接收器，调用方一般不用管结果。
/// 对话框从今天的产出目录（`~/.miaocr/output/<日期>`）开始。
pub(crate) fn save_text(text: String, suggested_name: &str, cx: &mut App) {
    let dir: PathBuf = crate::settings::output_dir_today();
    let receiver = cx.prompt_for_new_path(&dir, Some(suggested_name));
    cx.spawn(async move |_cx: &mut AsyncApp| {
        if let Ok(Ok(Some(path))) = receiver.await {
            if let Err(e) = std::fs::write(&path, &text) {
                tlog(&format!("保存失败 {}: {e}", path.display()));
            }
        }
    })
    .detach();
}

/// 提示条自动消失的时长。
pub(crate) const HINT_WINDOW: std::time::Duration = std::time::Duration::from_secs(4);

/// 后台解码好的一张输入图片。`label` 是给人看的来源说明（文件名等）。
pub struct LoadedImage {
    pub label: String,
    pub image: anyhow::Result<image::DynamicImage>,
}

/// 能接收图片输入的页面。输入按钮条和拖放目标只认这个接口，
/// 页面只需要实现「收到一批图片」和「给用户一句话」。
pub(crate) trait ImageInput: Sized + 'static {
    /// 收到一批后台解码好的图片，其中可能有解码失败的。
    fn receive_images(&mut self, images: Vec<LoadedImage>, cx: &mut Context<Self>);
    /// 输入环节出了状况（剪贴板没有图片、文件打不开），给用户一句话。
    fn input_hint(&mut self, message: String, cx: &mut Context<Self>);

    /// 页面直接拿到一张已经解码好的图片（截图等）。
    fn receive_image(&mut self, image: image::DynamicImage, label: &str, cx: &mut Context<Self>) {
        self.receive_images(
            vec![LoadedImage {
                label: label.to_string(),
                image: Ok(image),
            }],
            cx,
        );
    }

    /// 收到一组文件路径：只留图片，其余的提示一句。
    fn receive_paths(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        let (images, others): (Vec<PathBuf>, Vec<PathBuf>) = paths
            .into_iter()
            .partition(|p| crate::images::file_kind(p) == crate::images::FileKind::Image);
        if !others.is_empty() {
            self.input_hint(format!("{} 个文件不是图片，已跳过", others.len()), cx);
        }
        decode_images(
            images,
            cx,
            |this, loaded, cx| this.receive_images(loaded, cx),
        );
    }

    /// 弹出文件选择框，把选中的图片加进来。
    fn pick_files(&mut self, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("选择图片".into()),
        });
        cx.spawn(async move |this, cx| {
            let picked = receiver.await;
            let _ = this.update(cx, |this, cx| {
                if let Ok(Ok(Some(files))) = picked {
                    this.receive_paths(files, cx);
                }
            });
        })
        .detach();
    }

    /// 读取剪贴板里的图片。
    fn paste_image(&mut self, cx: &mut Context<Self>) {
        match crate::images::clipboard_image_source(cx) {
            Some(source) => crate::images::decode_source(
                source,
                cx,
                |this, image, cx| match image {
                    Some(img) => this.receive_image(img, "剪贴板", cx),
                    None => this.input_hint("剪贴板里的图片无法解码".into(), cx),
                },
            ),
            None => self.input_hint("剪贴板里没有图片".into(), cx),
        }
    }

    /// 截图入口：框选一块屏幕，当成一张图片。默认不提供。
    fn capture(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {}
    /// 这个页面要不要显示截图按钮。
    fn wants_capture(&self) -> bool {
        false
    }
    /// 有文件拖放进来。
    fn files_dropped(&mut self, files: Vec<PathBuf>, cx: &mut Context<Self>) {
        self.receive_paths(files, cx);
    }
    /// 有东西拖过页面（用来高亮投放区）。
    fn drag_over(&mut self, _cx: &mut Context<Self>) {}
}

/// 在后台线程解码一组图片文件，完成后把结果交给 `apply`（回到界面线程）。
/// 读图和解码都慢，绝不能卡住界面线程。
pub(crate) fn decode_images<V: 'static>(
    paths: Vec<PathBuf>,
    cx: &mut Context<V>,
    apply: impl FnOnce(&mut V, Vec<LoadedImage>, &mut Context<V>) + 'static,
) {
    let task = cx.background_spawn(async move {
        paths
            .into_iter()
            .map(|path| {
                let label = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string());
                let image = crate::images::load_image(&path);
                LoadedImage { label, image }
            })
            .collect::<Vec<_>>()
    });
    cx.spawn(async move |this, cx| {
        let loaded = task.await;
        let _ = this.update(cx, |page, cx| apply(page, loaded, cx));
    })
    .detach();
}

/// 输入按钮条：选择文件 / 粘贴图片 /（可选）截图。
/// `with_capture` 由调用方从页面上读好传进来：渲染过程中不能再读页面自己的实体。
pub(crate) fn input_actions<V: ImageInput>(
    prefix: &'static str,
    with_capture: bool,
    cx: &mut Context<V>,
) -> AnyElement {
    h_flex()
        .flex_wrap()
        .gap_2()
        .child(
            Button::new(SharedString::from(format!("{prefix}-pick")))
                .outline()
                .compact()
                .icon(IconName::FolderOpen)
                .label("选择文件")
                .on_click(cx.listener(|this, _ev: &ClickEvent, _w, cx| this.pick_files(cx))),
        )
        .child(
            Button::new(SharedString::from(format!("{prefix}-paste")))
                .outline()
                .compact()
                .icon(IconName::Clipboard)
                .label("粘贴图片")
                .on_click(cx.listener(|this, _ev: &ClickEvent, _w, cx| this.paste_image(cx))),
        )
        .when(with_capture, |this| {
            this.child(
                Button::new(SharedString::from(format!("{prefix}-capture")))
                    .outline()
                    .compact()
                    .icon(IconName::Camera)
                    .label("截图")
                    .on_click(
                        cx.listener(|this, _ev: &ClickEvent, window, cx| this.capture(window, cx)),
                    ),
            )
        })
        .into_any_element()
}

/// 把一个容器变成文件拖放目标：拖过时通知页面，松手时交出路径。
/// 调用方先给它 `.id(..)`。
pub(crate) fn track_drops<V: ImageInput>(el: Stateful<Div>, cx: &mut Context<V>) -> Stateful<Div> {
    el.on_drag_move(cx.listener(|this, _ev: &DragMoveEvent<ExternalPaths>, _w, cx| {
        this.drag_over(cx);
    }))
    .on_drop(cx.listener(|this, paths: &ExternalPaths, _w, cx| {
        this.files_dropped(paths.paths().to_vec(), cx);
    }))
}

/// 空的投放占位：虚线框 + 一句话。
pub(crate) fn drop_placeholder(text: &str, highlighted: bool, cx: &App) -> AnyElement {
    let theme = cx.theme();
    v_flex()
        .w_full()
        .items_center()
        .gap_1p5()
        .py_5()
        .px_3()
        .border_1()
        .border_dashed()
        .rounded_md()
        .border_color(if highlighted {
            theme.primary
        } else {
            theme.border
        })
        .when(highlighted, |this| this.bg(theme.accent))
        .child(
            Icon::new(IconName::ImagePlus)
                .size_5()
                .text_color(theme.muted_foreground),
        )
        .child(div().text_xs().text_color(theme.muted_foreground).child(text.to_string()))
        .into_any_element()
}

/// 输入图片在列表里的小缩略图。
pub(crate) fn thumb(image: &image::DynamicImage, cx: &App) -> AnyElement {
    let theme = cx.theme();
    div()
        .flex_none()
        .size(px(48.))
        .rounded_md()
        .overflow_hidden()
        .border_1()
        .border_color(theme.border)
        .bg(theme.muted)
        .flex()
        .items_center()
        .justify_center()
        .child(
            img(crate::images::render_image(image, crate::images::THUMB_EDGE))
                .size_full()
                .object_fit(ObjectFit::Contain),
        )
        .into_any_element()
}

/// 条目的状态标签：排队 / 处理中 / 完成 / 失败。
pub(crate) fn state_tag(state: &ItemProgress) -> Tag {
    match state {
        ItemProgress::Queued => Tag::secondary().child("排队中"),
        ItemProgress::Running { .. } => Tag::info().child("处理中"),
        ItemProgress::Done(_) => Tag::success().child("完成"),
        ItemProgress::Failed(_) => Tag::danger().child("失败"),
        ItemProgress::Idle => Tag::secondary().child("未处理"),
    }
}

/// 一个输入条目在队列里的进度。
#[derive(Debug, Clone, PartialEq)]
pub enum ItemProgress {
    /// 还没轮到，或者被取消后停在这里。
    Idle,
    Queued,
    Running {
        fraction: f32,
        message: String,
    },
    Done(std::time::Duration),
    Failed(String),
}

impl ItemProgress {
    /// 状态后面的一句补充说明。
    pub fn detail(&self) -> Option<String> {
        match self {
            ItemProgress::Idle | ItemProgress::Queued | ItemProgress::Done(_) => None,
            ItemProgress::Running { message, .. } => Some(message.clone()),
            ItemProgress::Failed(msg) => Some(msg.clone()),
        }
    }
}

/// 有分段切换控件的页面。
pub(crate) trait Segmented: Sized + 'static {
    /// 用户点了第 `index` 个分段。
    fn pick_segment(&mut self, index: usize, cx: &mut Context<Self>);
}

/// 横排的分段切换：`options` 是（元素 id 后缀，文字，图标，是否选中）。
pub(crate) fn segmented<V: Segmented>(
    cx: &mut Context<V>,
    options: &[(&'static str, &str, IconName, bool)],
) -> AnyElement {
    let theme = cx.theme();
    let mut row = h_flex()
        .w_full()
        .p_0p5()
        .gap_0p5()
        .rounded_lg()
        .border_1()
        .border_color(theme.border);
    for (index, (id, label, icon, active)) in options.iter().enumerate() {
        let tab = h_flex()
            .flex_1()
            .justify_center()
            .gap_1p5()
            .px_2()
            .py_1p5()
            .rounded_md()
            .text_sm()
            .cursor_pointer()
            .text_color(if *active {
                theme.primary
            } else {
                theme.muted_foreground
            })
            .when(*active, |this| this.bg(theme.accent))
            .child(Icon::new(*icon).size_4())
            .child(label.to_string())
            .id(SharedString::from(format!("segment-{id}")));
        let tab = tab.on_click(cx.listener(move |this, _ev: &ClickEvent, _w, cx| {
            this.pick_segment(index, cx)
        }));
        row = row.child(tab);
    }
    row.into_any_element()
}
