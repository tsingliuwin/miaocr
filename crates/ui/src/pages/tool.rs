//! 通用工具页：注册表里的应用（文字识别除外）共用这一套工作台，页面由应用元数据生成。
//!
//! 左栏是输入队列和参数，右栏是结果。图片放进去就自动开始处理，一次只跑一张；
//! 结果按类型展示（文字或图片）。文本、音频输入的应用以后在这里扩展。

use std::collections::HashMap;
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant};

use apps::{App, CancelToken, Input, InputKind, Output, ParamDef, Params};
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::empty::{Empty, EmptyDescription, EmptyHeader, EmptyMedia, EmptyTitle};
use gpui_kit::component::input::{Input as TextInput, InputState};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState, SliderValue};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::theme::ActiveTheme;
use gpui_kit::component::{Disableable as _, Icon};
use gpui_kit::{prelude::FluentBuilder as _, *};
use image::DynamicImage;
use serde_json::Value;
use smol::Timer;

use crate::app::{h_flex, v_flex};
use crate::images::{self, PREVIEW_EDGE};
use crate::logging::tlog;
use crate::ocr_worker::OcrJob;
use crate::settings::AppSettings;
use crate::workbench::{
    card, divider, drop_placeholder, input_actions, pack_tag, page_header, save_text, state_tag,
    thumb, track_drops, ImageInput, ItemProgress, LoadedImage, HINT_WINDOW,
};
use crate::worker::{self, JobEvent};

/// 左栏（输入与参数）的宽度。
const LEFT_WIDTH: f32 = 312.;
/// 拖放高亮在最后一次拖动事件之后保留这么久。
const DRAG_AFTERGLOW: Duration = Duration::from_millis(400);
/// 轮询模型中心的间隔：下载进度，以及模型就绪后自动开始排队中的任务。
const TICK: Duration = Duration::from_millis(300);

/// 队列里的一张输入图片。
struct ToolItem {
    id: u64,
    label: String,
    image: Arc<DynamicImage>,
    state: ItemProgress,
    output: Option<Output>,
    /// 输出是图片时的渲染缓存。
    preview: Option<Arc<RenderImage>>,
}

/// 正在处理的那一张。
struct ActiveJob {
    id: u64,
    cancel: CancelToken,
}

pub struct ToolPage {
    app: &'static dyn App,
    jobs: Sender<OcrJob>,
    settings: Entity<AppSettings>,
    params: Params,
    items: Vec<ToolItem>,
    active: Option<ActiveJob>,
    selected: Option<u64>,
    next_id: u64,
    drag_over: Option<Instant>,
    /// 页脚的临时提示与出现时间。
    hint: Option<(String, Instant)>,
    hub_version: u64,
    /// 文本类参数的输入框，键是参数 key。
    text_inputs: HashMap<String, Entity<InputState>>,
    /// 滑杆参数的状态，键是参数 key。
    sliders: HashMap<String, Entity<SliderState>>,
    /// 结果是图片时，是否暂时切回原图对照。
    show_original: bool,
}

impl ToolPage {
    /// `window` 用来创建带输入框的参数控件。
    pub fn new(
        app: &'static dyn App,
        jobs: Sender<OcrJob>,
        settings: Entity<AppSettings>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let meta = app.meta();
        let mut text_inputs = HashMap::new();
        let mut sliders = HashMap::new();
        for def in &meta.params.defs {
            match def {
                ParamDef::Text {
                    key,
                    default,
                    placeholder,
                    ..
                } => {
                    let state = cx.new(|cx| {
                        InputState::new(window, cx)
                            .placeholder(placeholder.clone())
                            .default_value(default.clone())
                    });
                    text_inputs.insert(key.clone(), state);
                }
                ParamDef::Slider {
                    key,
                    min,
                    max,
                    step,
                    default,
                    ..
                } => {
                    let state = cx.new(|_| {
                        SliderState::new()
                            .min(*min)
                            .max(*max)
                            .step(*step)
                            .default_value(*default)
                    });
                    sliders.insert(key.clone(), state);
                }
                _ => {}
            }
        }

        let page = Self {
            app,
            jobs,
            settings,
            params: meta.params.defaults(),
            items: Vec::new(),
            active: None,
            selected: None,
            next_id: 0,
            drag_over: None,
            hint: None,
            hub_version: modelhub::version(),
            text_inputs,
            sliders,
            show_original: false,
        };

        // 滑杆拖动时就把值写回参数。
        for (key, slider) in &page.sliders {
            let key = key.clone();
            cx.subscribe(
                slider,
                move |this: &mut Self, _emitter, event: &SliderEvent, cx| {
                    let value = match event {
                        SliderEvent::Change(v) | SliderEvent::Release(v) => *v,
                    };
                    if let SliderValue::Single(v) = value {
                        this.params.insert(key.clone(), Value::from(v));
                        cx.notify();
                    }
                },
            )
            .detach();
        }

        cx.spawn(async move |this, cx| loop {
            Timer::after(TICK).await;
            if this.update(cx, |this, cx| this.tick(cx)).is_err() {
                break;
            }
        })
        .detach();
        page
    }

    fn tick(&mut self, cx: &mut Context<Self>) {
        let version = modelhub::version();
        if version == self.hub_version {
            return;
        }
        self.hub_version = version;
        // 模型刚下载完：把等着的任务放行。
        self.pump(cx);
        cx.notify();
    }

    fn show_hint(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        self.hint = Some((message.into(), Instant::now()));
        cx.notify();
        cx.spawn(async move |this, cx| {
            Timer::after(HINT_WINDOW).await;
            let _ = this.update(cx, |_this, cx| cx.notify());
        })
        .detach();
    }

    fn missing_packs(&self) -> Vec<&'static str> {
        apps::missing_packs_for(self.app, &self.params)
    }

    pub(crate) fn accepts_images(&self) -> bool {
        self.app.meta().accepts(InputKind::Image)
    }

    fn unique_label(&self, base: &str) -> String {
        let taken = |label: &str| self.items.iter().any(|it| it.label == label);
        if !taken(base) {
            return base.to_string();
        }
        (2..)
            .map(|n| format!("{base} {n}"))
            .find(|label| !taken(label))
            .unwrap_or_else(|| base.to_string())
    }

    /// 把已经处理完的条目重新排队。下拉选项（输出格式、模型）变化后调用，
    /// 让已有图片的结果按新参数重新生成。
    fn requeue_finished(&mut self) {
        for item in &mut self.items {
            if matches!(item.state, ItemProgress::Done(_)) {
                item.state = ItemProgress::Queued;
            }
        }
    }

    /// 队列里有排队的条目、当前没有在跑的任务、模型也齐了，就开始下一张。
    fn pump(&mut self, cx: &mut Context<Self>) {
        if self.active.is_some() || !self.missing_packs().is_empty() {
            return;
        }
        let Some(item) = self
            .items
            .iter()
            .find(|it| it.state == ItemProgress::Queued)
        else {
            return;
        };
        let id = item.id;
        let image = (*item.image).clone();
        let label = item.label.clone();
        if let Some(item) = self.items.iter_mut().find(|it| it.id == id) {
            item.state = ItemProgress::Running {
                fraction: 0.0,
                message: "准备中…".into(),
            };
        }
        // 文本参数以输入框里的当前内容为准。
        for (key, state) in &self.text_inputs {
            let value = state.read(cx).value().to_string();
            self.params.insert(key.clone(), Value::String(value));
        }
        let params = self.app.meta().params.normalize(&self.params);
        let handle = worker::start(
            self.app,
            id as usize,
            Input::from_image(image, label),
            params,
            &self.jobs,
        );
        self.active = Some(ActiveJob {
            id,
            cancel: handle.cancel,
        });
        let events = handle.events;
        cx.spawn(async move |this, cx| {
            while let Ok(event) = events.recv().await {
                let finished = matches!(event, JobEvent::Done { .. });
                if this
                    .update(cx, |this, cx| this.on_job_event(event, cx))
                    .is_err()
                    || finished
                {
                    break;
                }
            }
        })
        .detach();
        tlog(&format!("pump: 启动 {}", id));
        cx.notify();
    }

    fn on_job_event(&mut self, event: JobEvent, cx: &mut Context<Self>) {
        match event {
            JobEvent::Progress {
                item,
                fraction,
                message,
            } => {
                if let Some(it) = self.items.iter_mut().find(|it| it.id as usize == item) {
                    it.state = ItemProgress::Running { fraction, message };
                }
            }
            JobEvent::Done {
                item,
                result,
                elapsed,
            } => {
                let id = item as u64;
                if self.active.as_ref().is_some_and(|a| a.id == id) {
                    self.active = None;
                }
                if let Some(it) = self.items.iter_mut().find(|it| it.id == id) {
                    match result {
                        Ok(output) => {
                            it.preview = match &output {
                                Output::Image(payload) => {
                                    Some(images::render_image(&payload.image, PREVIEW_EDGE))
                                }
                                _ => None,
                            };
                            it.output = Some(output);
                            it.state = ItemProgress::Done(elapsed);
                        }
                        // 用户取消不算失败。
                        Err(e) if e == "已取消" => it.state = ItemProgress::Idle,
                        Err(e) => it.state = ItemProgress::Failed(e),
                    }
                }
                self.pump(cx);
            }
        }
        cx.notify();
    }

    fn remove_item(&mut self, id: u64, cx: &mut Context<Self>) {
        self.items.retain(|it| it.id != id);
        if self.active.as_ref().is_some_and(|a| a.id == id) {
            if let Some(active) = self.active.take() {
                active.cancel.cancel();
            }
        }
        if self.selected == Some(id) {
            self.selected = self.items.last().map(|it| it.id);
        }
        cx.notify();
    }

    fn retry_item(&mut self, id: u64, cx: &mut Context<Self>) {
        if self.active.is_some() {
            return;
        }
        if let Some(item) = self.items.iter_mut().find(|it| it.id == id) {
            item.output = None;
            item.preview = None;
            item.state = ItemProgress::Queued;
        }
        self.selected = Some(id);
        self.pump(cx);
        cx.notify();
    }

    /// 取消当前这一张；排队中的留在队列里等模型。
    fn cancel_active(&mut self, cx: &mut Context<Self>) {
        if let Some(active) = self.active.take() {
            active.cancel.cancel();
        }
        cx.notify();
    }

    fn clear_items(&mut self, cx: &mut Context<Self>) {
        if let Some(active) = self.active.take() {
            active.cancel.cancel();
        }
        self.items.clear();
        self.selected = None;
        cx.notify();
    }

    fn selected_item(&self) -> Option<&ToolItem> {
        let id = self.selected?;
        self.items.iter().find(|it| it.id == id)
    }

    /// 把结果图片另存为 PNG。编码放到后台线程。
    fn save_result_image(&self, cx: &mut Context<Self>) {
        let Some(Output::Image(payload)) = self.selected_item().and_then(|it| it.output.as_ref())
        else {
            return;
        };
        let image = payload.image.clone();
        let dir = self.settings.read(cx).output_dir();
        let receiver = cx.prompt_for_new_path(&dir, Some("result.png"));
        cx.spawn(async move |_this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let Ok(Ok(Some(path))) = receiver.await else {
                return;
            };
            let shown = path.display().to_string();
            let task = cx
                .background_executor()
                .spawn(async move { images::save_png(&image, &path) });
            if let Err(e) = task.await {
                tlog(&format!("保存图片失败 {shown}: {e}"));
            }
        })
        .detach();
    }

    fn copy_result_image(&mut self, cx: &mut Context<Self>) {
        let Some(Output::Image(payload)) = self.selected_item().and_then(|it| it.output.as_ref())
        else {
            return;
        };
        // 写剪贴板要编码 PNG，大图会有一下卡顿；先这样，之后挪到后台。
        match images::copy_image_to_clipboard(&payload.image, cx) {
            Ok(()) => self.show_hint("图片已复制到剪贴板", cx),
            Err(e) => self.show_hint(format!("复制失败：{e}"), cx),
        }
    }

    // ── 渲染 ────────────────────────────────────────────────────────────────

    /// 页头右侧：这个应用依赖的模型包及其状态。
    fn render_packs(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut row = h_flex().flex_wrap().justify_end().gap_2();
        for pack_id in self.app.meta().packs {
            let Some(pack) = modelhub::pack(pack_id) else {
                continue;
            };
            let status = modelhub::status(pack_id);
            row = row.child(
                h_flex()
                    .gap_1p5()
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(pack.name.clone()),
                    )
                    .child(pack_tag(&status)),
            );
            if !status.is_ready() && !status.is_downloading() {
                row = row.child(
                    Button::new(SharedString::from(format!(
                        "{}-download-{}",
                        self.app.meta().id,
                        pack.id
                    )))
                    .outline()
                    .compact()
                    .icon(IconName::Download)
                    .label(format!("下载 {}", modelhub::format_bytes(pack.total_bytes)))
                    .on_click(move |_ev, _w, _cx| {
                        if let Err(e) = modelhub::install(pack_id) {
                            tlog(&format!("download {}: {e}", pack_id));
                        }
                    }),
                );
            }
        }
        row.into_any_element()
    }

    fn render_left(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let mut column = v_flex().w(px(LEFT_WIDTH)).flex_none().h_full().gap_3();

        if self.accepts_images() {
            let drag_over = self.drag_over.is_some_and(|t| t.elapsed() < DRAG_AFTERGLOW);
            let actions = input_actions::<ToolPage>(self.app.meta().id, self.wants_capture(), cx);
            let list = if self.items.is_empty() {
                drop_placeholder("把图片拖到这里，或用上面的按钮添加", drag_over, cx)
            } else {
                let mut list = v_flex().w_full().gap_1();
                for item in &self.items {
                    list = list.child(self.render_item(item, cx));
                }
                list.into_any_element()
            };
            let body = v_flex()
                .id(SharedString::from(format!("{}-drop", self.app.meta().id)))
                .w_full()
                .flex_1()
                .min_h_0()
                .gap_2()
                .when(drag_over, |this| this.bg(theme.drop_target))
                .rounded_md()
                .child(list);
            let body = track_drops(body, cx).overflow_y_scrollbar();
            column = column.child(
                card(cx)
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .gap_3()
                    .p_3()
                    .child(actions)
                    .child(body),
            );
        }

        // 有非商用限制之类的说明要摆在明面上。
        // 文字相同的提醒合并成一条，前面列出涉及的模型。
        let mut notes: Vec<(String, Vec<&str>)> = Vec::new();
        for pack in self
            .app
            .meta()
            .packs
            .iter()
            .filter_map(|id| modelhub::pack(id))
        {
            if pack.license_note.is_empty() {
                continue;
            }
            match notes
                .iter_mut()
                .find(|(note, _)| *note == pack.license_note)
            {
                Some((_, names)) => names.push(pack.name.as_str()),
                None => notes.push((pack.license_note.clone(), vec![pack.name.as_str()])),
            }
        }
        let notes: Vec<String> = notes
            .into_iter()
            .map(|(note, names)| format!("{}：{note}", names.join(" / ")))
            .collect();
        if !self.app.meta().params.defs.is_empty() || !notes.is_empty() {
            let mut params = v_flex().w_full().gap_2();
            for def in &self.app.meta().params.defs {
                params = params.child(self.render_param(def, cx));
            }
            for note in notes {
                params = params.child(div().text_xs().text_color(theme.warning).child(note));
            }
            column = column.child(
                card(cx)
                    .w_full()
                    .flex_none()
                    .gap_3()
                    .p_3()
                    .child(div().text_sm().text_color(theme.foreground).child("参数"))
                    .child(params),
            );
        }
        column.into_any_element()
    }

    fn render_item(&self, item: &ToolItem, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let selected = self.selected == Some(item.id);
        let id = item.id;
        let is_failed = matches!(item.state, ItemProgress::Failed(_));

        let mut detail = h_flex().gap_1p5().flex_wrap().child(state_tag(&item.state));
        if let Some(message) = item.state.detail() {
            detail = detail.child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .truncate()
                    .child(message),
            );
        }

        let main = h_flex()
            .flex_1()
            .min_w_0()
            .gap_2()
            .p_1p5()
            .rounded_md()
            .cursor_pointer()
            .when(selected, |this| this.bg(theme.accent))
            .child(thumb(&item.image, cx))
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
                            .child(item.label.clone()),
                    )
                    .child(detail),
            )
            .id(SharedString::from(format!(
                "{}-item-{id}",
                self.app.meta().id
            )))
            .on_click(cx.listener(move |this, _ev: &ClickEvent, _w, cx| {
                if this.selected != Some(id) {
                    this.show_original = false;
                }
                this.selected = Some(id);
                cx.notify();
            }));

        let small_button = |suffix: &str, icon: IconName, tooltip: &'static str| {
            Button::new(SharedString::from(format!(
                "{}-item-{suffix}-{id}",
                self.app.meta().id
            )))
            .ghost()
            .compact()
            .icon(icon)
            .tooltip(tooltip)
        };
        let mut tail = h_flex().gap_0p5().flex_none();
        if is_failed {
            tail = tail.child(small_button("retry", IconName::RefreshCw, "重试").on_click(
                cx.listener(move |this, _ev: &ClickEvent, _w, cx| this.retry_item(id, cx)),
            ));
        }
        tail =
            tail.child(small_button("remove", IconName::X, "移除").on_click(
                cx.listener(move |this, _ev: &ClickEvent, _w, cx| this.remove_item(id, cx)),
            ));

        h_flex()
            .w_full()
            .gap_1()
            .child(main)
            .child(tail)
            .into_any_element()
    }

    /// 按参数定义生成一行控件：下拉、滑杆、开关或文本。
    fn render_param(&self, def: &ParamDef, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let entity = cx.entity();
        let app_id = self.app.meta().id;
        let control_id = |key: &str| SharedString::from(format!("{app_id}-param-{key}"));

        let control: AnyElement = match def {
            ParamDef::Select {
                key,
                label,
                options,
                ..
            } => {
                let current = apps::param_str(&self.params, key, "").to_string();
                let shown = options
                    .iter()
                    .find(|(value, _)| *value == current)
                    .map(|(_, name)| name.clone())
                    .unwrap_or_else(|| "请选择".to_string());
                let current_for_menu = current.clone();
                let options_for_menu = options.clone();
                let key_for_menu = key.clone();
                let button = Button::new(control_id(key))
                    .outline()
                    .compact()
                    .w_full()
                    .justify_between()
                    .label(format!("{shown}  ▾"))
                    .dropdown_menu(move |menu, _window, _cx| {
                        let mut menu = menu;
                        for (value, name) in options_for_menu.clone() {
                            let e = entity.clone();
                            let k = key_for_menu.clone();
                            menu = menu.item(
                                PopupMenuItem::new(name)
                                    .checked(value == current_for_menu)
                                    .on_click(move |_ev, _w, cx| {
                                        e.update(cx, |this: &mut Self, cx| {
                                            this.params
                                                .insert(k.clone(), Value::String(value.clone()));
                                            // 换了选项之后，已经处理完的图片也按新参数重新处理，
                                            // 结果区立刻跟着更新；等着的任务可能也可以开始了。
                                            this.requeue_finished();
                                            this.pump(cx);
                                            cx.notify();
                                        });
                                    }),
                            );
                        }
                        menu
                    });
                // 与滑杆同一套版式：名称在左，控件占满余下的宽度。
                h_flex()
                    .w_full()
                    .gap_2()
                    .child(
                        div()
                            .flex_none()
                            .w(px(88.))
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(label.clone()),
                    )
                    .child(div().flex_1().min_w_0().child(button))
                    .into_any_element()
            }
            ParamDef::Slider { key, label, .. } => {
                let Some(state) = self.sliders.get(key) else {
                    return div().into_any_element();
                };
                let value = match state.read(cx).value() {
                    SliderValue::Single(v) => v,
                    SliderValue::Range(a, _) => a,
                };
                // 整数值不带小数（例如按百分比取值的参数）。
                let shown = if (value - value.round()).abs() < 1e-4 {
                    format!("{}", value.round() as i64)
                } else {
                    format!("{value:.1}")
                };
                // 容器要撑满一行，否则滑杆会被挤到只剩一个滑块的宽度。
                h_flex()
                    .w_full()
                    .gap_2()
                    .child(
                        div()
                            .flex_none()
                            .w(px(88.))
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(label.clone()),
                    )
                    .child(div().flex_1().min_w_0().child(Slider::new(state)))
                    .child(
                        div()
                            .flex_none()
                            .w(px(44.))
                            .text_right()
                            .text_sm()
                            .text_color(theme.foreground)
                            .child(shown),
                    )
                    .into_any_element()
            }
            ParamDef::Switch { key, label, .. } => {
                let checked = apps::param_bool(&self.params, key, false);
                let key = key.clone();
                Switch::new(control_id(&key))
                    .checked(checked)
                    .label(label.clone())
                    .on_click(move |checked: &bool, _window, cx| {
                        entity.update(cx, |this: &mut Self, cx| {
                            this.params.insert(key.clone(), Value::Bool(*checked));
                            cx.notify();
                        });
                    })
                    .into_any_element()
            }
            ParamDef::Text { key, label, .. } => {
                let Some(state) = self.text_inputs.get(key) else {
                    return div().into_any_element();
                };
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(label.clone()),
                    )
                    .child(TextInput::new(state))
                    .into_any_element()
            }
        };
        h_flex().w_full().child(control).into_any_element()
    }

    /// 模型还没下载时顶在结果区上方的提示条。
    fn render_missing_packs(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let missing = self.missing_packs();
        if missing.is_empty() {
            return None;
        }
        let theme = cx.theme().clone();
        let mut buttons = h_flex().flex_wrap().gap_2();
        for pack_id in missing {
            let Some(pack) = modelhub::pack(pack_id) else {
                continue;
            };
            let status = modelhub::status(pack_id);
            if status.is_ready() {
                continue;
            }
            let mut cell = h_flex().gap_2().child(pack_tag(&status));
            if !status.is_downloading() {
                cell = cell.child(
                    Button::new(SharedString::from(format!(
                        "{}-install-{pack_id}",
                        self.app.meta().id
                    )))
                    .primary()
                    .compact()
                    .icon(IconName::Download)
                    .label(format!(
                        "下载 {}（{}）",
                        pack.name,
                        modelhub::format_bytes(pack.total_bytes)
                    ))
                    .on_click(move |_ev, _w, _cx| {
                        if let Err(e) = modelhub::install(pack_id) {
                            tlog(&format!("install {}: {e}", pack_id));
                        }
                    }),
                );
            }
            buttons = buttons.child(cell);
        }
        Some(
            h_flex()
                .w_full()
                .items_start()
                .gap_3()
                .p_3()
                .rounded_lg()
                .border_1()
                .border_color(theme.warning)
                .child(
                    Icon::new(IconName::Package)
                        .size_5()
                        .flex_none()
                        .text_color(theme.warning),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_2()
                        .child(
                            div()
                                .text_sm()
                                .text_color(theme.foreground)
                                .child("这个能力需要先下载模型，下载完成后会自动开始处理。"),
                        )
                        .child(buttons),
                )
                .into_any_element(),
        )
    }

    fn render_result(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let meta = self.app.meta();
        let item = self.selected_item();
        let hint = self
            .hint
            .as_ref()
            .filter(|(_, at)| at.elapsed() < HINT_WINDOW)
            .map(|(message, _)| message.clone());

        let source = item.map(|it| it.label.clone()).unwrap_or_default();
        let current_id = item.map(|it| it.id);
        let mut buttons = h_flex().gap_1();
        match item.and_then(|it| it.output.as_ref()) {
            Some(Output::Text(text)) => {
                let has_text = !text.is_empty();
                buttons = buttons
                    .child(
                        Button::new(SharedString::from(format!("{}-copy", meta.id)))
                            .ghost()
                            .compact()
                            .icon(IconName::Copy)
                            .label("复制")
                            .disabled(!has_text)
                            .on_click(cx.listener(|this, _ev: &ClickEvent, _w, cx| {
                                this.copy_result_text(cx)
                            })),
                    )
                    .child(
                        Button::new(SharedString::from(format!("{}-save", meta.id)))
                            .ghost()
                            .compact()
                            .icon(IconName::Save)
                            .label("保存")
                            .disabled(!has_text)
                            .on_click(cx.listener(|this, _ev: &ClickEvent, _w, cx| {
                                this.save_result_text(cx)
                            })),
                    );
            }
            Some(Output::Image(_)) => {
                buttons = buttons
                    .child(
                        Button::new(SharedString::from(format!("{}-copy-image", meta.id)))
                            .ghost()
                            .compact()
                            .icon(IconName::Copy)
                            .label("复制图片")
                            .on_click(cx.listener(|this, _ev: &ClickEvent, _w, cx| {
                                this.copy_result_image(cx)
                            })),
                    )
                    .child(
                        Button::new(SharedString::from(format!("{}-save-image", meta.id)))
                            .ghost()
                            .compact()
                            .icon(IconName::Save)
                            .label("保存")
                            .on_click(cx.listener(|this, _ev: &ClickEvent, _w, cx| {
                                this.save_result_image(cx)
                            })),
                    )
                    .child(
                        Button::new(SharedString::from(format!("{}-compare", meta.id)))
                            .ghost()
                            .compact()
                            .icon(IconName::Contrast)
                            .label(if self.show_original {
                                "查看结果"
                            } else {
                                "对比原图"
                            })
                            .on_click(cx.listener(|this, _ev: &ClickEvent, _w, cx| {
                                this.show_original = !this.show_original;
                                cx.notify();
                            })),
                    );
            }
            _ => {}
        }
        buttons = buttons.child(
            Button::new(SharedString::from(format!("{}-clear", meta.id)))
                .ghost()
                .compact()
                .icon(IconName::Eraser)
                .label("清空列表")
                .disabled(self.items.is_empty())
                .on_click(cx.listener(|this, _ev: &ClickEvent, _w, cx| this.clear_items(cx))),
        );

        let header = h_flex()
            .w_full()
            .justify_between()
            .gap_2()
            .px_3()
            .py_2()
            .child(
                v_flex()
                    .min_w_0()
                    .gap_0p5()
                    .child(div().text_sm().text_color(theme.foreground).child("结果"))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .truncate()
                            .child(if source.is_empty() {
                                "还没有输入".to_string()
                            } else {
                                source
                            }),
                    ),
            )
            .child(buttons);

        let body: AnyElement = match item {
            None => Empty::new()
                .flex_1()
                .min_h_0()
                .header(
                    EmptyHeader::new()
                        .media(EmptyMedia::new().child(Icon::new(IconName::ImagePlus)))
                        .title(EmptyTitle::new().child("等待输入"))
                        .description(
                            EmptyDescription::new()
                                .child(format!("把图片交给「{}」，结果会显示在这里", meta.name)),
                        ),
                )
                .into_any_element(),
            Some(it) => match (&it.state, it.output.as_ref()) {
                (ItemProgress::Running { fraction, message }, _) => {
                    let bar = Progress::new(SharedString::from(format!("{}-progress", meta.id)))
                        .value(if *fraction <= 0.0 { 0.03 } else { *fraction });
                    v_flex()
                        .flex_1()
                        .min_h_0()
                        .items_center()
                        .justify_center()
                        .gap_3()
                        .p_3()
                        .child(div().w(px(260.)).child(bar))
                        .child(
                            div()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child(message.clone()),
                        )
                        .child(
                            Button::new(SharedString::from(format!("{}-cancel", meta.id)))
                                .outline()
                                .compact()
                                .icon(IconName::X)
                                .label("取消")
                                .on_click(cx.listener(|this, _ev: &ClickEvent, _w, cx| {
                                    this.cancel_active(cx)
                                })),
                        )
                        .into_any_element()
                }
                (ItemProgress::Failed(message), _) => v_flex()
                    .flex_1()
                    .min_h_0()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .p_3()
                    .child(
                        Icon::new(IconName::CircleX)
                            .size_6()
                            .text_color(theme.danger),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.foreground)
                            .child("处理失败"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .text_center()
                            .child(message.clone()),
                    )
                    .children(current_id.map(|id| {
                        Button::new(SharedString::from(format!("{}-retry", meta.id)))
                            .outline()
                            .compact()
                            .icon(IconName::RefreshCw)
                            .label("重试")
                            .on_click(cx.listener(move |this, _ev: &ClickEvent, _w, cx| {
                                this.retry_item(id, cx)
                            }))
                    }))
                    .into_any_element(),
                (_, Some(Output::Text(text))) => div()
                    .id(SharedString::from(format!("{}-output", meta.id)))
                    .flex_1()
                    .min_h_0()
                    .p_3()
                    .text_sm()
                    .text_color(theme.foreground)
                    .overflow_y_scrollbar()
                    .child(text.clone())
                    .into_any_element(),
                (_, Some(Output::Image(_))) => {
                    // 抠图结果的透明区垫棋盘格显示；按「对比原图」时切回输入图。
                    let preview = if self.show_original {
                        images::render_image(&it.image, PREVIEW_EDGE)
                    } else {
                        it.preview.clone().unwrap_or_else(|| {
                            images::render_image_visible(&it.image, PREVIEW_EDGE)
                        })
                    };
                    div()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .p_3()
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(theme.muted)
                        .rounded_md()
                        .child(img(preview).size_full().object_fit(ObjectFit::Contain))
                        .into_any_element()
                }
                (_, Some(Output::Audio(_))) => div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .p_3()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("音频结果：试听与保存即将支持")
                    .into_any_element(),
                _ => Empty::new()
                    .flex_1()
                    .min_h_0()
                    .header(
                        EmptyHeader::new()
                            .media(EmptyMedia::new().child(Icon::new(IconName::LoaderCircle)))
                            .title(EmptyTitle::new().child("等待处理"))
                            .description(EmptyDescription::new().child("模型就绪后会自动开始")),
                    )
                    .into_any_element(),
            },
        };

        let running = self
            .items
            .iter()
            .any(|it| matches!(it.state, ItemProgress::Running { .. }));
        let queued = self
            .items
            .iter()
            .filter(|it| it.state == ItemProgress::Queued)
            .count();
        let done = self
            .items
            .iter()
            .filter(|it| matches!(it.state, ItemProgress::Done(_)))
            .count();
        // 图片结果标出处理前后的尺寸，让「放大了几倍」一眼可见。
        let size_note = match item.and_then(|it| it.output.as_ref()) {
            Some(Output::Image(payload)) => Some(format!(
                "{}×{} → {}×{}",
                item.map(|it| it.image.width()).unwrap_or_default(),
                item.map(|it| it.image.height()).unwrap_or_default(),
                payload.image.width(),
                payload.image.height()
            )),
            _ => None,
        };
        let mut footer_text = format!("{} 张 · 完成 {done}", self.items.len());
        if running {
            footer_text.push_str(" · 处理中…");
        }
        if queued > 0 {
            footer_text.push_str(&format!(" · 排队 {queued}"));
        }
        let footer =
            h_flex()
                .w_full()
                .justify_between()
                .gap_2()
                .px_3()
                .py_2()
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(footer_text),
                )
                .child(
                    h_flex()
                        .flex_1()
                        .justify_end()
                        .gap_3()
                        .children(size_note.map(|note| {
                            div().text_xs().text_color(theme.muted_foreground).child(
                                if self.show_original {
                                    format!("{note} · 原图")
                                } else {
                                    note
                                },
                            )
                        }))
                        .children(hint.map(|message| {
                            div().text_xs().text_color(theme.success).child(message)
                        })),
                );

        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .gap_3()
            .children(self.render_missing_packs(cx))
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .rounded_lg()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.group_box)
                    .child(div().flex_none().child(header))
                    .child(divider(&theme))
                    .child(body)
                    .child(divider(&theme))
                    .child(div().flex_none().child(footer)),
            )
            .into_any_element()
    }

    fn copy_result_text(&mut self, cx: &mut Context<Self>) {
        let Some(Output::Text(text)) = self.selected_item().and_then(|it| it.output.as_ref())
        else {
            return;
        };
        if text.is_empty() {
            self.show_hint("没有可复制的内容", cx);
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
        self.show_hint("已复制到剪贴板", cx);
    }

    fn save_result_text(&mut self, cx: &mut Context<Self>) {
        let Some(Output::Text(text)) = self.selected_item().and_then(|it| it.output.as_ref())
        else {
            return;
        };
        if text.is_empty() {
            self.show_hint("没有可保存的内容", cx);
            return;
        }
        let source: String = self
            .selected_item()
            .map(|it| it.label.clone())
            .unwrap_or_default();
        let stem: String = source
            .chars()
            .take(24)
            .map(|c| if "\\/:*?\"<>|".contains(c) { '_' } else { c })
            .collect();
        let name = if stem.is_empty() {
            format!("{} 结果.txt", self.app.meta().name)
        } else {
            format!("{stem} · {}.txt", self.app.meta().name)
        };
        save_text(&self.settings, text.clone(), &name, cx);
    }
}

impl ImageInput for ToolPage {
    fn receive_images(&mut self, images: Vec<LoadedImage>, cx: &mut Context<Self>) {
        if !self.accepts_images() {
            self.show_hint(format!("「{}」不接受图片输入", self.app.meta().name), cx);
            return;
        }
        let mut last_id = None;
        let mut failed = 0usize;
        for image in images {
            match image.image {
                Ok(img) => {
                    self.next_id += 1;
                    let id = self.next_id;
                    let label = self.unique_label(&image.label);
                    self.items.push(ToolItem {
                        id,
                        label,
                        image: Arc::new(img),
                        state: ItemProgress::Queued,
                        output: None,
                        preview: None,
                    });
                    last_id = Some(id);
                }
                Err(e) => {
                    failed += 1;
                    tlog(&format!("receive_images: {} 无法解码: {e}", image.label));
                }
            }
        }
        if failed > 0 {
            self.show_hint(format!("{failed} 张图片无法打开"), cx);
        }
        if let Some(id) = last_id {
            self.selected = Some(id);
            self.show_original = false;
        }
        self.pump(cx);
        cx.notify();
    }

    fn input_hint(&mut self, message: String, cx: &mut Context<Self>) {
        self.show_hint(message, cx);
    }

    fn capture(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let jobs = self.jobs.clone();
        crate::capture::screenshot(window, cx, &jobs, |this, shot, cx| match shot {
            Ok(Some(image)) => this.receive_image(image, "屏幕截图", cx),
            Ok(None) => {}
            Err(e) => this.show_hint(format!("截图失败：{e}"), cx),
        });
    }

    fn wants_capture(&self) -> bool {
        self.app.meta().accepts(InputKind::ScreenRegion)
    }

    fn drag_over(&mut self, cx: &mut Context<Self>) {
        self.drag_over = Some(Instant::now());
        cx.notify();
    }
}

impl Render for ToolPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let meta = self.app.meta();
        let header = page_header(meta.name, meta.description, self.render_packs(cx), cx);
        let left = self.render_left(cx);
        let right = self.render_result(cx);
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(div().flex_none().px_5().pt_5().pb_4().child(header))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_stretch()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .px_5()
                    .pb_5()
                    .gap_4()
                    .child(left)
                    .child(right),
            )
    }
}
