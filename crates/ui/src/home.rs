//! 首页：投放区、快捷入口，以及每个应用的就绪情况。

use std::time::Instant;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::theme::ActiveTheme;
use gpui_kit::component::Icon;
use gpui_kit::{prelude::FluentBuilder as _, *};
use modelhub::PackStatus;

use crate::app::{h_flex, v_flex, AppShell};
use crate::icons::icon_for;
use crate::logging::tlog;
use crate::settings::AppSettings;

pub struct HomePage {
    shell: Option<WeakEntity<AppShell>>,
    /// 最近一次有文件拖过投放区的时间。拖离时没有事件，靠超时把高亮收掉。
    last_drag_over: Option<Instant>,
}

impl HomePage {
    pub fn new(_settings: Entity<AppSettings>, _cx: &mut Context<Self>) -> Self {
        Self {
            shell: None,
            last_drag_over: None,
        }
    }

    pub(crate) fn attach_shell(&mut self, shell: WeakEntity<AppShell>) {
        self.shell = Some(shell);
    }

    fn with_shell(
        &self,
        cx: &mut Context<Self>,
        action: impl FnOnce(&mut AppShell, &mut Context<AppShell>),
    ) {
        if let Some(shell) = self.shell.as_ref().and_then(WeakEntity::upgrade) {
            shell.update(cx, action);
        }
    }

    fn open_files(&mut self, files: Vec<std::path::PathBuf>, cx: &mut Context<Self>) {
        if files.is_empty() {
            return;
        }
        self.with_shell(cx, |shell, cx| shell.open_files(files, cx));
    }

    fn pick_files(&mut self, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("选择文件".into()),
        });
        cx.spawn(async move |this, cx| {
            let picked = receiver.await;
            let _ = this.update(cx, |this, cx| {
                if let Ok(Ok(Some(files))) = picked {
                    this.open_files(files, cx);
                }
            });
        })
        .detach();
    }

    fn paste_image(&mut self, cx: &mut Context<Self>) {
        match crate::images::clipboard_image_source(cx) {
            Some(source) => crate::images::decode_source(source, cx, |this, image, cx| {
                if let Some(img) = image {
                    this.with_shell(cx, |shell, cx| shell.open_image(img, "剪贴板", cx));
                }
            }),
            None => tlog("paste_image: 剪贴板里没有图片"),
        }
    }

    fn capture(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.with_shell(cx, |shell, cx| shell.start_capture(window, cx));
    }

    fn open_app(&mut self, id: apps::AppId, cx: &mut Context<Self>) {
        self.with_shell(cx, |shell, cx| {
            shell.navigate(crate::app::Route::Tool(id), cx)
        });
    }

    fn render_app_card(&self, app: &'static dyn apps::App, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let meta = app.meta();
        // 音频应用除了模型还要有音频引擎
        let ready = apps::missing_packs(app).is_empty()
            && (meta.category != apps::Category::Audio || audio::engine_available());
        let entity = cx.entity();
        let inputs = meta
            .input_kinds
            .iter()
            .map(|k| k.label())
            .collect::<Vec<_>>()
            .join("、");

        let mut packs_row = h_flex().flex_wrap().gap_1p5();
        for pack_id in meta.packs {
            if let Some(pack) = modelhub::pack(pack_id) {
                packs_row = packs_row.child(pack_chip(meta.id, pack, cx));
            }
        }

        let (tag, tag_label) = if ready {
            (Tag::success(), "就绪")
        } else {
            (Tag::warning(), "待下载模型")
        };
        let description = format!("{} · 支持{inputs}", meta.description);
        // 模型没下载也允许进入页面：页面里会引导下载，而且有的应用不靠模型包也能用
        //（比如文字识别的系统原生引擎）。
        let open_button = Button::new(SharedString::from(format!("home-open-{}", meta.id)))
            .primary()
            .label("打开")
            .on_click({
                let e = entity.clone();
                let id = meta.id;
                move |_ev, _w, cx| e.update(cx, |this, cx| this.open_app(id, cx))
            });

        h_flex()
            .gap_3()
            .w_full()
            .p_3()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex_shrink_0()
                    .size(px(40.))
                    .rounded_md()
                    .bg(theme.accent)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        Icon::new(icon_for(meta.icon))
                            .size_5()
                            .text_color(theme.primary),
                    ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(theme.foreground)
                                    .child(meta.name),
                            )
                            .child(tag.child(tag_label)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(description),
                    )
                    .child(packs_row),
            )
            .child(open_button)
            .into_any_element()
    }

    fn render_dropzone(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let drag_over = self
            .last_drag_over
            .is_some_and(|t| t.elapsed() < std::time::Duration::from_millis(400));

        let zone = v_flex()
            .w_full()
            .items_center()
            .gap_2()
            .py_8()
            .border_1()
            .border_dashed()
            .border_color(theme.border)
            .rounded_lg()
            .when(drag_over, |this| this.bg(theme.accent))
            .id("home-dropzone")
            .child(
                Icon::new(IconName::Upload)
                    .size_8()
                    .text_color(theme.muted_foreground),
            )
            .child(
                div()
                    .text_lg()
                    .text_color(theme.foreground)
                    .child("把文件拖到这里"),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("自动判断类型，交给能处理它的工具"),
            )
            .child(
                h_flex()
                    .gap_2()
                    .mt_2()
                    .child(
                        Button::new("home-pick")
                            .outline()
                            .icon(IconName::FolderOpen)
                            .label("选择文件")
                            .on_click(cx.listener(|this, _ev, _w, cx| this.pick_files(cx))),
                    )
                    .child(
                        Button::new("home-paste")
                            .outline()
                            .icon(IconName::Clipboard)
                            .label("粘贴图片")
                            .on_click(cx.listener(|this, _ev, _w, cx| this.paste_image(cx))),
                    )
                    .child(
                        Button::new("home-capture")
                            .primary()
                            .icon(IconName::ScanText)
                            .label("截图识别")
                            .on_click(
                                cx.listener(|this, _ev, window, cx| this.capture(window, cx)),
                            ),
                    ),
            );
        zone.on_drag_move(
            cx.listener(|this, _ev: &DragMoveEvent<ExternalPaths>, _w, cx| {
                this.last_drag_over = Some(Instant::now());
                cx.notify();
            }),
        )
        .on_drop(cx.listener(|this, paths: &ExternalPaths, _w, cx| {
            this.last_drag_over = None;
            let files = paths.paths().to_vec();
            this.open_files(files, cx);
        }))
    }
}

/// 首页上模型包的小标签：名字 + 状态，没下载的带一个下载按钮。
///
/// `scope` 是这张卡片对应的应用 id：同一个模型包会出现在好几张卡片上（去背景模型同时属于
/// 「图片去背景」和「证件照」），按钮的元素 ID 要带上应用才不会重复——重复的无障碍节点 ID
/// 在 debug 构建里会让 gpui 直接 panic。
fn pack_chip(scope: &str, pack: &'static modelhub::ModelPack, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let mut chip = h_flex()
        .gap_1p5()
        .px_2()
        .py_0p5()
        .rounded_md()
        .border_1()
        .border_color(theme.border)
        .text_xs()
        .text_color(theme.muted_foreground);

    chip = match modelhub::status(pack.id) {
        PackStatus::Ready => chip
            .child(
                Icon::new(IconName::CircleCheck)
                    .size_3()
                    .text_color(theme.success),
            )
            .child(pack.name.clone()),
        PackStatus::Downloading { done, total, .. } => {
            let pct = if total > 0 {
                (done as f32 / total as f32 * 100.0) as u32
            } else {
                0
            };
            chip.child(format!("{} 下载中 {pct}%", pack.name))
        }
        PackStatus::Failed(_) => chip.child(format!("{} 下载失败", pack.name)),
        PackStatus::Missing { partial } if partial > 0 => chip
            .child(format!("{} 已暂停", pack.name))
            .child(download_button(scope, pack)),
        _ => chip
            .child(format!(
                "{} · {}",
                pack.name,
                modelhub::format_bytes(pack.total_bytes)
            ))
            .child(download_button(scope, pack)),
    };
    chip.into_any_element()
}

fn download_button(scope: &str, pack: &'static modelhub::ModelPack) -> Button {
    Button::new(SharedString::from(format!(
        "home-download-{scope}-{}",
        pack.id
    )))
        .ghost()
        .compact()
        .label("下载")
        .on_click(move |_ev, _w, _cx| {
            if let Err(e) = modelhub::install(pack.id) {
                tlog(&format!("download {}: {e}", pack.id));
            }
        })
}

impl Render for HomePage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();

        let mut capabilities = v_flex().gap_2().w_full();
        for app in apps::all().iter() {
            capabilities = capabilities.child(self.render_app_card(app.as_ref(), cx));
        }

        div()
            .id("home-scroll")
            .size_full()
            .overflow_y_scrollbar()
            .child(
            v_flex()
                .w_full()
                .items_center()
                .p_6()
                .gap_5()
                .child(
                    v_flex()
                        .w_full()
                        .max_w(px(880.))
                        .gap_1()
                        .child(
                            div()
                                .text_xl()
                                .text_color(theme.foreground)
                                .child("本地模型，即开即用"),
                        )
                        .child(div().text_sm().text_color(theme.muted_foreground).child(
                            "识别、抠图、超分、语音——首次使用时自动下载对应模型，全部在本机运行。",
                        )),
                )
                .child(
                    div()
                        .w_full()
                        .max_w(px(880.))
                        .child(self.render_dropzone(cx)),
                )
                .child(
                    div()
                        .w_full()
                        .max_w(px(880.))
                        .text_sm()
                        .text_color(theme.foreground)
                        .child("能力"),
                )
                .child(div().w_full().max_w(px(880.)).child(capabilities)),
        )
    }
}
