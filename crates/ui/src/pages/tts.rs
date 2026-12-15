//! 语音合成页：文字 → 语音。选音色、调语速，合成后自动播放，可以保存成 WAV。
//!
//! 合成跑在自己的线程上（引擎子进程），界面线程只收事件；取消靠 `audio::Cancel`。
//! 把 `.txt` / `.md` 文件拖进来会直接载入文字框。

use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::anyhow;
use apps::Params;
use audio::{Cancel, Pcm, Playback, SynthesizeOptions};
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Textarea, TextareaState};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState, SliderValue};
use gpui_kit::component::theme::ActiveTheme;
use gpui_kit::component::{Disableable as _, Icon};
use gpui_kit::{prelude::FluentBuilder as _, *};
use serde_json::Value;
use smol::Timer;

use crate::app::{h_flex, v_flex};
use crate::logging::tlog;
use crate::settings::AppSettings;
use crate::workbench::{
    card, divider, engine_banner, format_duration, labeled_row, packs_banner, page_header,
    select_control, status_chips, track_file_drops, waveform, FileDrop, ParamPick, HINT_WINDOW,
};

/// 这个页面在应用注册表里的 id。
pub const TTS_APP_ID: &str = "tts";
/// 左栏（朗读设置）的宽度。
const LEFT_WIDTH: f32 = 312.;
/// 拖放高亮在最后一次拖动事件之后保留这么久。
const DRAG_AFTERGLOW: Duration = Duration::from_millis(400);
/// 轮询间隔：播放进度、模型中心变化。
const TICK: Duration = Duration::from_millis(100);
/// 波形的竖条数。
const WAVE_BUCKETS: usize = 160;
/// 一次最多合成这么多字，再长等待时间太久了。
const MAX_TEXT_CHARS: usize = 1000;
/// 「试听音色」朗读的一句话。
const PREVIEW_TEXT: &str = "你好，这是我的声音，很高兴为你朗读。";

enum TtsEvent {
    Progress(f32, String),
    Done(Result<(Pcm, Duration), anyhow::Error>),
}

/// 正在进行的一次合成。
struct Active {
    cancel: Cancel,
    /// 只试听音色，不替换结果区。
    preview: bool,
    voice: i32,
    speed: f32,
    text: String,
}

struct SynthResult {
    pcm: Arc<Pcm>,
    peaks: Arc<Vec<f32>>,
    elapsed: Duration,
    voice: i32,
    speed: f32,
    text: String,
}

pub struct TtsPage {
    settings: Entity<AppSettings>,
    params: Params,
    text: Entity<TextareaState>,
    speed: Entity<SliderState>,
    active: Option<Active>,
    progress: Option<(f32, String)>,
    result: Option<SynthResult>,
    playing: Option<Playback>,
    drag_over: Option<Instant>,
    /// 等着写进文字框的内容（见 [`TtsPage::load_text`]）。
    pending_text: Option<String>,
    /// 页脚的临时提示与出现时间。
    hint: Option<(String, Instant)>,
    hub_version: u64,
    engine_ok: bool,
    /// 点了取消之后、引擎还没停下来之前。
    cancel_requested: bool,
}

fn app_meta() -> Option<&'static apps::AppMeta> {
    apps::get(TTS_APP_ID).map(|app| app.meta())
}

fn voice_label(sid: i32) -> String {
    audio::voices()
        .iter()
        .find(|voice| voice.sid == sid)
        .map(|voice| voice.label())
        .unwrap_or_else(|| format!("音色 {sid}"))
}

/// 合成线程。线程崩了也当成一条失败的结果交回去。
fn spawn_job(
    text: String,
    opts: SynthesizeOptions,
    cancel: Cancel,
    tx: smol::channel::Sender<TtsEvent>,
) {
    // 线程里用克隆，原句柄留给「线程没起来」的兜底
    let thread_tx = tx.clone();
    let spawned = std::thread::Builder::new()
        .name("app-tts".into())
        .spawn(move || {
            let tx = thread_tx;
            let started = Instant::now();
            let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| -> anyhow::Result<Pcm> {
                audio::synthesize(
                    &text,
                    &opts,
                    &|fraction, message| {
                        let _ = tx.try_send(TtsEvent::Progress(fraction, message.to_string()));
                    },
                    &cancel,
                )
            }));
            let result = match outcome {
                Ok(inner) => inner.map(|pcm| (pcm, started.elapsed())),
                Err(payload) => Err(anyhow!(
                    "合成线程崩溃: {}",
                    infer::panic_text(payload.as_ref())
                )),
            };
            let _ = smol::block_on(tx.send(TtsEvent::Done(result)));
        });
    if let Err(e) = spawned {
        let _ = smol::block_on(tx.send(TtsEvent::Done(Err(anyhow!("无法启动合成线程：{e}")))));
    }
}

/// 文字里有没有汉字。
fn has_cjk(text: &str) -> bool {
    text.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c))
}

impl TtsPage {
    /// `window` 用来创建文字输入框。
    pub fn new(window: &mut Window, settings: Entity<AppSettings>, cx: &mut Context<Self>) -> Self {
        let text = cx
            .new(|cx| TextareaState::new(window, cx).placeholder("输入要朗读的文字，中英文都可以"));
        let speed = cx.new(|_| {
            SliderState::new()
                .min(0.5)
                .max(2.0)
                .step(0.1)
                .default_value(1.0)
        });
        let page = Self {
            settings,
            params: app_meta()
                .map(|meta| meta.params.defaults())
                .unwrap_or_default(),
            text,
            speed,
            active: None,
            progress: None,
            result: None,
            playing: None,
            drag_over: None,
            pending_text: None,
            hint: None,
            hub_version: modelhub::version(),
            engine_ok: audio::engine_available(),
            cancel_requested: false,
        };
        cx.subscribe(
            &page.speed,
            |this: &mut Self, _emitter, event: &SliderEvent, cx| {
                let value = match event {
                    SliderEvent::Change(v) | SliderEvent::Release(v) => *v,
                };
                if let SliderValue::Single(v) = value {
                    this.params.insert("speed".into(), Value::from(v));
                    cx.notify();
                }
            },
        )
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

    fn tick(&mut self, cx: &mut Context<Self>) {
        let mut changed = false;
        let version = modelhub::version();
        if version != self.hub_version {
            self.hub_version = version;
            changed = true;
        }
        let engine_ok = audio::engine_available();
        if engine_ok != self.engine_ok {
            self.engine_ok = engine_ok;
            changed = true;
        }
        // 放完了就把句柄收掉
        if self
            .playing
            .as_ref()
            .is_some_and(|playback| !playback.is_playing())
        {
            self.playing = None;
            changed = true;
        }
        // 播放进度要跟着动
        if self.playing.is_some() {
            changed = true;
        }
        if self
            .drag_over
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

    fn show_hint(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        self.hint = Some((message.into(), Instant::now()));
        cx.notify();
    }

    /// 引擎和模型都在，才能合成。
    fn ready(&self) -> bool {
        self.engine_ok
            && apps::tts::TTS_PACKS
                .iter()
                .all(|id| modelhub::status(id).is_ready())
    }

    fn options(&self) -> SynthesizeOptions {
        apps::tts::options_from(&self.params)
    }

    /// `preview` 为真时只朗读一句话，让人听听当前音色。
    fn start_synthesis(&mut self, preview: bool, cx: &mut Context<Self>) {
        if self.active.is_some() {
            return;
        }
        let opts = self.options();
        let mut text = if preview {
            PREVIEW_TEXT.to_string()
        } else {
            self.text.read(cx).value().to_string()
        };
        if text.trim().is_empty() {
            self.show_hint("请先输入要朗读的文字", cx);
            return;
        }
        if text.chars().count() > MAX_TEXT_CHARS {
            let truncated: String = text.chars().take(MAX_TEXT_CHARS).collect();
            text = truncated;
            self.show_hint(format!("文字较长，只合成前 {MAX_TEXT_CHARS} 字"), cx);
        }
        let english_voice = audio::voices()
            .iter()
            .find(|voice| voice.sid == opts.sid)
            .is_some_and(|voice| voice.language == "英语");
        if english_voice && has_cjk(&text) {
            self.show_hint("英语音色读不了中文，请换一个中文音色", cx);
            return;
        }
        if !self.ready() {
            self.show_hint("音频引擎或模型还没准备好", cx);
            return;
        }
        self.stop_playing();

        let cancel = audio::cancel_token();
        let (tx, rx) = smol::channel::bounded::<TtsEvent>(8);
        spawn_job(text.clone(), opts.clone(), Arc::clone(&cancel), tx);
        self.active = Some(Active {
            cancel,
            preview,
            voice: opts.sid,
            speed: opts.speed,
            text,
        });
        self.progress = Some((0.0, "正在加载合成模型…".into()));
        cx.spawn(async move |this, cx| {
            while let Ok(event) = rx.recv().await {
                let finished = matches!(event, TtsEvent::Done(_));
                if this
                    .update(cx, |this, cx| this.on_event(event, cx))
                    .is_err()
                    || finished
                {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    fn on_event(&mut self, event: TtsEvent, cx: &mut Context<Self>) {
        match event {
            TtsEvent::Progress(fraction, message) => self.progress = Some((fraction, message)),
            TtsEvent::Done(result) => {
                let active = self.active.take();
                self.progress = None;
                self.cancel_requested = false;
                match result {
                    Ok((pcm, elapsed)) => {
                        let pcm = Arc::new(pcm);
                        match active {
                            // 试听音色：只播放，不动结果区
                            Some(active) if active.preview => {
                                self.show_hint("正在播放试听", cx);
                                self.start_playback(pcm, cx);
                            }
                            Some(active) => {
                                self.result = Some(SynthResult {
                                    peaks: Arc::new(pcm.waveform(WAVE_BUCKETS)),
                                    pcm: Arc::clone(&pcm),
                                    elapsed,
                                    voice: active.voice,
                                    speed: active.speed,
                                    text: active.text,
                                });
                                self.start_playback(pcm, cx);
                            }
                            None => {}
                        }
                    }
                    // 用户取消不算失败。
                    Err(e) if audio::is_cancelled(&e) => {}
                    Err(e) => self.show_hint(format!("合成失败：{e}"), cx),
                }
            }
        }
        cx.notify();
    }

    /// 取消当前这次合成。模型正在加载时取消要等加载完才生效，这期间按钮显示「正在取消」。
    fn cancel_active(&mut self, cx: &mut Context<Self>) {
        if let Some(active) = &self.active {
            active.cancel.store(true, Ordering::SeqCst);
            self.cancel_requested = true;
        }
        cx.notify();
    }

    // ── 播放 ───────────────────────────────────────────────────────────────

    fn start_playback(&mut self, pcm: Arc<Pcm>, cx: &mut Context<Self>) {
        let task =
            cx.background_spawn(async move { audio::play(&pcm, None::<Box<dyn FnOnce() + Send>>) });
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

    fn stop_playing(&mut self) {
        if let Some(playback) = self.playing.take() {
            playback.stop();
        }
    }

    fn toggle_play(&mut self, cx: &mut Context<Self>) {
        if self.playing.is_some() {
            self.stop_playing();
            cx.notify();
            return;
        }
        let Some(pcm) = self.result.as_ref().map(|result| Arc::clone(&result.pcm)) else {
            return;
        };
        self.start_playback(pcm, cx);
    }

    // ── 保存 ───────────────────────────────────────────────────────────────

    /// 把合成的语音另存为 WAV。写文件放到后台线程。
    fn save_wav(&self, cx: &mut Context<Self>) {
        let Some(result) = &self.result else {
            return;
        };
        let pcm = (*result.pcm).clone();
        let dir = self.settings.read(cx).output_dir();
        let stem: String = result
            .text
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
        let name = format!("{}.wav", stem.trim_end());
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

    // ── 输入 ───────────────────────────────────────────────────────────────

    /// 收到一组文件：取第一个文本文件载入文字框，其余的提示一句。
    fn receive_files(&mut self, files: Vec<PathBuf>, cx: &mut Context<Self>) {
        let is_text = |path: &PathBuf| {
            matches!(
                path.extension()
                    .and_then(|ext| ext.to_str())
                    .map(|ext| ext.to_ascii_lowercase())
                    .as_deref(),
                Some("txt" | "md")
            )
        };
        let (texts, others): (Vec<PathBuf>, Vec<PathBuf>) =
            files.into_iter().partition(|p| is_text(p));
        if !others.is_empty() {
            self.show_hint("这里只接受文本文件（.txt / .md）", cx);
        }
        if let Some(path) = texts.into_iter().next() {
            self.open_text_file(path, cx);
        }
    }

    /// 把一个文本文件（.txt / .md）的内容放进文字框。
    pub(crate) fn open_text_file(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let loaded = std::fs::metadata(&path)
            .map_err(|e| anyhow!("无法读取 {}: {e}", path.display()))
            .and_then(|meta| {
                if meta.len() > 4 * 1024 * 1024 {
                    Err(anyhow!("文件太大，不支持载入"))
                } else {
                    Ok(())
                }
            })
            .and_then(|_| {
                std::fs::read_to_string(&path)
                    .map_err(|e| anyhow!("无法读取 {}: {e}", path.display()))
            });
        match loaded {
            Ok(text) => self.load_text(text, cx),
            Err(e) => self.show_hint(e.to_string(), cx),
        }
    }

    /// 把一段文字放进文字框。给输入框改值需要窗口，这里先记下来，下一次渲染时写入。
    pub(crate) fn load_text(&mut self, text: String, cx: &mut Context<Self>) {
        let text: String = text.chars().take(MAX_TEXT_CHARS).collect();
        self.pending_text = Some(text);
        self.show_hint("已载入文本", cx);
    }

    // ── 渲染 ────────────────────────────────────────────────────────────────

    /// 页头右侧：引擎和模型包的状态。
    fn render_packs(&self, cx: &mut Context<Self>) -> AnyElement {
        status_chips(self.engine_ok, apps::tts::TTS_PACKS, cx)
    }

    fn render_left(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let default_voice = audio::tts::DEFAULT_VOICE.to_string();
        let voice_row = select_control::<TtsPage>(
            "tts",
            "voice",
            "音色",
            &apps::tts::voice_options(),
            apps::param_str(&self.params, "voice", &default_voice),
            cx,
        );
        let speed_value = match self.speed.read(cx).value() {
            SliderValue::Single(v) => v,
            SliderValue::Range(a, _) => a,
        };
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
        let previewing = self.active.as_ref().is_some_and(|active| active.preview);
        v_flex()
            .w(px(LEFT_WIDTH))
            .flex_none()
            .h_full()
            .gap_3()
            .child(
                card(cx)
                    .w_full()
                    .flex_none()
                    .gap_3()
                    .p_3()
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.foreground)
                            .child("朗读设置"),
                    )
                    .child(voice_row)
                    .child(speed_row)
                    .child(
                        Button::new("tts-preview")
                            .outline()
                            .compact()
                            .w_full()
                            .icon(IconName::Play)
                            .label(if previewing {
                                "正在试听…"
                            } else {
                                "试听音色"
                            })
                            .disabled(self.active.is_some())
                            .on_click(cx.listener(|this, _ev: &ClickEvent, _w, cx| {
                                this.start_synthesis(true, cx)
                            })),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("下拉里是每个类别里靠前的几个音色；英语音色只能读英文。"),
                    ),
            )
            .into_any_element()
    }

    fn render_right(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let drag_over = self
            .drag_over
            .is_some_and(|at| at.elapsed() < DRAG_AFTERGLOW);
        let char_count = self.text.read(cx).value().chars().count();
        let synthesizing = self.active.as_ref().is_some_and(|active| !active.preview);
        let hint = self
            .hint
            .as_ref()
            .filter(|(_, at)| at.elapsed() < HINT_WINDOW)
            .map(|(message, _)| message.clone());

        // 文字卡片。试听音色时这个按钮用来取消试听。
        let previewing = self.active.as_ref().is_some_and(|active| active.preview);
        let main_button = if self.cancel_requested {
            Button::new("tts-cancel")
                .outline()
                .compact()
                .icon(IconName::LoaderCircle)
                .label("正在取消…")
                .disabled(true)
        } else if previewing {
            Button::new("tts-cancel")
                .outline()
                .compact()
                .icon(IconName::X)
                .label("取消试听")
        } else if synthesizing {
            Button::new("tts-cancel")
                .danger()
                .compact()
                .icon(IconName::X)
                .label("取消合成")
        } else {
            Button::new("tts-start")
                .primary()
                .compact()
                .icon(IconName::AudioLines)
                .label("开始合成")
        };
        let main_button =
            main_button.on_click(cx.listener(move |this, _ev: &ClickEvent, _w, cx| {
                if this.active.is_some() {
                    this.cancel_active(cx);
                } else {
                    this.start_synthesis(false, cx);
                }
            }));
        let text_card = v_flex()
            .w_full()
            .flex_1()
            .min_h_0()
            .rounded_lg()
            .border_1()
            .border_color(if drag_over {
                theme.primary
            } else {
                theme.border
            })
            .bg(theme.group_box)
            .child(
                h_flex()
                    .w_full()
                    .flex_none()
                    .justify_between()
                    .px_3()
                    .py_2()
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.foreground)
                            .child("要朗读的文字"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("{char_count} / {MAX_TEXT_CHARS} 字")),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .child(Textarea::new(&self.text).size_full()),
            )
            .child(divider(&theme))
            .child(
                h_flex()
                    .w_full()
                    .flex_none()
                    .gap_3()
                    .px_3()
                    .py_2()
                    .child(div().flex_1().child(main_button))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("也可以把 .txt / .md 文件拖到这里"),
                    ),
            );

        // 结果卡片
        let playing = self.playing.is_some();
        let result_buttons = h_flex().gap_1().children(self.result.as_ref().map(|_| {
            h_flex()
                .gap_1()
                .child(
                    Button::new("tts-play")
                        .ghost()
                        .compact()
                        .icon(if playing {
                            IconName::Square
                        } else {
                            IconName::Play
                        })
                        .label(if playing { "停止" } else { "播放" })
                        .on_click(
                            cx.listener(|this, _ev: &ClickEvent, _w, cx| this.toggle_play(cx)),
                        ),
                )
                .child(
                    Button::new("tts-save")
                        .ghost()
                        .compact()
                        .icon(IconName::Save)
                        .label("保存 WAV")
                        .on_click(cx.listener(|this, _ev: &ClickEvent, _w, cx| this.save_wav(cx))),
                )
        }));
        let info = self
            .result
            .as_ref()
            .map(|result| format!("时长 {}", format_duration(result.pcm.duration())));
        let result_header = h_flex()
            .w_full()
            .justify_between()
            .gap_2()
            .px_3()
            .py_2()
            .child(
                v_flex()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.foreground)
                            .child("合成结果"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .truncate()
                            .child(info.unwrap_or_else(|| "还没有合成过".to_string())),
                    ),
            )
            .child(result_buttons);

        // 试听音色时结果区不显示进度（那是另一件事）
        let progress = self.progress.as_ref().filter(|_| !previewing);
        let result_body: AnyElement = match (&self.result, progress) {
            (Some(result), _) => {
                let played = self.playing.as_ref().map(|playback| {
                    let duration = playback.duration();
                    if duration > 0.0 {
                        (playback.position() / duration) as f32
                    } else {
                        0.0
                    }
                });
                v_flex()
                    .w_full()
                    .gap_2()
                    .p_3()
                    .child(waveform(Arc::clone(&result.peaks), played, cx))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!(
                                "{} · 语速 {:.1}× · 合成 {:.1} 秒",
                                voice_label(result.voice),
                                result.speed,
                                result.elapsed.as_secs_f64()
                            )),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .truncate()
                            .child(result.text.clone()),
                    )
                    .into_any_element()
            }
            (None, Some((fraction, message))) => {
                let bar = Progress::new("tts-progress").value(if *fraction <= 0.0 {
                    0.03
                } else {
                    *fraction
                });
                v_flex()
                    .w_full()
                    .items_center()
                    .gap_2()
                    .p_3()
                    .child(div().w(px(260.)).child(bar))
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(message.clone()),
                    )
                    .into_any_element()
            }
            (None, None) => h_flex()
                .w_full()
                .gap_2()
                .px_3()
                .py_3()
                .child(
                    Icon::new(IconName::Volume2)
                        .size_4()
                        .flex_none()
                        .text_color(theme.muted_foreground),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("输入文字后点「开始合成」，合成完会自动播放，也可以保存成 WAV"),
                )
                .into_any_element(),
        };
        let result_footer =
            h_flex().w_full().justify_end().px_3().py_1p5().children(
                hint.map(|message| div().text_xs().text_color(theme.success).child(message)),
            );
        let result_card = v_flex()
            .w_full()
            .flex_none()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .bg(theme.group_box)
            .child(div().flex_none().child(result_header))
            .child(divider(&theme))
            .child(result_body)
            .child(divider(&theme))
            .child(div().flex_none().child(result_footer));

        let column = v_flex()
            .id("tts-drop")
            .flex_1()
            .min_w_0()
            .h_full()
            .gap_3()
            .when(drag_over, |this| this.bg(theme.drop_target))
            .rounded_lg()
            .children(engine_banner("tts", cx))
            .children(packs_banner("tts", apps::tts::TTS_PACKS, cx))
            .child(text_card)
            .child(result_card);
        track_file_drops::<TtsPage>(column, cx).into_any_element()
    }
}

impl ParamPick for TtsPage {
    fn pick_param(&mut self, key: &str, value: String, _cx: &mut Context<Self>) {
        self.params.insert(key.to_string(), Value::String(value));
    }
}

impl FileDrop for TtsPage {
    fn files_dropped(&mut self, files: Vec<PathBuf>, cx: &mut Context<Self>) {
        self.drag_over = None;
        self.receive_files(files, cx);
    }

    fn drag_over(&mut self, cx: &mut Context<Self>) {
        self.drag_over = Some(Instant::now());
        cx.notify();
    }
}

impl Render for TtsPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let meta = app_meta();
        if let Some(text) = self.pending_text.take() {
            self.text
                .update(cx, |state, cx| state.set_value(text, window, cx));
        }
        let header = page_header(
            meta.map(|meta| meta.name).unwrap_or("语音合成"),
            meta.map(|meta| meta.description).unwrap_or("把文字读出来"),
            self.render_packs(cx),
            cx,
        );
        let left = self.render_left(cx);
        let right = self.render_right(cx);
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
