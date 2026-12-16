//! 实时字幕页：麦克风 → 流式识别 → 滚动显示的字幕，可以导出 TXT / SRT。
//!
//! 识别跑在这页自己的线程上（录音、重采样、送给音频引擎），界面线程只收事件；
//! 停止靠一个共享的标志位，线程收尾时把最后半句也交回来。

use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use apps::caption::{self, CaptionLine};
use audio::{ChunkResampler, LiveRecognizer, Pcm, Recorder, STREAM_SAMPLE_RATE};
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::theme::ActiveTheme;
use gpui_kit::component::{Disableable as _, Icon};
use gpui_kit::{prelude::FluentBuilder as _, *};
use smol::Timer;

use crate::app::{h_flex, v_flex};
use crate::logging::tlog;
use crate::settings::AppSettings;
use crate::workbench::{
    card, divider, engine_banner, format_duration, level_meter, page_header, packs_banner,
    save_text, section_title, status_chips, HINT_WINDOW,
};

/// 这个页面在应用注册表里的 id。
pub const CAPTION_APP_ID: &str = "live-caption";

/// 依赖的模型包。
const PACKS: &[&str] = &[audio::STREAM_PACK, "vad-silero"];

/// 轮询间隔：识别结果、电平、计时。
const TICK: Duration = Duration::from_millis(60);
/// 每攒够这么多声音（约 0.2 秒）送去引擎一次。
const PUSH_SAMPLES: usize = STREAM_SAMPLE_RATE as usize / 5;
/// 每次送过去的块再按这个大小切开（约 0.16 秒）：断句用的语音检测按块判断，
/// 块太大时不准。模型加载期间攒下的声音也是这样一块一块补送。
const BLOCK_SAMPLES: usize = STREAM_SAMPLE_RATE as usize * 16 / 100;
/// 左栏（控制）的宽度。
const LEFT_WIDTH: f32 = 272.;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Session {
    Idle,
    /// 正在打开麦克风。
    OpeningMic,
    /// 麦克风已经开了，正在加载识别模型。
    LoadingModel,
    Listening,
    /// 已经让线程收尾，等它结束。
    Stopping,
}

enum CaptionEvent {
    ModelReady,
    Partial(String),
    Line(CaptionLine),
    Level(f32),
    Failed(String),
    Ended,
}

/// 把引擎的一次推送拆成界面事件。
fn forward(tx: &Sender<CaptionEvent>, event: audio::LiveEvent) {
    if let Some(text) = event.final_text {
        let _ = tx.send(CaptionEvent::Line(CaptionLine {
            start: event.start,
            end: event.end,
            text,
        }));
    } else {
        let _ = tx.send(CaptionEvent::Partial(event.partial));
    }
}

/// 识别线程：打开流式识别 → 攒够一小块声音就送过去 → 收到停止信号后收尾。
/// 线程崩了也当成一条失败的消息交回去。
fn session_thread(source: Source, stop: Arc<AtomicBool>, tx: Sender<CaptionEvent>, threads: i32) {
    let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| -> Result<()> {
        let live = LiveRecognizer::open(threads)?;
        let _ = tx.send(CaptionEvent::ModelReady);
        let mut resampler = ChunkResampler::new(source.sample_rate(), STREAM_SAMPLE_RATE);
        let mut cursor = 0usize;
        let mut pending = Vec::<f32>::new();
        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(TICK);
            pending.extend(resampler.push(&source.take_since(&mut cursor)));
            let _ = tx.send(CaptionEvent::Level(source.level()));
            if pending.len() >= PUSH_SAMPLES {
                let chunk = std::mem::take(&mut pending);
                for block in chunk.chunks(BLOCK_SAMPLES) {
                    forward(&tx, live.push(block)?);
                }
            }
        }
        // 停止：把剩下的声音送完，再让引擎把最后半句交出来
        pending.extend(resampler.flush());
        for block in pending.chunks(BLOCK_SAMPLES) {
            forward(&tx, live.push(block)?);
        }
        forward(&tx, live.close()?);
        Ok(())
    }));
    match outcome {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            let _ = tx.send(CaptionEvent::Failed(e.to_string()));
        }
        Err(payload) => {
            let _ = tx.send(CaptionEvent::Failed(format!(
                "识别线程崩溃：{}",
                infer::panic_text(payload.as_ref())
            )));
        }
    }
    let _ = tx.send(CaptionEvent::Ended);
}

/// 声音的来源：麦克风，或者（调试用）按实时速度回放的音频文件。
/// 两者对识别线程来说接口一样：报采样率、报电平、交出新收到的声音。
enum Source {
    Microphone(Recorder),
    File { pcm: Pcm, started: Instant },
}

impl Source {
    fn sample_rate(&self) -> u32 {
        match self {
            Self::Microphone(recorder) => recorder.sample_rate(),
            Self::File { pcm, .. } => pcm.sample_rate,
        }
    }

    fn level(&self) -> f32 {
        match self {
            Self::Microphone(recorder) => recorder.level(),
            Self::File { pcm, started, .. } => {
                // 回放到目前为止、最近 50 毫秒的电平
                let now = played(pcm, *started);
                let from = now.saturating_sub(pcm.sample_rate as usize / 20).min(pcm.samples.len());
                rms(&pcm.samples[from..now.min(pcm.samples.len())])
            }
        }
    }

    fn take_since(&self, cursor: &mut usize) -> Vec<f32> {
        match self {
            Self::Microphone(recorder) => recorder.take_since(cursor),
            Self::File { pcm, started, .. } => {
                let to = played(pcm, *started).min(pcm.samples.len());
                let fresh = pcm.samples[(*cursor).min(to)..to].to_vec();
                *cursor = to;
                fresh
            }
        }
    }
}

/// 回放进行到第几个采样。
fn played(pcm: &Pcm, started: Instant) -> usize {
    (started.elapsed().as_secs_f64() * f64::from(pcm.sample_rate)) as usize
}

/// 均方根，给电平条用。
fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt()
}

pub struct LiveCaptionPage {
    settings: Entity<AppSettings>,
    session: Session,
    /// 识别线程的事件；没有线程在跑的时候是 `None`。
    events: Option<Receiver<CaptionEvent>>,
    /// 让识别线程停下来的标志位。
    stop: Arc<AtomicBool>,
    started: Option<Instant>,
    level: f32,
    lines: Vec<CaptionLine>,
    /// 当前这句说到目前为止的字。
    partial: String,
    scroll: ScrollHandle,
    follow_tail: bool,
    hint: Option<(String, Instant)>,
    error: Option<String>,
}

impl LiveCaptionPage {
    pub fn new(settings: Entity<AppSettings>, cx: &mut Context<Self>) -> Self {
        let page = Self {
            settings,
            session: Session::Idle,
            events: None,
            stop: Arc::new(AtomicBool::new(false)),
            started: None,
            level: 0.0,
            lines: Vec::new(),
            partial: String::new(),
            scroll: ScrollHandle::new(),
            follow_tail: false,
            hint: None,
            error: None,
        };
        cx.spawn(async move |this, cx| loop {
            Timer::after(TICK).await;
            if this.update(cx, |this, cx| this.tick(cx)).is_err() {
                break;
            }
        })
        .detach();
        page
    }

    /// 引擎和模型都在，才能开始。
    fn ready(&self) -> bool {
        audio::engine_available()
            && PACKS.iter().all(|id| modelhub::status(id).is_ready())
    }

    fn tick(&mut self, cx: &mut Context<Self>) {
        let mut changed = false;
        while let Some(events) = &self.events {
            match events.try_recv() {
                Ok(event) => {
                    self.on_event(event);
                    changed = true;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.events = None;
                    break;
                }
            }
        }
        // 计时要一直走
        if self.session != Session::Idle {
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

    fn on_event(&mut self, event: CaptionEvent) {
        match event {
            CaptionEvent::ModelReady => self.session = Session::Listening,
            CaptionEvent::Partial(text) => self.partial = text,
            CaptionEvent::Line(line) => {
                tlog(&format!(
                    "live: [{:.2}s - {:.2}s] {}",
                    line.start, line.end, line.text
                ));
                self.lines.push(line);
                self.partial.clear();
                self.follow_tail = true;
            }
            CaptionEvent::Level(level) => self.level = level,
            CaptionEvent::Failed(message) => {
                self.error = Some(message);
                self.stop.store(true, Ordering::Relaxed);
            }
            CaptionEvent::Ended => {
                self.session = Session::Idle;
                self.started = None;
                self.level = 0.0;
                self.partial.clear();
            }
        }
    }

    fn toggle(&mut self, cx: &mut Context<Self>) {
        match self.session {
            Session::Idle => self.start(cx),
            Session::Listening => self.stop(),
            _ => {}
        }
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        if !self.ready() {
            return;
        }
        self.error = None;
        self.session = Session::OpeningMic;
        // 调试用：`MIAOCR_LIVE_WAV` 指向一个音频文件时不动麦克风，把它按实时速度回放给识别线程
        let wav = std::env::var_os("MIAOCR_LIVE_WAV").map(PathBuf::from);
        let task = cx.background_spawn(async move {
            match wav {
                Some(path) => {
                    let pcm = audio::decode::decode_file(&path, &audio::cancel_token())?;
                    Ok(Source::File {
                        pcm,
                        started: Instant::now(),
                    })
                }
                None => Recorder::start(None).map(Source::Microphone),
            }
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |page, cx| page.recorder_ready(result, cx));
        })
        .detach();
        cx.notify();
    }

    fn recorder_ready(&mut self, result: Result<Source>, cx: &mut Context<Self>) {
        match result {
            Ok(source) => {
                let (tx, events) = mpsc::channel();
                self.events = Some(events);
                self.stop = Arc::new(AtomicBool::new(false));
                self.session = Session::LoadingModel;
                self.started = Some(Instant::now());
                let threads = audio::asr::default_threads();
                let spawned = std::thread::Builder::new()
                    .name("app-live-caption".into())
                    .spawn({
                        let stop = Arc::clone(&self.stop);
                        move || session_thread(source, stop, tx, threads)
                    });
                if let Err(e) = spawned {
                    self.events = None;
                    self.session = Session::Idle;
                    self.started = None;
                    self.error = Some(format!("无法启动识别线程：{e}"));
                }
            }
            Err(e) => {
                self.session = Session::Idle;
                self.error = Some(format!("无法打开麦克风：{e}"));
            }
        }
        cx.notify();
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.session = Session::Stopping;
    }

    fn elapsed(&self) -> f64 {
        self.started
            .map(|at| at.elapsed().as_secs_f64())
            .unwrap_or(0.0)
    }

    fn clear(&mut self, cx: &mut Context<Self>) {
        self.lines.clear();
        self.partial.clear();
        cx.notify();
    }

    fn copy(&mut self, cx: &mut Context<Self>) {
        let text: String = self
            .lines
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        if text.is_empty() {
            self.show_hint("还没有识别到文字", cx);
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.show_hint(format!("已复制 {} 句", self.lines.len()), cx);
    }

    /// `ext` 是 `txt` 或 `srt`。
    fn export(&mut self, ext: &str, cx: &mut App) {
        if self.lines.is_empty() {
            return;
        }
        let text = if ext == "srt" {
            caption::srt(&self.lines)
        } else {
            caption::timestamped_text(&self.lines)
        };
        save_text(&self.settings, text, &format!("实时字幕.{ext}"), cx);
    }

    fn show_hint(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        self.hint = Some((message.into(), Instant::now()));
        cx.notify();
    }

    fn total_chars(&self) -> usize {
        self.lines.iter().map(|line| line.text.chars().count()).sum()
    }

    // ── 渲染 ────────────────────────────────────────────────────────────────

    /// 页头右侧：引擎和模型都就绪时只放一个标签，省得把说明文字挤成两行。
    fn render_header_right(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.ready() {
            return Tag::success().child("模型已就绪").into_any_element();
        }
        status_chips(audio::engine_available(), PACKS, cx)
    }

    fn render_left(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let busy = self.session != Session::Idle;
        let status = match self.session {
            Session::Idle => None,
            Session::OpeningMic => Some(("正在打开麦克风…", false)),
            Session::LoadingModel => Some(("正在加载识别模型…", true)),
            Session::Listening => Some(("正在聆听", true)),
            Session::Stopping => Some(("正在结束…", true)),
        };
        let toggle = (if self.session == Session::Listening {
            Button::new("live-toggle")
                .danger()
                .compact()
                .icon(IconName::Square)
                .label("停止")
        } else {
            Button::new("live-toggle")
                .primary()
                .compact()
                .icon(IconName::Mic)
                .label("开始聆听")
        })
        .disabled(busy && self.session != Session::Listening)
        .on_click(cx.listener(|this, _ev: &ClickEvent, _w, cx| this.toggle(cx)));

        let strip = status.map(|(title, live)| {
            let elapsed = if live { format!(" · {}", format_duration(self.elapsed())) } else { String::new() };
            v_flex()
                .w_full()
                .gap_1p5()
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            div()
                                .size(px(8.))
                                .flex_none()
                                .rounded_full()
                                .bg(if live { theme.danger } else { theme.muted_foreground }),
                        )
                        .child(div().text_sm().text_color(theme.foreground).child(title.to_string()))
                        .child(div().text_xs().text_color(theme.muted_foreground).child(elapsed))
                        .child(div().flex_1())
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("再点一次结束"),
                        ),
                )
                .child(level_meter(self.level, cx))
                .into_any_element()
        });

        let actions = h_flex().flex_wrap().gap_2()
            .child(
                Button::new("live-copy")
                    .outline()
                    .compact()
                    .icon(IconName::Copy)
                    .label("复制")
                    .disabled(self.lines.is_empty())
                    .on_click(cx.listener(|this, _ev: &ClickEvent, _w, cx| this.copy(cx))),
            )
            .child(
                Button::new("live-export-txt")
                    .outline()
                    .compact()
                    .icon(IconName::FileText)
                    .label("导出 TXT")
                    .disabled(self.lines.is_empty())
                    .on_click(cx.listener(|this, _ev: &ClickEvent, _w, cx| this.export("txt", cx))),
            )
            .child(
                Button::new("live-export-srt")
                    .outline()
                    .compact()
                    .icon(IconName::Download)
                    .label("导出 SRT")
                    .disabled(self.lines.is_empty())
                    .on_click(cx.listener(|this, _ev: &ClickEvent, _w, cx| this.export("srt", cx))),
            )
            .child(
                Button::new("live-clear")
                    .ghost()
                    .compact()
                    .icon(IconName::Trash)
                    .tooltip("清空字幕")
                    .disabled(self.lines.is_empty())
                    .on_click(cx.listener(|this, _ev: &ClickEvent, _w, cx| this.clear(cx))),
            );

        let error = self.error.as_ref().map(|message| {
            h_flex()
                .items_start()
                .gap_2()
                .child(Icon::new(IconName::TriangleAlert).size_4().flex_none().text_color(theme.danger))
                .child(div().flex_1().min_w_0().text_sm().text_color(theme.danger).child(message.clone()))
                .into_any_element()
        });

        let counts = format!(
            "{} 句 · {} 字",
            self.lines.len(),
            self.total_chars()
        );
        v_flex()
            .w(px(LEFT_WIDTH))
            .flex_none()
            .h_full()
            .child(
                card(cx)
                    .w_full()
                    .gap_3()
                    .p_3()
                    .child(toggle)
                    .children(strip)
                    .children(error)
                    .child(divider(&theme))
                    .child(section_title("字幕", cx))
                    .child(actions)
                    .child(divider(&theme))
                    .child(
                        v_flex()
                            .gap_1()
                            .child(div().text_xs().text_color(theme.muted_foreground).child(
                                "停顿约 0.8 秒自动断句。只支持中文和英文，不带标点。",
                            ))
                            .child(div().text_xs().text_color(theme.muted_foreground).child(counts)),
                    ),
            )
            .into_any_element()
    }

    fn render_line(&self, line: &CaptionLine, cx: &App) -> AnyElement {
        let theme = cx.theme();
        h_flex()
            .w_full()
            .items_start()
            .gap_3()
            .child(
                div()
                    .flex_none()
                    .w(px(44.))
                    .pt_1p5()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(audio::asr::format_clock(line.start)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_lg()
                    .text_color(theme.foreground)
                    .child(line.text.clone()),
            )
            .into_any_element()
    }

    fn render_partial(&self, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let speaking = self.session == Session::Listening;
        h_flex()
            .w_full()
            .items_start()
            .gap_3()
            .child(
                div()
                    .flex_none()
                    .w(px(44.))
                    .pt_1p5()
                    .text_xs()
                    .text_color(theme.muted_foreground.opacity(0.6))
                    .child(""),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .flex_wrap()
                    .gap_0p5()
                    .text_lg()
                    .text_color(theme.muted_foreground)
                    .child(self.partial.clone())
                    .when(speaking, |this| {
                        this.child(
                            div()
                                .w(px(2.))
                                .h(px(20.))
                                .mt_1()
                                .rounded_full()
                                .bg(theme.primary),
                        )
                    }),
            )
            .into_any_element()
    }

    fn render_captions(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let empty = self.lines.is_empty() && self.partial.is_empty();
        let mut list = v_flex().w_full().min_h_full().gap_2().p_3();
        if empty {
            let title = match self.session {
                Session::Idle => "点「开始聆听」，对着麦克风说话",
                Session::OpeningMic => "正在打开麦克风…",
                Session::LoadingModel => "正在加载识别模型…",
                Session::Listening => "在听了，说话试试",
                Session::Stopping => "正在结束…",
            };
            list = list.child(
                v_flex()
                    .w_full()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .py_10()
                    .child(
                        Icon::new(IconName::Captions)
                            .size_8()
                            .text_color(theme.muted_foreground),
                    )
                    .child(div().text_sm().text_color(theme.muted_foreground).child(title))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("字幕会一句一句出现在这里，停顿一下就换行"),
                    ),
            );
        } else {
            for line in &self.lines {
                list = list.child(self.render_line(line, cx));
            }
            if !self.partial.is_empty() || self.session == Session::Listening {
                list = list.child(self.render_partial(cx));
            }
        }

        // 新的一句到了就滚到最底下
        if std::mem::take(&mut self.follow_tail) {
            self.scroll
                .set_offset(point(px(0.), px(f32::NEG_INFINITY)));
        }

        card(cx)
            .flex_1()
            .min_w_0()
            .h_full()
            .min_h_0()
            .child(
                v_flex()
                    .id("live-scroll")
                    .flex_1()
                    .min_h_0()
                    .track_scroll(&self.scroll.clone())
                    .overflow_y_scrollbar()
                    .child(list),
            )
            .into_any_element()
    }
}

impl Render for LiveCaptionPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let header = page_header(
            "实时字幕",
            "对着麦克风说话，中英文实时转成滚动字幕；停顿一下自动断句",
            self.render_header_right(cx),
            cx,
        );
        let left = self.render_left(cx);
        let captions = self.render_captions(cx);
        let hint = self.hint.as_ref().map(|(message, _)| {
            div()
                .flex_none()
                .px_5()
                .pb_3()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(message.clone())
                .into_any_element()
        });
        let mut page = v_flex()
            .size_full()
            .child(div().flex_none().px_5().pt_5().pb_4().child(header));
        // 音频引擎或模型包没就绪时，顶上一条带下载按钮的提示
        let banner = if !audio::engine_available() {
            engine_banner("live", cx)
        } else {
            packs_banner("live", PACKS, cx)
        };
        if let Some(banner) = banner {
            page = page.child(div().flex_none().px_5().pb_3().child(banner));
        }
        page.child(
            h_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .items_stretch()
                .px_5()
                .pb_4()
                .gap_4()
                .child(left)
                .child(captions),
        )
        .children(hint)
    }
}
