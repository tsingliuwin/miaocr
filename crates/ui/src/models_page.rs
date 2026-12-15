//! 模型管理页：按类别列出模型包，下载 / 暂停 / 校验 / 删除，以及推理线程数。

use std::time::{Duration, Instant};

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::theme::ActiveTheme;
use gpui_kit::*;
use modelhub::PackStatus;
use smol::Timer;

use crate::app::{h_flex, v_flex};
use crate::settings::AppSettings;
use crate::workbench::{pack_tag, page_header, section_title, threads_stepper};

/// 删除需要二次确认，这段时间内按钮显示「确认删除」。
const CONFIRM_WINDOW: Duration = Duration::from_secs(4);
/// 操作提示显示的时长。
const HINT_WINDOW: Duration = Duration::from_secs(4);

pub struct ModelsPage {
    settings: Entity<AppSettings>,
    confirm_delete: Option<(&'static str, Instant)>,
    hint: Option<(String, Instant)>,
}

impl ModelsPage {
    pub fn new(settings: Entity<AppSettings>) -> Self {
        Self {
            settings,
            confirm_delete: None,
            hint: None,
        }
    }

    fn show_hint(&mut self, message: String, cx: &mut Context<Self>) {
        self.hint = Some((message, Instant::now()));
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

    /// 完整校验（读全文件算哈希），放在后台线程，结果用提示条反馈。
    fn verify(&mut self, id: &'static str, cx: &mut Context<Self>) {
        let task = cx.background_spawn(async move { modelhub::verify(id) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(()) => this.show_hint(format!("{id} 校验通过"), cx),
                Err(e) => this.show_hint(format!("{id} 校验失败：{e}"), cx),
            });
        })
        .detach();
    }

    /// 第一次点变成「确认删除」，在时限内再点才真删。
    fn click_delete(&mut self, id: &'static str, cx: &mut Context<Self>) {
        let armed = self
            .confirm_delete
            .is_some_and(|(armed, at)| armed == id && at.elapsed() < CONFIRM_WINDOW);
        if armed {
            self.confirm_delete = None;
            match modelhub::remove(id) {
                Ok(()) => self.show_hint("已删除，可在需要时重新下载".into(), cx),
                Err(e) => self.show_hint(format!("删除失败：{e}"), cx),
            }
        } else {
            self.confirm_delete = Some((id, Instant::now()));
            cx.notify();
        }
    }

    fn pack_row(&self, snap: &modelhub::PackSnapshot, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let pack = snap.pack;
        let entity = cx.entity();
        let id = SharedString::from(format!("models-{}", pack.id));

        let used_by: Vec<&str> = apps::all()
            .iter()
            .map(|a| a.meta())
            .filter(|m| m.packs.contains(&pack.id))
            .map(|m| m.name)
            .collect();
        let mut facts = vec![modelhub::format_bytes(pack.total_bytes)];
        if !used_by.is_empty() {
            facts.push(format!("用于 {}", used_by.join("、")));
        }
        if !pack.license.is_empty() {
            facts.push(pack.license.clone());
        }
        if pack.gpu_recommended {
            facts.push("建议使用 GPU".to_string());
        }
        let license_note = if pack.license_note.is_empty() {
            None
        } else {
            Some(
                div()
                    .text_xs()
                    .text_color(theme.warning)
                    .child(pack.license_note.clone()),
            )
        };

        let info = v_flex()
            .flex_1()
            .min_w_0()
            .gap_0p5()
            .child(
                h_flex()
                    .gap_2()
                    .child(div().text_sm().text_color(theme.foreground).child(pack.name.clone()))
                    .children(license_note),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(pack.description.clone()),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(facts.join(" · ")),
            );

        let status: AnyElement = match &snap.status {
            PackStatus::Downloading {
                done,
                total,
                speed_bps,
                file,
                ..
            } => {
                let bar = Progress::new(SharedString::from(format!(
                    "models-progress-{}",
                    pack.id
                )))
                .value(if *total > 0 {
                    *done as f32 / *total as f32
                } else {
                    0.0
                })
                .w(px(140.));
                v_flex()
                    .w(px(220.))
                    .gap_1()
                    .child(bar)
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!(
                                "{} · {}/s",
                                short_file(file),
                                modelhub::format_bytes(*speed_bps)
                            )),
                    )
                    .into_any_element()
            }
            PackStatus::Failed(msg) => h_flex()
                .w(px(220.))
                .gap_1()
                .child(pack_tag(&snap.status))
                .child(
                    Button::new(SharedString::from(format!("models-why-{}", pack.id)))
                        .ghost()
                        .compact()
                        .icon(IconName::Info)
                        .tooltip(msg.clone()),
                )
                .into_any_element(),
            other => h_flex().w(px(220.)).child(pack_tag(other)).into_any_element(),
        };

        let mut actions = h_flex().gap_1().justify_end();
        match &snap.status {
            PackStatus::Ready => {
                actions = actions.child(
                    Button::new(SharedString::from(format!("{id}-verify")))
                        .ghost()
                        .compact()
                        .icon(IconName::BadgeCheck)
                        .label("校验")
                        .on_click({
                            let e = entity.clone();
                            move |_ev, _w, cx| e.update(cx, |this, cx| this.verify(pack.id, cx))
                        }),
                );
                let armed = self
                    .confirm_delete
                    .is_some_and(|(armed, _)| armed == pack.id);
                let delete = Button::new(SharedString::from(format!("{id}-delete")));
                let delete = if armed {
                    delete.danger().compact().icon(IconName::Trash).label("确认删除")
                } else {
                    delete.ghost().compact().icon(IconName::Trash).label("删除")
                };
                actions = actions.child(delete.on_click({
                    let e = entity.clone();
                    move |_ev, _w, cx| e.update(cx, |this, cx| this.click_delete(pack.id, cx))
                }));
            }
            PackStatus::Downloading { .. } => {
                actions = actions.child(
                    Button::new(SharedString::from(format!("{id}-pause")))
                        .outline()
                        .compact()
                        .icon(IconName::Pause)
                        .label("暂停")
                        .on_click(move |_ev, _w, _cx| modelhub::pause(pack.id)),
                );
            }
            PackStatus::Missing { partial } => {
                let label = if *partial > 0 {
                    format!("继续（已有 {}）", modelhub::format_bytes(*partial))
                } else {
                    format!("下载（{}）", modelhub::format_bytes(pack.total_bytes))
                };
                actions = actions.child(
                    Button::new(SharedString::from(format!("{id}-install")))
                        .primary()
                        .compact()
                        .icon(IconName::Download)
                        .label(label)
                        .on_click(move |_ev, _w, _cx| {
                            if let Err(e) = modelhub::install(pack.id) {
                                crate::logging::tlog(&format!("install {}: {e}", pack.id));
                            }
                        }),
                );
                if *partial > 0 {
                    actions = actions.child(
                        Button::new(SharedString::from(format!("{id}-discard")))
                            .ghost()
                            .compact()
                            .label("清除")
                            .on_click(move |_ev, _w, _cx| {
                                let _ = modelhub::remove(pack.id);
                            }),
                    );
                }
            }
            PackStatus::Failed(_) => {
                actions = actions.child(
                    Button::new(SharedString::from(format!("{id}-retry")))
                        .primary()
                        .compact()
                        .icon(IconName::Download)
                        .label("重试")
                        .on_click(move |_ev, _w, _cx| {
                            let _ = modelhub::install(pack.id);
                        }),
                );
            }
            PackStatus::Unknown => {}
        }

        h_flex()
            .w_full()
            .gap_3()
            .p_3()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .child(info)
            .child(status)
            .child(actions)
            .into_any_element()
    }
}

fn short_file(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// 一格统计信息：上面小标签，下面数值。
fn stat_box(label: &str, value: &str, cx: &App) -> AnyElement {
    stat_box_custom(
        label,
        div()
            .text_sm()
            .text_color(cx.theme().foreground)
            .child(value.to_string())
            .into_any_element(),
        cx,
    )
}

fn stat_box_custom(label: &str, value: AnyElement, cx: &App) -> AnyElement {
    let theme = cx.theme();
    v_flex()
        .gap_0p5()
        .px_3()
        .py_2()
        .rounded_lg()
        .border_1()
        .border_color(theme.border)
        .child(div().text_xs().text_color(theme.muted_foreground).child(label.to_string()))
        .child(value)
        .into_any_element()
}

impl Render for ModelsPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let dir = modelhub::models_dir();
        let snapshots = modelhub::snapshots();
        let used = modelhub::total_used_bytes();
        let free = crate::platform::disk_free_bytes(&dir);
        let hint = self
            .hint
            .as_ref()
            .filter(|(_, at)| at.elapsed() < HINT_WINDOW)
            .map(|(message, _)| message.clone());

        let header_right = h_flex()
            .gap_2()
            .child(
                Button::new("models-refresh")
                    .outline()
                    .compact()
                    .icon(IconName::RefreshCw)
                    .label("重新检测")
                    .on_click(cx.listener(|_this, _ev, _w, cx| {
                        modelhub::refresh();
                        cx.notify();
                    })),
            )
            .child(
                Button::new("models-open-dir")
                    .outline()
                    .compact()
                    .icon(IconName::FolderOpen)
                    .label("打开目录")
                    .on_click(cx.listener(|_this, _ev, _w, cx| {
                        crate::images::reveal_path(&modelhub::models_dir(), cx)
                    })),
            );

        let stats = h_flex()
            .gap_3()
            .flex_wrap()
            .child(stat_box(
                "模型目录",
                &dir.display().to_string(),
                cx,
            ))
            .child(stat_box("已占用", &modelhub::format_bytes(used), cx))
            .child(stat_box(
                "磁盘剩余",
                &free
                    .map(modelhub::format_bytes)
                    .unwrap_or_else(|| "未知".into()),
                cx,
            ))
            .child(stat_box_custom(
                "推理线程",
                threads_stepper(&self.settings, "models", cx),
                cx,
            ));

        let mut body = v_flex().gap_2().w_full();
        for category in modelhub::categories() {
            let rows: Vec<_> = snapshots
                .iter()
                .filter(|s| s.pack.category == category)
                .collect();
            if rows.is_empty() {
                continue;
            }
            body = body.child(section_title(category.label(), cx));
            for snap in &rows {
                body = body.child(self.pack_row(snap, cx));
            }
        }

        div()
            .id("models-scroll")
            .size_full()
            .overflow_y_scrollbar()
            .child(
                v_flex()
                    .w_full()
                    .p_5()
                    .gap_4()
                    .child(page_header(
                        "模型管理",
                        "首次使用某个能力时才会下载对应模型，随时可以删除。",
                        header_right.into_any_element(),
                        cx,
                    ))
                    .child(stats)
                    .children(hint.map(|message| {
                        div()
                            .text_xs()
                            .text_color(theme.success)
                            .child(message)
                    }))
                    .child(body),
            )
    }
}
