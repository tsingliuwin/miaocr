//! 资产库：看、听、用「问 AI」和各个工具产出的文件。产出都在数据目录的 `output/` 下
//!（按日期分目录，见 `miaocr_cli::paths`），这里递归扫出来列成一张表：左边是列表，右边是选中的那一个。
//! 音频能直接放，图片能看，文本文档显示开头一段；每个都能用系统程序打开、找到所在文件夹、删除。

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use audio::Pcm;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants, Toggle, ToggleGroup};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::theme::ActiveTheme;
use gpui_kit::component::Icon;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use smol::Timer;

use crate::app::{h_flex, v_flex};
use crate::logging::tlog;
use crate::workbench::{
    audio_card, file_card, image_card, page_header, AudioHost, AudioPlayer, WAVE_BUCKETS,
};

/// 停在这一页时多久重新扫一次。
const RESCAN: Duration = Duration::from_secs(5);
/// 删除需要二次确认，这段时间内按钮显示「确认删除」。
const CONFIRM_WINDOW: Duration = Duration::from_secs(4);
/// 操作提示显示的时长。
const HINT_WINDOW: Duration = Duration::from_secs(4);
/// 文本文档最多读多少字节、最多显示多少行。
const TEXT_BYTES: u64 = 256 * 1024;
const TEXT_LINES: usize = 500;
/// 图片预览的最长边（像素）。
const PREVIEW_EDGE: u32 = 720;
/// 左边列表的宽度。
const LIST_WIDTH: Pixels = px(330.);

/// 当成文本文档显示的扩展名。
const TEXT_EXTENSIONS: &[&str] = &[
    "txt", "srt", "vtt", "md", "csv", "json", "log", "xml", "html", "htm", "yaml", "yml", "toml",
    "ini",
];

/// 产出按能怎么预览分的四类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AssetKind {
    Audio,
    Image,
    Text,
    Other,
}

impl AssetKind {
    fn of(path: &Path) -> Self {
        match crate::images::file_kind(path) {
            crate::images::FileKind::Image => Self::Image,
            crate::images::FileKind::Audio => Self::Audio,
            crate::images::FileKind::Other => {
                let extension = path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                if TEXT_EXTENSIONS.contains(&extension.as_str()) {
                    Self::Text
                } else {
                    Self::Other
                }
            }
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Audio => "音频",
            Self::Image => "图片",
            Self::Text => "文档",
            Self::Other => "文件",
        }
    }

    fn icon(self) -> IconName {
        match self {
            Self::Audio => IconName::Music,
            Self::Image => IconName::Image,
            Self::Text => IconName::FileText,
            Self::Other => IconName::File,
        }
    }
}

/// 列表右上的筛选。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Filter {
    All,
    Audio,
    Image,
    Text,
}

impl Filter {
    fn matches(self, asset: &Asset) -> bool {
        match self {
            Self::All => true,
            Self::Audio => asset.kind == AssetKind::Audio,
            Self::Image => asset.kind == AssetKind::Image,
            Self::Text => asset.kind == AssetKind::Text,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::All => "全部",
            Self::Audio => "音频",
            Self::Image => "图片",
            Self::Text => "文档",
        }
    }
}

/// 列表里的一项。
#[derive(Debug, Clone)]
struct Asset {
    path: PathBuf,
    kind: AssetKind,
    bytes: u64,
    modified: SystemTime,
}

/// 选中那一项的预览数据，在后台解码。
enum Preview {
    Audio {
        pcm: Arc<Pcm>,
        peaks: Arc<Vec<f32>>,
    },
    Image {
        image: Arc<RenderImage>,
        width: u32,
        height: u32,
    },
    Text {
        text: String,
        truncated: bool,
    },
}

/// 列出 `root` 下的全部文件（递归），新的在前。目录和链接不进去。
fn scan(root: &Path) -> Vec<Asset> {
    fn walk(dir: &Path, out: &mut Vec<Asset>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            // `DirEntry::metadata` 不穿过链接：目录联接、符号链接在这里既不是目录也不是文件，跳过
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                walk(&path, out);
            } else if meta.is_file() {
                out.push(Asset {
                    kind: AssetKind::of(&path),
                    path,
                    bytes: meta.len(),
                    modified: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                });
            }
        }
    }
    let mut assets = Vec::new();
    walk(root, &mut assets);
    assets.sort_by(|a, b| b.modified.cmp(&a.modified).then_with(|| a.path.cmp(&b.path)));
    assets
}

/// 文本文档的开头：最多读 [`TEXT_BYTES`] 字节。返回（内容，后面还有没有）。
fn read_text_head(path: &Path) -> Option<(String, bool)> {
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(TEXT_BYTES).read_to_end(&mut bytes).ok()?;
    let truncated = bytes.len() as u64 >= TEXT_BYTES;
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if truncated {
        // 截断处可能切在半个汉字上，有损转换会在末尾留下一个替换符
        text = text.trim_end_matches('\u{fffd}').to_string();
    }
    Some((text, truncated))
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

pub struct AssetsPage {
    /// 产出目录：数据目录下的 `output`。
    root: PathBuf,
    assets: Vec<Asset>,
    filter: Filter,
    selected: Option<PathBuf>,
    /// 选中那一项解码好的预览，以及它是哪个文件的。
    preview: Option<(PathBuf, Preview)>,
    /// 换了选中的那一项就加一：迟到的那次解码结果不要了。
    preview_generation: u64,
    /// 正在放的那条音频；同一时间只放一段。键是文件路径。
    player: AudioPlayer<PathBuf>,
    scanning: bool,
    /// 上一次扫描是什么时候；`None` 是还没扫过（一进页面就扫）。
    last_scan: Option<Instant>,
    confirm_delete: Option<(PathBuf, Instant)>,
    /// 页头下面的一句提示、出现的时间、是不是出错。
    hint: Option<(String, Instant, bool)>,
}

impl AssetsPage {
    pub fn new() -> Self {
        Self {
            root: miaocr_cli::paths::output_root_in(&crate::settings::data_dir()),
            assets: Vec::new(),
            filter: Filter::All,
            selected: None,
            preview: None,
            preview_generation: 0,
            player: AudioPlayer::default(),
            scanning: false,
            last_scan: None,
            confirm_delete: None,
            hint: None,
        }
    }

    /// 停在这一页时外壳隔一会儿调一次：到点就重新扫。
    pub(crate) fn tick(&mut self, cx: &mut Context<Self>) {
        if !self.scanning && self.last_scan.is_none_or(|at| at.elapsed() >= RESCAN) {
            self.scan(cx);
        }
    }

    fn scan(&mut self, cx: &mut Context<Self>) {
        self.scanning = true;
        self.last_scan = Some(Instant::now());
        let root = self.root.clone();
        let task = cx.background_spawn(async move { scan(&root) });
        cx.spawn(async move |this, cx| {
            let assets = task.await;
            let _ = this.update(cx, |page, cx| {
                page.scanning = false;
                page.assets = assets;
                // 选中的那一项还在就接着选它；不在了（被删了）就清掉
                let gone = page
                    .selected
                    .as_ref()
                    .is_some_and(|path| !page.assets.iter().any(|asset| &asset.path == path));
                if gone {
                    page.selected = None;
                    page.preview = None;
                }
                page.confirm_delete = page
                    .confirm_delete
                    .take()
                    .filter(|(path, _)| page.assets.iter().any(|asset| &asset.path == path));
                cx.notify();
            });
        })
        .detach();
    }

    fn selected_asset(&self) -> Option<&Asset> {
        let selected = self.selected.as_ref()?;
        self.assets.iter().find(|asset| &asset.path == selected)
    }

    fn select(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if self.selected.as_ref() == Some(&path) {
            return;
        }
        self.selected = Some(path);
        self.confirm_delete = None;
        // 换了选中的那一项：原来那条语音的卡片不见了，没有地方停它，所以现在就停
        self.player.stop();
        self.load_preview(cx);
        cx.notify();
    }

    /// 选中那一项的缩略图、波形、开头一段，在后台读回来。
    fn load_preview(&mut self, cx: &mut Context<Self>) {
        let Some(asset) = self.selected_asset().cloned() else {
            return;
        };
        if self
            .preview
            .as_ref()
            .is_some_and(|(path, _)| *path == asset.path)
        {
            return;
        }
        self.preview = None;
        self.preview_generation += 1;
        let generation = self.preview_generation;
        let path = asset.path.clone();
        let load_path = path.clone();
        let task = match asset.kind {
            AssetKind::Audio => Some(cx.background_spawn(async move {
                audio::decode::decode_file(&load_path, &audio::cancel_token()).ok().map(|pcm| {
                    Preview::Audio {
                        peaks: Arc::new(pcm.waveform(WAVE_BUCKETS)),
                        pcm: Arc::new(pcm),
                    }
                })
            })),
            AssetKind::Image => Some(cx.background_spawn(async move {
                crate::images::load_image(&load_path).ok().map(|image| Preview::Image {
                    width: image.width(),
                    height: image.height(),
                    image: crate::images::render_image_visible(&image, PREVIEW_EDGE),
                })
            })),
            AssetKind::Text => Some(cx.background_spawn(async move {
                read_text_head(&load_path).map(|(text, truncated)| Preview::Text { text, truncated })
            })),
            // 其它文件没有可预览的内容
            AssetKind::Other => None,
        };
        let Some(task) = task else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let preview = task.await;
            let _ = this.update(cx, |page, cx| {
                if page.preview_generation != generation {
                    return;
                }
                page.preview = preview.map(|preview| (path, preview));
                cx.notify();
            });
        })
        .detach();
    }

    fn toggle_play(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.selected.clone() else {
            return;
        };
        let Some((_, Preview::Audio { pcm, .. })) = self.preview.as_ref() else {
            return;
        };
        let pcm = Arc::clone(pcm);
        self.player.toggle(path, pcm, cx);
    }

    /// 用系统默认的程序打开。
    fn open(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        cx.open_with_system(&path);
    }

    fn reveal(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        crate::images::reveal_path(&path, cx);
    }

    /// 第一次点变成「确认删除」，在时限内再点才真删。
    fn click_delete(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.selected.clone() else {
            return;
        };
        let armed = self
            .confirm_delete
            .as_ref()
            .is_some_and(|(armed, at)| *armed == path && at.elapsed() < CONFIRM_WINDOW);
        if !armed {
            self.confirm_delete = Some((path, Instant::now()));
            cx.notify();
            return;
        }
        self.confirm_delete = None;
        // 列表本来就从产出目录里扫出来；这里再挡一道，别的地方的文件删不得
        if !path.starts_with(&self.root) {
            self.show_hint("只能删除产出目录里的文件".into(), true, cx);
            return;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => {
                if self.player.playing(&path).is_some() {
                    self.player.stop();
                }
                let name = file_name(&path);
                self.selected = None;
                self.preview = None;
                self.show_hint(format!("已删除 {name}"), false, cx);
                self.scan(cx);
            }
            Err(e) => self.show_hint(format!("删除失败：{e}"), true, cx),
        }
    }

    fn show_hint(&mut self, message: String, error: bool, cx: &mut Context<Self>) {
        tlog(&format!("assets: {message}"));
        self.hint = Some((message, Instant::now(), error));
        cx.notify();
        cx.spawn(async move |this, cx| {
            Timer::after(HINT_WINDOW).await;
            let _ = this.update(cx, |this, cx| {
                this.hint = None;
                cx.notify();
            });
        })
        .detach();
    }

    // ── 渲染 ────────────────────────────────────────────────────────────────

    fn filter_control(&self, cx: &mut Context<Self>) -> AnyElement {
        const OPTIONS: [Filter; 4] = [Filter::All, Filter::Audio, Filter::Image, Filter::Text];
        let mut group = ToggleGroup::new("assets-filter").segmented().single();
        for (index, option) in OPTIONS.iter().enumerate() {
            group = group.child(
                Toggle::new(SharedString::from(format!("assets-filter-{index}")))
                    .label(option.label())
                    .checked(self.filter == *option),
            );
        }
        // 分组会接管每个按钮自己的点击回调，只能用分组级的回调判断点的是哪一项
        group
            .on_click(cx.listener(|this, states: &Vec<bool>, _window, cx| {
                // single 模式下点已经选中的那一项会全部变成未选中，这时保持原样
                if let Some(option) = states
                    .iter()
                    .position(|&on| on)
                    .and_then(|index| OPTIONS.get(index).copied())
                {
                    this.filter = option;
                    cx.notify();
                }
            }))
            .into_any_element()
    }

    fn render_list(&self, shown: &[&Asset], cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let mut list = v_flex().w_full().gap_0p5();
        if shown.is_empty() {
            let text = if self.scanning && self.assets.is_empty() {
                "正在扫描…"
            } else if self.filter == Filter::All {
                "还没有产出。让问 AI 读一段文字、识别一张图片，产出会出现在这里。"
            } else {
                "这一类还没有产出。"
            };
            list = list.child(
                div()
                    .p_4()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(text),
            );
        }
        for (index, asset) in shown.iter().enumerate() {
            list = list.child(self.row(index, asset, cx));
        }
        // 高度不用写死：外层按交叉轴拉伸，列表正好占满页头下面那一段（含上下内边距）
        div()
            .id("assets-list")
            .w(LIST_WIDTH)
            .flex_none()
            .overflow_y_scrollbar()
            .p_1()
            .child(list)
            .into_any_element()
    }

    fn row(&self, index: usize, asset: &Asset, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let selected = self.selected.as_ref() == Some(&asset.path);
        let path = asset.path.clone();
        let facts = format!(
            "{} · {} · {}",
            asset.kind.label(),
            modelhub::format_bytes(asset.bytes),
            miaocr_cli::paths::local_time(asset.modified).display()
        );
        div()
            .id(SharedString::from(format!("asset-row-{index}")))
            .flex()
            .flex_row()
            .items_center()
            .w_full()
            .gap_2()
            .px_2p5()
            .py_1p5()
            .rounded_md()
            .cursor_pointer()
            .when(selected, |this| this.bg(theme.accent))
            .hover(|style| style.bg(theme.accent))
            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                this.select(path.clone(), cx)
            }))
            .child(
                Icon::new(asset.kind.icon())
                    .size_4()
                    .flex_none()
                    .text_color(theme.muted_foreground),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.foreground)
                            .truncate()
                            .child(file_name(&asset.path)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .truncate()
                            .child(facts),
                    ),
            )
            .into_any_element()
    }

    /// 右边：选中的那一项。名字、操作，下面是预览。
    fn render_preview(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let Some(asset) = self.selected_asset() else {
            return v_flex()
                .flex_1()
                .min_w_0()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child("选一个文件查看、播放"),
                )
                .into_any_element();
        };
        let path = asset.path.clone();
        let name = file_name(&path);
        let open: Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)> =
            Rc::new(cx.listener({
                let path = path.clone();
                move |this, _ev: &ClickEvent, _window, cx| this.open(path.clone(), cx)
            }));
        let label = format!(
            "{} · {}",
            asset.kind.label(),
            modelhub::format_bytes(asset.bytes)
        );
        let body: AnyElement = match (&self.preview, asset.kind) {
            (Some((_, Preview::Audio { pcm, peaks })), AssetKind::Audio) => {
                let playing = self.player.playing(&path);
                let toggle = Rc::new(cx.listener(|this, _ev: &ClickEvent, _window, cx| this.toggle_play(cx)));
                audio_card(
                    "asset-audio".into(),
                    &label,
                    pcm.duration(),
                    Some(Arc::clone(peaks)),
                    playing.is_some(),
                    playing
                        .map(|playing| playing.position())
                        .unwrap_or(0.0),
                    toggle,
                    // 页头上已经有「打开 / 所在文件夹」，卡片只管播放
                    None,
                    cx,
                )
            }
            // 波形还没解出来：先画一张放不了的卡占位
            (None, AssetKind::Audio) => audio_card(
                "asset-audio".into(),
                &label,
                0.0,
                None,
                false,
                0.0,
                Rc::new(cx.listener(|_this, _ev: &ClickEvent, _window, _cx| {})),
                None,
                cx,
            ),
            (Some((_, Preview::Image { image, width, height })), AssetKind::Image) => {
                // 卡片只有图；类型、大小和尺寸写在下面一行
                v_flex()
                    .w_full()
                    .gap_1p5()
                    .child(image_card(
                        "asset-image".into(),
                        *width,
                        *height,
                        Some(Arc::clone(image)),
                        None,
                        None,
                        cx,
                    ))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("{label} · {width}×{height}")),
                    )
                    .into_any_element()
            }
            (Some((_, Preview::Text { text, truncated })), AssetKind::Text) => {
                let mut lines = v_flex().w_full().gap_0p5();
                for line in text.lines().take(TEXT_LINES) {
                    lines = lines.child(div().min_h(px(20.)).child(line.to_string()));
                }
                let cut = *truncated || text.lines().count() > TEXT_LINES;
                v_flex()
                    .w_full()
                    .p_3()
                    .rounded_lg()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background)
                    .font_family("Consolas")
                    .text_sm()
                    .text_color(theme.foreground)
                    .child(lines)
                    .when(cut, |this| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("内容较长，只显示开头一部分；完整内容请打开文件。"),
                        )
                    })
                    .into_any_element()
            }
            // 图片还没解出来：尺寸不知道，等一等
            (None, AssetKind::Image | AssetKind::Text) => div()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child("正在读取…")
                .into_any_element(),
            _ => file_card(
                "asset-file".into(),
                &name,
                &label,
                asset.kind.icon(),
                Rc::clone(&open),
                cx,
            ),
        };

        let armed = self
            .confirm_delete
            .as_ref()
            .is_some_and(|(armed, _)| *armed == path);
        let delete = Button::new("assets-delete");
        let delete = if armed {
            delete
                .danger()
                .compact()
                .icon(IconName::Trash)
                .label("确认删除")
        } else {
            delete.ghost().compact().icon(IconName::Trash).label("删除")
        };
        let actions = h_flex()
            .gap_1()
            .child(
                Button::new("assets-open")
                    .outline()
                    .compact()
                    .icon(IconName::ExternalLink)
                    .label("打开")
                    .on_click({
                        let open = Rc::clone(&open);
                        move |event, window, cx| open(event, window, cx)
                    }),
            )
            .child(
                Button::new("assets-reveal")
                    .outline()
                    .compact()
                    .icon(IconName::FolderOpen)
                    .label("所在文件夹")
                    .on_click(cx.listener({
                        let path = path.clone();
                        move |this, _ev: &ClickEvent, _window, cx| this.reveal(path.clone(), cx)
                    })),
            )
            .child(delete.on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| this.click_delete(cx))));

        // 所在的日期目录（产出目录下面的相对路径），太长的路径不占地方
        let folder = asset
            .path
            .parent()
            .and_then(|dir| dir.strip_prefix(&self.root).ok())
            .map(|dir| {
                let shown = dir.display().to_string();
                if shown.is_empty() {
                    "output".to_string()
                } else {
                    format!("output\\{shown}")
                }
            })
            .unwrap_or_else(|| "output".to_string());
        // 名字自己占一行（会话 id + 模块 + 时刻有三四十个字符），操作按钮放在下一行
        v_flex()
            .flex_1()
            .min_w_0()
            .gap_2()
            .child(
                div()
                    .w_full()
                    .text_lg()
                    .text_color(theme.foreground)
                    .truncate()
                    .child(name),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap_3()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .truncate()
                            .child(format!("{label} · {folder}")),
                    )
                    .child(actions),
            )
            .child(
                div()
                    .id("asset-preview-scroll")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_y_scrollbar()
                    .child(div().w_full().p_1().child(body)),
            )
            .into_any_element()
    }
}

impl AudioHost for AssetsPage {
    type Key = PathBuf;

    fn player(&mut self) -> &mut AudioPlayer<PathBuf> {
        &mut self.player
    }

    fn playback_failed(&mut self, message: String, cx: &mut Context<Self>) {
        self.show_hint(format!("无法播放：{message}"), true, cx);
    }
}

impl Render for AssetsPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let shown: Vec<&Asset> = self
            .assets
            .iter()
            .filter(|asset| self.filter.matches(asset))
            .collect();

        let header_right = h_flex()
            .gap_2()
            .child(self.filter_control(cx))
            .child(
                Button::new("assets-open-dir")
                    .outline()
                    .compact()
                    .icon(IconName::FolderOpen)
                    .label("打开目录")
                    .on_click(cx.listener(|this, _ev, _w, cx| {
                        crate::images::reveal_path(&this.root, cx)
                    })),
            )
            .child(
                Button::new("assets-refresh")
                    .outline()
                    .compact()
                    .icon(IconName::RefreshCw)
                    .label("刷新")
                    .on_click(cx.listener(|this, _ev, _w, cx| this.scan(cx))),
            );

        let hint = self
            .hint
            .as_ref()
            .filter(|(_, at, _)| at.elapsed() < HINT_WINDOW)
            .map(|(message, _, error)| (message.clone(), *error));

        div()
            .id("assets-page")
            .size_full()
            .flex()
            .flex_col()
            .child(div().flex_none().px_5().pt_5().child(page_header(
                "资产库",
                "问 AI 和各个工具产出的文件都在这里：能听、能看、能打开。",
                header_right.into_any_element(),
                cx,
            )))
            .children(hint.map(|(message, error)| {
                div().px_5().pt_1().text_xs().text_color(if error {
                    theme.danger
                } else {
                    theme.success
                })
                .child(message)
            }))
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .items_stretch()
                    .gap_4()
                    .px_5()
                    .py_4()
                    .child(self.render_list(&shown, cx))
                    .child(self.render_preview(cx)),
            )
    }
}

#[cfg(test)]
mod tests {
    // 这个模块 glob 引入了 gpui_kit：测试模块只导入要用的，不能 `use super::*`（gpui 的 `test` 宏会盖掉 `#[test]`）
    use super::{read_text_head, scan, AssetKind, Filter, TEXT_BYTES};
    use std::path::{Path, PathBuf};
    use std::time::{Duration, SystemTime};

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("miaocr-assets-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 产出按扩展名分成能放、能看、能读、其它四类
    #[test]
    fn kinds_follow_the_extension() {
        let kind = |name: &str| AssetKind::of(Path::new(name));
        assert_eq!(kind("a.wav"), AssetKind::Audio);
        assert_eq!(kind("A.MP3"), AssetKind::Audio);
        assert_eq!(kind("a.png"), AssetKind::Image);
        assert_eq!(kind("a.JPG"), AssetKind::Image);
        assert_eq!(kind("静夜思.srt"), AssetKind::Text);
        assert_eq!(kind("notes.md"), AssetKind::Text);
        assert_eq!(kind("data.csv"), AssetKind::Text);
        assert_eq!(kind("a.exe"), AssetKind::Other);
        assert_eq!(kind("noext"), AssetKind::Other);
        assert!(Filter::All.matches(&super::Asset { path: PathBuf::from("x"), kind: AssetKind::Other, bytes: 0, modified: SystemTime::UNIX_EPOCH }));
        assert!(Filter::Text.matches(&super::Asset { path: PathBuf::from("x"), kind: AssetKind::Text, bytes: 0, modified: SystemTime::UNIX_EPOCH }));
        assert!(!Filter::Audio.matches(&super::Asset { path: PathBuf::from("x"), kind: AssetKind::Text, bytes: 0, modified: SystemTime::UNIX_EPOCH }));
    }

    /// 递归扫出全部文件，新的在前，带上大小、时间、类别
    #[test]
    fn scan_lists_every_file_newest_first() {
        let dir = temp_dir("scan");
        let write = |relative: &str, age_secs: u64| {
            let path = dir.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, b"abcd").unwrap();
            std::fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(SystemTime::now() - Duration::from_secs(age_secs))
                .unwrap();
        };
        write("2026-12-17/20261217-154102-tts-154105.wav", 60);
        write("2026-12-17/sub/去背景.png", 10);
        write("2026-12-16/静夜思.txt", 30);
        write("2026-12-17/notes.exe", 20);
        let assets = scan(&dir);
        assert_eq!(assets.len(), 4);
        assert_eq!(assets[0].path, dir.join("2026-12-17/sub/去背景.png"));
        assert_eq!(assets[1].path, dir.join("2026-12-17/notes.exe"));
        assert_eq!(assets[2].path, dir.join("2026-12-16/静夜思.txt"));
        assert_eq!(assets[3].path, dir.join("2026-12-17/20261217-154102-tts-154105.wav"));
        assert_eq!(assets[3].kind, AssetKind::Audio);
        assert_eq!(assets[3].bytes, 4);
        // 目录还没有：什么都没有，也不报错
        assert!(scan(&dir.join("nowhere")).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 文本文档只读开头：小文件整个读，大文件截在汉字边界上
    #[test]
    fn text_head_is_read_whole_or_cut_cleanly() {
        let dir = temp_dir("text");
        let small = dir.join("small.srt");
        std::fs::write(&small, "1\n00:00:00,000 --> 00:00:01,000\n床前明月光\n").unwrap();
        assert_eq!(
            read_text_head(&small),
            Some(("1\n00:00:00,000 --> 00:00:01,000\n床前明月光\n".into(), false))
        );
        // 每行 10 个字节：截断处落在一个字的中间，看会不会留下残缺的字
        let big = dir.join("big.txt");
        let mut content = String::new();
        while content.len() < TEXT_BYTES as usize + 100 {
            content.push_str("一二三\n");
        }
        std::fs::write(&big, &content).unwrap();
        let (text, truncated) = read_text_head(&big).unwrap();
        assert!(truncated);
        assert!(text.len() < TEXT_BYTES as usize);
        assert!(!text.contains('\u{fffd}'), "截断处不能留半个字：{}", &text[text.len() - 12..]);
        assert!(content.starts_with(&text));
        assert!(read_text_head(&dir.join("missing.txt")).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
