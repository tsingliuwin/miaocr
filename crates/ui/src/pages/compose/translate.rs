//! 截图翻译朗读页：左边是输入图片和翻译设置，右边按「识别 → 翻译 → 朗读」三步显示。
//!
//! 每一步的结果单独显示、可以复制；某一步失败或者改了参数，可以从那一步重做，
//! 不用整条流水线从头来。三步跑在一条后台线程上，每做完一步就把结果送回界面。

use std::panic::AssertUnwindSafe;
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::anyhow;
use apps::translate::{self, Language};
use apps::{CancelToken, Params};
use audio::{Playback, Pcm};
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState, SliderValue};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::theme::{ActiveTheme, Theme};
use gpui_kit::component::{Disableable as _, Icon};
use gpui_kit::{prelude::FluentBuilder as _, *};
use image::DynamicImage;
use serde_json::Value;
use smol::Timer;

use crate::app::{h_flex, v_flex};
use crate::images::{self, PREVIEW_EDGE};
use crate::logging::tlog;
use crate::ocr_worker::{BaiduCfg, OcrJob};
use crate::settings::AppSettings;
use crate::workbench::{
    card, divider, drop_placeholder, format_duration, input_actions, labeled_row, page_header,
    pack_tag, select_control, state_tag, track_drops, waveform, ImageInput, ItemProgress,
    LoadedImage, ParamPick, HINT_WINDOW,
};

/// 这个页面在应用注册表里对应的 应用 id。
pub const TRANSLATE_APP_ID: &str = "snap-translate";
/// 左栏（输入与设置）的宽度。
const LEFT_WIDTH: f32 = 312.;
/// 拖放高亮在最后一次拖动事件之后保留这么久。
const DRAG_AFTERGLOW: Duration = Duration::from_millis(400);
/// 轮询间隔：模型中心变化、播放进度、提示过期。
const TICK: Duration = Duration::from_millis(300);
/// 识别结果和译文各自的显示高度上限。
const TEXT_HEIGHT: f32 = 150.;
/// 波形的竖条数。
const WAVE_BUCKETS: usize = 160;

/// 三步的下标。
const RECOGNIZE: usize = 0;
const TRANSLATE: usize = 1;
const SPEAK: usize = 2;
const STEP_TITLES: [&str; 3] = ["识别文字", "翻译", "朗读译文"];

/// 一步的结果和它的状态。
struct Step<T> {
    state: ItemProgress,
    value: Option<T>,
}

impl<T> Step<T> {
    fn idle() -> Self {
        Self {
            state: ItemProgress::Idle,
            value: None,
        }
    }
}

struct Speech {
    pcm: Arc<Pcm>,
    peaks: Arc<Vec<f32>>,
}

/// 正在跑的那一轮：从哪一步开始、取消信号。
struct Active {
    cancel: CancelToken,
}

/// 后台线程送回来的事件。
enum Event {
    Progress {
        step: usize,
        fraction: f32,
        message: String,
    },
    Step {
        step: usize,
        result: Result<StepValue, String>,
        elapsed: Duration,
    },
}

enum StepValue {
    Text(String),
    Speech(Speech),
}

pub struct TranslatePage {
    jobs: Sender<OcrJob>,
    settings: Entity<AppSettings>,
    image: Option<Arc<DynamicImage>>,
    label: String,
    /// 输入图片的渲染缓存。
    preview: Option<Arc<RenderImage>>,
    params: Params,
    speed: Entity<SliderState>,
    source: Step<String>,
    translation: Step<String>,
    speech: Step<Speech>,
    active: Option<Active>,
    playing: Option<Playback>,
    /// 因为模型没就绪而没启动成的那一轮，模型到了再启动。
    pending: Option<usize>,
    drag_over: Option<Instant>,
    /// 页脚的临时提示与出现时间。
    hint: Option<(String, Instant)>,
    hub_version: u64,
    config_mtime: Option<SystemTime>,
    engine_ok: bool,
    /// 点了取消之后、线程还没停下来之前。
    cancel_requested: bool,
}

impl TranslatePage {
    pub fn new(
        jobs: Sender<OcrJob>,
        settings: Entity<AppSettings>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let meta = apps::get(TRANSLATE_APP_ID)
            .expect("应登记截图翻译朗读应用")
            .meta();
        let speed = cx.new(|_| {
            SliderState::new()
                .min(0.5)
                .max(2.0)
                .step(0.1)
                .default_value(1.0)
        });
        let page = Self {
            jobs,
            settings,
            image: None,
            label: String::new(),
            preview: None,
            params: meta.params.defaults(),
            speed,
            source: Step::idle(),
            translation: Step::idle(),
            speech: Step::idle(),
            active: None,
            playing: None,
            pending: None,
            drag_over: None,
            hint: None,
            hub_version: modelhub::version(),
            config_mtime: llm_config_mtime(),
            engine_ok: audio::engine_available(),
            cancel_requested: false,
        };
        cx.subscribe(&page.speed, |this, _emitter, event: &SliderEvent, cx| {
            let value = match event {
                SliderEvent::Change(v) | SliderEvent::Release(v) => *v,
            };
            if let SliderValue::Single(v) = value {
                this.params.insert("speed".into(), Value::from(v));
                this.params_changed("speed", cx);
            }
        })
        .detach();
        cx.spawn(async move |this, cx| loop {
            Timer::after(TICK).await;
            if this.update(cx, |this, cx| this.tick(cx)).is_err() {
                break;
            }
        })
        .detach();
        page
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

    fn target(&self) -> &'static Language {
        translate::language(apps::param_str(&self.params, "target", "zh"))
    }

    /// 这一轮要不要朗读：开关打开，且目标语言读得了。
    fn wants_speech(&self) -> bool {
        apps::param_bool(&self.params, "speak", true) && self.target().speakable
    }

    /// 这一轮最后一步是哪一步：不朗读时到翻译为止。
    fn last_step(&self) -> usize {
        if self.wants_speech() {
            SPEAK
        } else {
            TRANSLATE
        }
    }

    /// 从 `from` 开始跑还缺哪些模型包。
    fn missing_from(&self, from: usize) -> Vec<&'static str> {
        let mut missing = Vec::new();
        if from <= RECOGNIZE && !modelhub::is_ready("ocr-ppocrv6") {
            missing.push("ocr-ppocrv6");
        }
        if from <= SPEAK && self.wants_speech() && !modelhub::is_ready("tts-kokoro") {
            missing.push("tts-kokoro");
        }
        missing
    }

    fn tick(&mut self, cx: &mut Context<Self>) {
        let mut changed = false;
        let version = modelhub::version();
        if version != self.hub_version {
            self.hub_version = version;
            self.pump(cx);
            changed = true;
        }
        let engine_ok = audio::engine_available();
        if engine_ok != self.engine_ok {
            self.engine_ok = engine_ok;
            self.pump(cx);
            changed = true;
        }
        let mtime = llm_config_mtime();
        if mtime != self.config_mtime {
            self.config_mtime = mtime;
            changed = true;
        }
        // 放完了就把句柄收掉；播放中要跟着刷新进度
        if self
            .playing
            .as_ref()
            .is_some_and(|playback| !playback.is_playing())
        {
            self.playing = None;
            changed = true;
        }
        if self.playing.is_some() {
            changed = true;
        }
        if self
            .drag_over
            .as_ref()
            .is_some_and(|at| at.elapsed() > DRAG_AFTERGLOW)
        {
            self.drag_over = None;
            changed = true;
        }
        if self
            .hint
            .as_ref()
            .is_some_and(|(_, at)| at.elapsed() > HINT_WINDOW)
        {
            self.hint = None;
            changed = true;
        }
        if changed {
            cx.notify();
        }
    }

    /// 模型到了之后，把之前没启动成的那一轮放行。
    fn pump(&mut self, cx: &mut Context<Self>) {
        if let Some(from) = self.pending.take() {
            self.start(from, cx);
        }
    }

    /// 改了参数：目标语言（或朗读开关）变了要重翻，音色、语速变了只要重新朗读。
    fn params_changed(&mut self, key: &str, cx: &mut Context<Self>) {
        cx.notify();
        if self.active.is_some() {
            return;
        }
        if key == "target" || key == "speak" {
            if self.source.value.is_some() {
                self.start(TRANSLATE, cx);
            }
        } else if self.translation.value.is_some() && self.wants_speech() {
            self.start(SPEAK, cx);
        }
    }

    fn stop_playing(&mut self) {
        if let Some(playback) = self.playing.take() {
            playback.stop();
        }
    }

    /// 从第 `from` 步开始跑（含）。前面步骤的结果沿用。
    fn start(&mut self, from: usize, cx: &mut Context<Self>) {
        if self.active.is_some() {
            return;
        }
        if from <= RECOGNIZE && self.image.is_none() {
            return;
        }
        if from >= TRANSLATE && self.source.value.is_none() {
            self.show_hint("先识别出文字，才能往下走", cx);
            return;
        }
        if from >= SPEAK && self.translation.value.is_none() {
            self.show_hint("先翻译出译文，才能朗读", cx);
            return;
        }
        let missing = self.missing_from(from);
        if !missing.is_empty() {
            self.pending = Some(from);
            cx.notify();
            return;
        }
        self.pending = None;
        self.cancel_requested = false;
        // 从这一步起的结果全部作废
        if from == RECOGNIZE {
            self.source = Step::idle();
        }
        if from <= TRANSLATE {
            self.translation = Step::idle();
        }
        if from <= SPEAK {
            self.stop_playing();
            self.speech = Step::idle();
        }
        let last_step = self.last_step();
        for step in from..=last_step {
            *self.step_mut(step) = ItemProgress::Queued;
        }

        let cancel = CancelToken::new();
        self.active = Some(Active {
            cancel: cancel.clone(),
        });
        let image = self.image.clone();
        let source = self.source.value.clone();
        let translation = self.translation.value.clone();
        let params = self.params.clone();
        let jobs = self.jobs.clone();
        let thread_cancel = cancel.clone();
        let (tx, rx) = smol::channel::unbounded::<Event>();
        let spawned = std::thread::Builder::new()
            .name("app-translate".into())
            .spawn(move || {
                let mut finished = false;
                let _ = std::panic::catch_unwind(AssertUnwindSafe(|| {
                    run_steps(
                        image,
                        source,
                        translation,
                        from,
                        &params,
                        &jobs,
                        &thread_cancel,
                        &tx,
                    );
                    finished = true;
                }));
                // 被取消或者线程异常退出：给界面一个收尾的事件
                if thread_cancel.is_cancelled() {
                    let _ = smol::block_on(tx.send(Event::Step {
                        step: from,
                        result: Err("已取消".into()),
                        elapsed: Duration::ZERO,
                    }));
                } else if !finished {
                    let _ = smol::block_on(tx.send(Event::Step {
                        step: from,
                        result: Err("处理线程异常退出，请重试".into()),
                        elapsed: Duration::ZERO,
                    }));
                }
            });
        if let Err(e) = spawned {
            self.cancel_requested = false;
            self.active = None;
            self.reset_running();
            self.show_hint(format!("无法启动后台线程：{e}"), cx);
            return;
        }
        cx.spawn(async move |this, cx| {
            while let Ok(event) = rx.recv().await {
                let last = matches!(event, Event::Step { step, .. } if step >= last_step);
                let gone = this
                    .update(cx, |page, cx| page.on_event(event, cx))
                    .is_err();
                if last || gone {
                    break;
                }
            }
        })
        .detach();
        tlog(&format!("translate: 从第 {} 步开始", from + 1));
        cx.notify();
    }

    /// 把排队中、处理中的步骤放回「未处理」（取消或者启动失败之后）。
    fn reset_running(&mut self) {
        for step in RECOGNIZE..=SPEAK {
            if matches!(
                self.step_state(step),
                ItemProgress::Queued | ItemProgress::Running { .. }
            ) {
                *self.step_mut(step) = ItemProgress::Idle;
            }
        }
    }

    fn on_event(&mut self, event: Event, cx: &mut Context<Self>) {
        let cancelled = self
            .active
            .as_ref()
            .is_some_and(|active| active.cancel.is_cancelled());
        match event {
            Event::Progress {
                step,
                fraction,
                message,
            } => {
                if !cancelled {
                    *self.step_mut(step) = ItemProgress::Running { fraction, message };
                }
            }
            Event::Step {
                step,
                result,
                elapsed,
            } => {
                let failed = result.is_err();
                // 取消之后送到的结果不算数
                if !cancelled {
                    match (step, result) {
                        (RECOGNIZE, Ok(StepValue::Text(text))) => {
                            self.source.value = Some(text);
                            self.source.state = ItemProgress::Done(elapsed);
                        }
                        (TRANSLATE, Ok(StepValue::Text(text))) => {
                            self.translation.value = Some(text);
                            self.translation.state = ItemProgress::Done(elapsed);
                        }
                        (SPEAK, Ok(StepValue::Speech(speech))) => {
                            self.speech.value = Some(speech);
                            self.speech.state = ItemProgress::Done(elapsed);
                        }
                        (_, Ok(_)) => tlog("translate: 步骤和结果的类型对不上"),
                        (_, Err(message)) => {
                            *self.step_mut(step) = ItemProgress::Failed(message);
                        }
                    }
                }
                // 这一步失败，或者已经是最后一步：这一轮结束
                let finished = cancelled || failed || step >= self.last_step();
                if finished {
                    self.active = None;
                    self.cancel_requested = false;
                    // 没轮到的步骤不再「排队中」：失败停在原地，重做时再从那一步起排队
                    self.reset_running();
                    if cancelled {
                        // 等着的新一轮（比如换了图片）现在可以开始了
                        self.pump(cx);
                    }
                }
            }
        }
        cx.notify();
    }

    fn step_state(&self, step: usize) -> &ItemProgress {
        match step {
            RECOGNIZE => &self.source.state,
            TRANSLATE => &self.translation.state,
            _ => &self.speech.state,
        }
    }

    fn step_mut(&mut self, step: usize) -> &mut ItemProgress {
        match step {
            RECOGNIZE => &mut self.source.state,
            TRANSLATE => &mut self.translation.state,
            _ => &mut self.speech.state,
        }
    }

    fn cancel_active(&mut self, cx: &mut Context<Self>) {
        if let Some(active) = &self.active {
            active.cancel.cancel();
            self.cancel_requested = true;
        }
        cx.notify();
    }

    fn toggle_play(&mut self, cx: &mut Context<Self>) {
        if self.playing.is_some() {
            self.stop_playing();
            cx.notify();
            return;
        }
        let Some(pcm) = self
            .speech
            .value
            .as_ref()
            .map(|speech| Arc::clone(&speech.pcm))
        else {
            return;
        };
        let task = cx.background_spawn(async move {
            audio::play(&pcm, None::<Box<dyn FnOnce() + Send>>)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |page, cx| match result {
                Ok(playback) => {
                    page.playing = Some(playback);
                    cx.notify();
                }
                Err(e) => page.show_hint(format!("无法播放：{e}"), cx),
            });
        })
        .detach();
    }

    fn played_fraction(&self) -> Option<f32> {
        let playback = self.playing.as_ref()?;
        let duration = playback.duration();
        Some(if duration > 0.0 {
            (playback.position() / duration) as f32
        } else {
            0.0
        })
    }

    fn copy(&mut self, text: Option<String>, cx: &mut Context<Self>) {
        match text.filter(|t| !t.trim().is_empty()) {
            Some(text) => {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                self.show_hint("已复制到剪贴板", cx);
            }
            None => self.show_hint("没有可复制的内容", cx),
        }
    }

    fn save_wav(&self, cx: &mut Context<Self>) {
        let Some(speech) = &self.speech.value else {
            return;
        };
        let pcm = (*speech.pcm).clone();
        let dir = self.settings.read(cx).output_dir();
        let stem: String = self
            .translation
            .value
            .as_deref()
            .unwrap_or("朗读")
            .chars()
            .take(16)
            .map(|c| {
                if "\\/:*?\"<>|".contains(c) || c.is_control() {
                    '_'
                } else {
                    c
                }
            })
            .collect();
        let name = format!("{} · 朗读.wav", stem.trim_end());
        let receiver = cx.prompt_for_new_path(&dir, Some(&name));
        cx.spawn(async move |_this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let Ok(Ok(Some(path))) = receiver.await else {
                return;
            };
            let shown = path.display().to_string();
            let task = cx
                .background_executor()
                .spawn(async move { audio::wav::write(&path, &pcm) });
            if let Err(e) = task.await {
                tlog(&format!("保存音频失败 {shown}: {e}"));
            }
        })
        .detach();
    }

    // ── 渲染 ────────────────────────────────────────────────────────────────

    fn render_left(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let mut column = v_flex().w(px(LEFT_WIDTH)).flex_none().h_full().gap_3();

        // 输入卡片
        let drag_over = self
            .drag_over
            .as_ref()
            .is_some_and(|at| at.elapsed() < DRAG_AFTERGLOW);
        let actions = input_actions::<TranslatePage>("tr", self.wants_capture(), cx);
        let body = match (&self.image, &self.preview) {
            (Some(image), Some(preview)) => v_flex()
                .w_full()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .w_full()
                        .h(px(150.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            img(preview.clone())
                                .max_w_full()
                                .max_h_full()
                                .object_fit(ObjectFit::Contain),
                        ),
                )
                .child(div().w_full().truncate().text_center().text_xs().text_color(theme.muted_foreground).child(self.label.clone()))
                .child(div().text_xs().text_color(theme.muted_foreground).child(format!(
                    "{}×{} · 换一张图会从头开始",
                    image.width(),
                    image.height()
                )))
                .into_any_element(),
            _ => drop_placeholder("把带文字的图片拖到这里，或用上面的按钮添加", drag_over, cx),
        };
        let body = track_drops(
            v_flex()
                .id("tr-drop")
                .w_full()
                .flex_1()
                .min_h_0()
                .gap_2()
                .when(drag_over, |this| this.bg(theme.drop_target))
                .rounded_md()
                .child(body),
            cx,
        );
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

        // 设置卡片
        let entity = cx.entity();
        let target = select_control::<TranslatePage>(
            "tr",
            "target",
            "翻译成",
            &translate::LANGUAGES
                .iter()
                .map(|l| (l.code.to_string(), l.name.to_string()))
                .collect::<Vec<_>>(),
            apps::param_str(&self.params, "target", "zh"),
            cx,
        );
        let speak = apps::param_bool(&self.params, "speak", true);
        let mut settings_card = card(cx)
            .w_full()
            .flex_none()
            .gap_3()
            .p_3()
            .child(div().text_sm().text_color(theme.foreground).child("翻译设置"))
            .child(target)
            .child(
                Switch::new("tr-param-speak")
                    .checked(speak)
                    .label("朗读译文")
                    .on_click(move |checked: &bool, _window, cx| {
                        entity.update(cx, |this: &mut Self, cx| {
                            this.params.insert("speak".into(), Value::Bool(*checked));
                            this.params_changed("speak", cx);
                        });
                    }),
            );
        if speak {
            let voice = select_control::<TranslatePage>(
                "tr",
                "voice",
                "音色",
                &apps::tts::voice_options(),
                apps::param_str(&self.params, "voice", &audio::tts::DEFAULT_VOICE.to_string()),
                cx,
            );
            let speed_value = apps::param_f32(&self.params, "speed", 1.0);
            let speed_row = labeled_row(
                "语速",
                h_flex()
                    .w_full()
                    .gap_2()
                    .child(div().flex_1().min_w_0().child(Slider::new(&self.speed)))
                    .child(
                        div()
                            .flex_none()
                            .w(px(40.))
                            .text_right()
                            .text_sm()
                            .text_color(theme.foreground)
                            .child(format!("{speed_value:.1}×")),
                    ),
                cx,
            );
            settings_card = settings_card.child(voice).child(speed_row);
        }
        // 翻译要用大模型：没配接口时在设置卡片里提醒
        let llm = apps::llm_config();
        let llm_line = if translate::is_mock_endpoint(&llm.base_url) {
            h_flex()
                .gap_1p5()
                .child(Icon::new(IconName::Sparkles).size_4().text_color(theme.primary))
                .child(div().text_xs().text_color(theme.muted_foreground).child(
                    "模拟接口（mock://）：不联网，译文就是原文",
                ))
        } else if llm.api_key.trim().is_empty() {
            h_flex()
                .gap_1p5()
                .child(Icon::new(IconName::TriangleAlert).size_4().text_color(theme.warning))
                .child(div().text_xs().text_color(theme.warning).child("翻译要先配置大模型接口"))
        } else {
            h_flex()
                .gap_1p5()
                .child(Icon::new(IconName::Sparkles).size_4().text_color(theme.primary))
                .child(div().text_xs().text_color(theme.muted_foreground).child(format!(
                    "翻译由 {} 完成",
                    llm.model
                )))
        };
        let note = if self.target().speakable {
            "改了「翻译成」会自动重翻；改音色、语速只重新朗读。"
        } else {
            "这种语言现在还读不出来，只显示译文。"
        };
        column = column.child(
            settings_card
                .child(divider(&theme))
                .child(llm_line)
                .child(div().text_xs().text_color(theme.muted_foreground).child(note)),
        );
        column.into_any_element()
    }

    /// 页头右侧：依赖的模型包。都就绪时只放一个小标签，不占页头的宽度；
    /// 否则逐个列出，并给没下载的包一个下载按钮。
    fn render_packs(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let packs: Vec<(&modelhub::ModelPack, modelhub::PackStatus)> = apps::translate::TRANSLATE_PACKS
            .iter()
            .filter_map(|id| modelhub::pack(id).map(|pack| (pack, modelhub::status(id))))
            .collect();
        if packs.iter().all(|(_, status)| status.is_ready()) {
            return Tag::success().child("模型已就绪").into_any_element();
        }
        let mut row = h_flex().justify_end().gap_2();
        for (pack, status) in packs {
            let pack_id = pack.id;
            row = row.child(
                h_flex()
                    .gap_1p5()
                    .child(div().text_sm().text_color(theme.muted_foreground).child(pack.name.clone()))
                    .child(pack_tag(&status)),
            );
            if !status.is_ready() && !status.is_downloading() {
                row = row.child(
                    Button::new(SharedString::from(format!("tr-download-{}", pack.id)))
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

    /// 这一步现在能不能单独重做：没有别的轮次在跑，且它的输入已经有了。
    fn can_retry(&self, step: usize) -> bool {
        if self.active.is_some() {
            return false;
        }
        match step {
            RECOGNIZE => self.image.is_some(),
            TRANSLATE => self.source.value.is_some(),
            _ => self.translation.value.is_some() && self.wants_speech(),
        }
    }

    fn retry_button(&self, step: usize, cx: &mut Context<Self>) -> Option<AnyElement> {
        self.can_retry(step).then(|| {
            Button::new(SharedString::from(format!("tr-retry-{step}")))
                .ghost()
                .compact()
                .icon(IconName::RefreshCw)
                .label("重做")
                .on_click(cx.listener(move |this, _ev, _w, cx| this.start(step, cx)))
                .into_any_element()
        })
    }

    fn render_step(&self, step: usize, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let state = self.step_state(step);
        let number = div()
            .flex_none()
            .size(px(22.))
            .rounded_full()
            .bg(theme.primary)
            .flex()
            .items_center()
            .justify_center()
            .text_xs()
            .text_color(theme.primary_foreground)
            .child(format!("{}", step + 1));
        let elapsed = match state {
            ItemProgress::Done(elapsed) => format!("{:.1} 秒", elapsed.as_secs_f64()),
            _ => String::new(),
        };
        let mut header = h_flex()
            .w_full()
            .gap_2()
            .child(number)
            .child(div().text_sm().text_color(theme.foreground).child(STEP_TITLES[step]))
            .child(state_tag(state))
            .when(!elapsed.is_empty(), |this| {
                this.child(div().text_xs().text_color(theme.muted_foreground).child(elapsed))
            })
            .child(div().flex_1());
        // 文字结果在标题栏放一个复制按钮
        let text = match step {
            RECOGNIZE => self.source.value.clone(),
            TRANSLATE => self.translation.value.clone(),
            _ => None,
        };
        if let Some(text) = text {
            let length = text.chars().count();
            let copy_text = text.clone();
            header = header
                .child(div().text_xs().text_color(theme.muted_foreground).child(format!("{length} 字")))
                .child(
                    Button::new(SharedString::from(format!("tr-copy-{step}")))
                        .ghost()
                        .compact()
                        .icon(IconName::Copy)
                        .label("复制")
                        .on_click(cx.listener(move |this, _ev, _w, cx| {
                            this.copy(Some(copy_text.clone()), cx)
                        })),
                );
        }
        header = header.children(self.retry_button(step, cx));

        let body = self.step_body(step, &theme, cx);
        card(cx)
            .w_full()
            .flex_none()
            .gap_2()
            .p_3()
            .child(header)
            .child(divider(&theme))
            .child(body)
            .into_any_element()
    }

    fn step_body(&self, step: usize, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let state = self.step_state(step);
        match step {
            RECOGNIZE => match &self.source.value {
                Some(text) => text_block(text, "tr-source-text"),
                None => match state {
                    ItemProgress::Running { message, .. } => {
                        running_line(theme, message.clone(), "正在识别文字…")
                    }
                    ItemProgress::Queued => muted_line(theme, "排队中…"),
                    ItemProgress::Failed(message) => error_line(theme, message),
                    _ => muted_line(theme, "放一张带文字的图片（或者截图）进来，会自动开始"),
                },
            },
            TRANSLATE => match &self.translation.value {
                Some(text) => text_block(text, "tr-translation-text"),
                None => match state {
                    ItemProgress::Running { message, .. } => running_line(theme, message.clone(), "正在请模型翻译…"),
                    ItemProgress::Queued => muted_line(theme, "排队中…"),
                    ItemProgress::Failed(message) => error_line(theme, message),
                    _ => muted_line(theme, "等上一步识别出文字再翻译"),
                },
            },
            _ => match &self.speech.value {
                Some(speech) => {
                    let playing = self.playing.is_some();
                    let controls = h_flex()
                        .w_full()
                        .gap_3()
                        .child(
                            Button::new("tr-play")
                                .outline()
                                .compact()
                                .icon(if playing { IconName::Square } else { IconName::Play })
                                .label(if playing { "停止" } else { "播放" })
                                .on_click(cx.listener(|this, _ev, _w, cx| this.toggle_play(cx))),
                        )
                        .child(div().flex_none().text_sm().text_color(theme.muted_foreground).child(
                            format_duration(speech.pcm.duration()),
                        ))
                        .child(div().flex_1())
                        .child(
                            Button::new("tr-save-wav")
                                .ghost()
                                .compact()
                                .icon(IconName::Save)
                                .label("保存 WAV")
                                .on_click(cx.listener(|this, _ev, _w, cx| this.save_wav(cx))),
                        );
                    // 波形单独一行：它至少要三百多像素宽，挤在按钮中间会画到文字上
                    v_flex()
                        .w_full()
                        .gap_1()
                        .child(controls)
                        .child(waveform(
                            Arc::clone(&speech.peaks),
                            self.played_fraction(),
                            cx,
                        ))
                        .into_any_element()
                }
                None => match state {
                    ItemProgress::Running { fraction, message } => {
                        progress_line(theme, *fraction, message)
                    }
                    ItemProgress::Queued => muted_line(theme, "排队中…"),
                    ItemProgress::Failed(message) => error_line(theme, message),
                    _ => {
                        if !apps::param_bool(&self.params, "speak", true) {
                            muted_line(theme, "已关闭「朗读译文」")
                        } else if !self.target().speakable {
                            muted_line(theme, &format!("{}现在还读不出来，只显示译文", self.target().name))
                        } else {
                            muted_line(theme, "等上一步翻译出译文再朗读")
                        }
                    }
                },
            },
        }
    }

    fn render_result(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let busy = self.active.is_some();
        let cancel_button = busy.then(|| {
            Button::new("tr-cancel")
                .outline()
                .compact()
                .icon(IconName::Square)
                .label(if self.cancel_requested {
                    "正在取消…"
                } else {
                    "取消"
                })
                .disabled(self.cancel_requested)
                .on_click(cx.listener(|this, _ev, _w, cx| this.cancel_active(cx)))
        });
        let hint = self
            .hint
            .as_ref()
            .filter(|(_, at)| at.elapsed() < HINT_WINDOW)
            .map(|(message, _)| message.clone());
        let footer_text = hint.unwrap_or_else(|| {
            if self.source.value.is_some() && self.translation.value.is_some() {
                let count = |text: &str| text.chars().count();
                format!(
                    "原文 {} 字 · 译文 {} 字",
                    self.source.value.as_deref().map(count).unwrap_or(0),
                    self.translation.value.as_deref().map(count).unwrap_or(0)
                )
            } else {
                String::new()
            }
        });
        let footer = h_flex()
            .w_full()
            .gap_3()
            .child(div().flex_1().min_w_0().truncate().text_xs().text_color(theme.muted_foreground).child(footer_text))
            .children(cancel_button);
        let steps = v_flex()
            .id("tr-steps")
            .flex_1()
            .min_h_0()
            .w_full()
            .gap_3()
            .pr_1()
            .overflow_y_scrollbar()
            .child(self.render_step(RECOGNIZE, cx))
            .child(self.render_step(TRANSLATE, cx))
            .child(self.render_step(SPEAK, cx));
        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .gap_2()
            .child(steps)
            .child(footer)
            .into_any_element()
    }
}

// ── 步骤卡片里的小块内容 ───────────────────────────────────────────────────

fn muted_line(theme: &Theme, text: &str) -> AnyElement {
    div()
        .py_2()
        .text_sm()
        .text_color(theme.muted_foreground)
        .child(text.to_string())
        .into_any_element()
}

fn error_line(theme: &Theme, text: &str) -> AnyElement {
    h_flex()
        .gap_2()
        .py_2()
        .child(Icon::new(IconName::CircleX).size_4().flex_none().text_color(theme.danger))
        .child(div().flex_1().min_w_0().text_sm().text_color(theme.danger).child(text.to_string()))
        .into_any_element()
}

fn running_line(theme: &Theme, message: String, fallback: &str) -> AnyElement {
    let text = if message.is_empty() { fallback.to_string() } else { message };
    h_flex()
        .gap_2()
        .py_2()
        .child(Icon::new(IconName::LoaderCircle).size_4().flex_none().text_color(theme.primary))
        .child(div().text_sm().text_color(theme.muted_foreground).child(text))
        .into_any_element()
}

fn progress_line(theme: &Theme, fraction: f32, message: &str) -> AnyElement {
    v_flex()
        .w_full()
        .gap_2()
        .py_2()
        .child(Progress::new("tr-progress")
            .value(fraction.clamp(0.0, 1.0))
            .w_full())
        .child(div().text_xs().text_color(theme.muted_foreground).child(message.to_string()))
        .into_any_element()
}

/// 一段可滚动的文字，最高 [`TEXT_HEIGHT`]。
fn text_block(text: &str, id: &'static str) -> AnyElement {
    div()
        .id(id)
        .w_full()
        .max_h(px(TEXT_HEIGHT))
        .text_sm()
        .overflow_y_scrollbar()
        .child(text.to_string())
        .into_any_element()
}

fn llm_config_mtime() -> Option<SystemTime> {
    std::fs::metadata(crate::settings::data_dir().join("agent_config.json"))
        .and_then(|m| m.modified())
        .ok()
}

// ── 后台线程 ───────────────────────────────────────────────────────────────

/// 识别这一步交给常驻的 OCR 线程：引擎在那边是热的，不用每次重新加载。
fn recognize_on_worker(
    jobs: &Sender<OcrJob>,
    image: &DynamicImage,
    cancel: &CancelToken,
) -> Result<String, String> {
    if cancel.is_cancelled() {
        return Err("已取消".into());
    }
    let (tx, rx) = smol::channel::bounded(1);
    jobs.send(OcrJob::ImageOcr {
        image: image.clone(),
        backend: vision::best_local_backend(),
        baidu: BaiduCfg::default(),
        resp: tx,
    })
    .map_err(|_| "OCR 工作线程已退出".to_string())?;
    let text = smol::block_on(rx.recv())
        .map_err(|_| "OCR 工作线程已退出".to_string())?
        .map_err(|e| format!("{e:#}"))?;
    if text.trim().is_empty() {
        return Err("这张图里没有识别到文字，换一张试试".into());
    }
    Ok(text)
}

/// 从 `from` 这一步跑到结尾，每做完一步就送一个事件。被取消时直接返回：
/// 收尾的事件由调用方补发。
#[allow(clippy::too_many_arguments)]
fn run_steps(
    image: Option<Arc<DynamicImage>>,
    source: Option<String>,
    translation: Option<String>,
    from: usize,
    params: &Params,
    jobs: &Sender<OcrJob>,
    cancel: &CancelToken,
    tx: &smol::channel::Sender<Event>,
) {
    let target = translate::language(apps::param_str(params, "target", "zh"));
    let send = |step: usize, result: Result<StepValue, String>, elapsed: Duration| {
        let _ = smol::block_on(tx.send(Event::Step {
            step,
            result,
            elapsed,
        }));
    };

    let source = if from <= RECOGNIZE {
        let started = Instant::now();
        let image = image.expect("从识别开始时一定有图片");
        let result = recognize_on_worker(jobs, &image, cancel);
        if cancel.is_cancelled() {
            return;
        }
        match result {
            Ok(text) => {
                send(
                    RECOGNIZE,
                    Ok(StepValue::Text(text.clone())),
                    started.elapsed(),
                );
                Some(text)
            }
            Err(message) => {
                send(RECOGNIZE, Err(message), started.elapsed());
                return;
            }
        }
    } else {
        source
    };
    let Some(source) = source else {
        return;
    };

    let translation = if from <= TRANSLATE {
        let started = Instant::now();
        let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
            translate::translate(&source, target, cancel)
        }))
        .unwrap_or_else(|_| Err(anyhow!("翻译线程异常退出")));
        if cancel.is_cancelled() {
            return;
        }
        match result {
            Ok(text) => {
                send(TRANSLATE, Ok(StepValue::Text(text.clone())), started.elapsed());
                Some(text)
            }
            Err(e) => {
                send(TRANSLATE, Err(format!("{e:#}")), started.elapsed());
                return;
            }
        }
    } else {
        translation
    };
    let Some(translation) = translation else {
        return;
    };

    if from <= SPEAK && apps::param_bool(params, "speak", true) && target.speakable {
        let started = Instant::now();
        let progress_tx = tx.clone();
        let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
            translate::speak(
                &translate::clamp_for_speech(&translation),
                params,
                &|fraction, message| {
                    let _ = progress_tx.try_send(Event::Progress {
                        step: SPEAK,
                        fraction,
                        message: message.to_string(),
                    });
                },
                cancel,
            )
        }))
        .unwrap_or_else(|_| Err(anyhow!("合成线程异常退出")));
        if cancel.is_cancelled() {
            return;
        }
        match result {
            Ok(pcm) => send(
                SPEAK,
                Ok(StepValue::Speech(Speech {
                    peaks: Arc::new(pcm.waveform(WAVE_BUCKETS)),
                    pcm: Arc::new(pcm),
                })),
                started.elapsed(),
            ),
            Err(e) => {
                let message = if apps::is_cancelled(&e) {
                    "已取消".to_string()
                } else {
                    format!("{e:#}")
                };
                send(SPEAK, Err(message), started.elapsed());
            }
        }
    }
}

impl ParamPick for TranslatePage {
    fn pick_param(&mut self, key: &str, value: String, cx: &mut Context<Self>) {
        self.params.insert(key.to_string(), Value::String(value));
        self.params_changed(key, cx);
    }
}

impl ImageInput for TranslatePage {
    fn receive_images(&mut self, images: Vec<LoadedImage>, cx: &mut Context<Self>) {
        let mut images = images.into_iter();
        let Some(first) = images.next() else {
            return;
        };
        let skipped = images.count();
        match first.image {
            Ok(image) => {
                self.stop_playing();
                self.preview = Some(images::render_image(&image, PREVIEW_EDGE));
                self.label = first.label;
                self.image = Some(Arc::new(image));
                if let Some(active) = &self.active {
                    // 上一张图还在处理：叫停它，等它收尾后再从头开始
                    active.cancel.cancel();
                    self.cancel_requested = true;
                }
                self.pending = Some(RECOGNIZE);
                self.start(RECOGNIZE, cx);
                if skipped > 0 {
                    self.show_hint(format!("一次只处理一张图片，其余 {skipped} 张没有用上"), cx);
                }
            }
            Err(e) => self.show_hint(format!("打不开 {}：{e:#}", first.label), cx),
        }
    }

    fn input_hint(&mut self, message: String, cx: &mut Context<Self>) {
        self.show_hint(message, cx);
    }

    fn capture(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        crate::capture::screenshot(window, cx, &self.jobs, |page, shot, cx| match shot {
            Ok(Some(image)) => page.receive_image(image, "屏幕截图", cx),
            Ok(None) => {}
            Err(e) => page.input_hint(format!("截图失败：{e}"), cx),
        });
    }

    fn wants_capture(&self) -> bool {
        true
    }

    fn drag_over(&mut self, cx: &mut Context<Self>) {
        self.drag_over = Some(Instant::now());
        cx.notify();
    }
}

impl Render for TranslatePage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let meta = apps::get(TRANSLATE_APP_ID)
            .expect("应登记截图翻译朗读应用")
            .meta();
        let header = page_header(meta.name, meta.description, self.render_packs(cx), cx);
        let left = self.render_left(cx);
        let right = self.render_result(cx);
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(div().flex_none().px_5().pt_5().pb_4().child(header))
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .items_stretch()
                    .px_5()
                    .pb_5()
                    .gap_4()
                    .child(left)
                    .child(right),
            )
    }
}
