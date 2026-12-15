//! 语音识别页：音频文件或麦克风录音 → 带时间戳的文字，可导出 TXT / SRT。
//!
//! 一次只识别一个条目（引擎子进程本来也是串行的，排队没有损失）。解码和识别
//! 跑在每条任务自己的线程上，界面线程只收事件；取消靠 `audio::Cancel`。

use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::anyhow;
use apps::Params;
use audio::{Cancel, Pcm, Recorder, TranscribeOptions, Transcript};
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::empty::{Empty, EmptyDescription, EmptyHeader, EmptyMedia, EmptyTitle};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::theme::ActiveTheme;
use gpui_kit::component::{Disableable as _, Icon};
use gpui_kit::{prelude::FluentBuilder as _, *};
use serde_json::Value;
use smol::Timer;

use crate::app::{h_flex, v_flex};
use crate::logging::tlog;
use crate::settings::AppSettings;
use crate::workbench::{
    card, divider, drop_placeholder, engine_banner, format_duration, level_meter, packs_banner,
    page_header, save_text, segmented, select_control, state_tag, status_chips, track_file_drops,
    waveform, FileDrop, ItemProgress, ParamPick, Segmented, HINT_WINDOW,
};

/// 这个页面在应用注册表里的 id。
pub const ASR_APP_ID: &str = "asr";
/// 左栏（输入与参数）的宽度。
const LEFT_WIDTH: f32 = 312.;
/// 拖放高亮在最后一次拖动事件之后保留这么久。
const DRAG_AFTERGLOW: Duration = Duration::from_millis(400);
/// 轮询间隔：录音电平、播放进度、模型中心变化。
const TICK: Duration = Duration::from_millis(100);
/// 波形的竖条数。
const WAVE_BUCKETS: usize = 160;
/// 短于这个时长的录音直接丢弃。
const MIN_RECORD_SECONDS: f64 = 0.3;

/// 队列里的一段音频。文件条目先排队，轮到它时才解码出 `pcm`。
struct AsrItem {
    id: u64,
    label: String,
    /// 录音来的条目换一个图标。
    recorded: bool,
    path: Option<PathBuf>,
    pcm: Option<Arc<Pcm>>,
    /// 波形缓存，解码出来的时候算一次。
    peaks: Arc<Vec<f32>>,
    state: ItemProgress,
    transcript: Option<Transcript>,
}

/// 一次识别的输入：还没解码的文件，或者已经在内存里的音频。
enum JobSource {
    File { id: u64, path: PathBuf },
    Memory { id: u64, pcm: Arc<Pcm> },
}

enum AsrEvent {
    Decoded(u64, Arc<Pcm>),
    Progress(u64, f32, String),
    Done(u64, Result<(Transcript, Duration), anyhow::Error>),
}

/// 正在识别的那一条。
struct Active {
    id: u64,
    cancel: Cancel,
}

/// 结果区文字的显示方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextView {
    Plain,
    Timestamps,
    Srt,
}

pub struct AsrPage {
    settings: Entity<AppSettings>,
    params: Params,
    items: Vec<AsrItem>,
    selected: Option<u64>,
    active: Option<Active>,
    next_id: u64,
    recordings: u32,
    recorder: Option<Recorder>,
    /// 正在打开或收尾录音设备：这期间按钮置灰。
    recorder_busy: bool,
    record_started: Option<Instant>,
    /// 正在播放原音的条目。
    playing: Option<(u64, audio::Playback)>,
    view: TextView,
    drag_over: Option<Instant>,
    /// 页脚的临时提示与出现时间。
    hint: Option<(String, Instant)>,
    hub_version: u64,
    engine_ok: bool,
    /// 点了取消之后、引擎还没停下来之前。
    cancel_requested: bool,
}

fn app_meta() -> Option<&'static apps::AppMeta> {
    apps::get(ASR_APP_ID).map(|app| app.meta())
}

/// 「语言」下拉的选项，取自应用注册表里的参数定义。
fn language_options() -> Vec<(String, String)> {
    let Some(meta) = app_meta() else {
        return Vec::new();
    };
    meta.params
        .defs
        .iter()
        .find_map(|def| match def {
            apps::ParamDef::Select { key, options, .. } if key == "language" => {
                Some(options.clone())
            }
            _ => None,
        })
        .unwrap_or_default()
}

fn language_name(code: &str) -> String {
    match code {
        "zh" => "中文",
        "en" => "英语",
        "ja" => "日语",
        "ko" => "韩语",
        "yue" => "粤语",
        other => other,
    }
    .to_string()
}

/// 置取消标志，识别线程和引擎子进程会在下一个检查点停下来。
fn request_cancel(cancel: &Cancel) {
    cancel.store(true, std::sync::atomic::Ordering::SeqCst);
}

fn file_label(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// 给保存对话框用的文件名主干：去掉扩展名，换掉文件名里不许出现的字符。
fn file_stem(label: &str) -> String {
    let stem = Path::new(label)
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| label.to_string());
    stem.chars()
        .take(24)
        .map(|c| if "\\/:*?\"<>|".contains(c) { '_' } else { c })
        .collect()
}

/// 识别线程：解码（如果是文件）→ 转写。线程崩了也当成一条失败的结果交回去。
fn spawn_job(
    source: JobSource,
    opts: TranscribeOptions,
    cancel: Cancel,
    tx: smol::channel::Sender<AsrEvent>,
) {
    let id = match &source {
        JobSource::File { id, .. } | JobSource::Memory { id, .. } => *id,
    };
    // 线程里用克隆，原句柄留给「线程没起来」的兜底
    let thread_tx = tx.clone();
    let spawned = std::thread::Builder::new()
        .name("app-asr".into())
        .spawn(move || {
            let tx = thread_tx;
            let started = Instant::now();
            let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| -> anyhow::Result<_> {
                let pcm = match source {
                    JobSource::File { path, .. } => {
                        let pcm = Arc::new(audio::decode::decode_file(&path, &cancel)?);
                        let _ = tx.try_send(AsrEvent::Decoded(id, Arc::clone(&pcm)));
                        pcm
                    }
                    JobSource::Memory { pcm, .. } => pcm,
                };
                let transcript = audio::transcribe(
                    &pcm,
                    &opts,
                    &|fraction, message| {
                        let _ = tx.try_send(AsrEvent::Progress(id, fraction, message.to_string()));
                    },
                    &cancel,
                )?;
                Ok((transcript, started.elapsed()))
            }));
            let result = match outcome {
                Ok(inner) => inner,
                Err(payload) => Err(anyhow!(
                    "识别线程崩溃: {}",
                    infer::panic_text(payload.as_ref())
                )),
            };
            let _ = smol::block_on(tx.send(AsrEvent::Done(id, result)));
        });
    if let Err(e) = spawned {
        let _ = smol::block_on(tx.send(AsrEvent::Done(id, Err(anyhow!("无法启动识别线程：{e}")))));
    }
}

impl AsrPage {
    pub fn new(settings: Entity<AppSettings>, cx: &mut Context<Self>) -> Self {
        let page = Self {
            settings,
            params: app_meta()
                .map(|meta| meta.params.defaults())
                .unwrap_or_default(),
            items: Vec::new(),
            selected: None,
            active: None,
            next_id: 0,
            recordings: 0,
            recorder: None,
            recorder_busy: false,
            record_started: None,
            playing: None,
            view: TextView::Timestamps,
            drag_over: None,
            hint: None,
            hub_version: modelhub::version(),
            engine_ok: audio::engine_available(),
            cancel_requested: false,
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
        // 放完了就把句柄收掉
        if self
            .playing
            .as_ref()
            .is_some_and(|(_, playback)| !playback.is_playing())
        {
            self.playing = None;
            changed = true;
        }
        // 录音电平、计时和播放进度都要跟着动
        if self.recorder.is_some() || self.playing.is_some() {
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

    /// 引擎和模型都在，才能开始识别。
    fn ready(&self) -> bool {
        self.engine_ok
            && apps::asr::ASR_PACKS
                .iter()
                .all(|id| modelhub::status(id).is_ready())
    }

    fn options(&self) -> TranscribeOptions {
        apps::asr::options_from(&self.params)
    }

    fn selected_item(&self) -> Option<&AsrItem> {
        let id = self.selected?;
        self.items.iter().find(|it| it.id == id)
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

    fn push_item(
        &mut self,
        label: String,
        recorded: bool,
        path: Option<PathBuf>,
        pcm: Option<Arc<Pcm>>,
    ) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        let peaks = pcm
            .as_ref()
            .map(|pcm| Arc::new(pcm.waveform(WAVE_BUCKETS)))
            .unwrap_or_default();
        self.items.push(AsrItem {
            id,
            label,
            recorded,
            path,
            pcm,
            peaks,
            state: ItemProgress::Queued,
            transcript: None,
        });
        id
    }

    /// 有排队的条目、当前没有在跑的任务、引擎和模型也齐了，就开始下一条。
    fn pump(&mut self, cx: &mut Context<Self>) {
        if self.active.is_some() || !self.ready() {
            return;
        }
        let Some(index) = self
            .items
            .iter()
            .position(|it| it.state == ItemProgress::Queued)
        else {
            return;
        };
        let item = &self.items[index];
        let source = match (&item.pcm, &item.path) {
            (Some(pcm), _) => Some(JobSource::Memory {
                id: item.id,
                pcm: Arc::clone(pcm),
            }),
            (None, Some(path)) => Some(JobSource::File {
                id: item.id,
                path: path.clone(),
            }),
            (None, None) => None,
        };
        let Some(source) = source else {
            self.items[index].state = ItemProgress::Failed("没有可识别的音频".into());
            return;
        };
        let id = self.items[index].id;
        self.items[index].state = ItemProgress::Running {
            fraction: 0.0,
            message: "准备中…".into(),
        };
        self.items[index].transcript = None;

        let cancel = audio::cancel_token();
        let (tx, rx) = smol::channel::bounded::<AsrEvent>(64);
        spawn_job(source, self.options(), Arc::clone(&cancel), tx);
        self.active = Some(Active { id, cancel });
        cx.spawn(async move |this, cx| {
            while let Ok(event) = rx.recv().await {
                let finished = matches!(event, AsrEvent::Done(..));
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
        tlog(&format!("asr pump: 启动 {id}"));
        cx.notify();
    }

    fn on_event(&mut self, event: AsrEvent, cx: &mut Context<Self>) {
        match event {
            AsrEvent::Decoded(id, pcm) => {
                if let Some(item) = self.items.iter_mut().find(|it| it.id == id) {
                    item.peaks = Arc::new(pcm.waveform(WAVE_BUCKETS));
                    item.pcm = Some(pcm);
                }
            }
            AsrEvent::Progress(id, fraction, message) => {
                if let Some(item) = self.items.iter_mut().find(|it| it.id == id) {
                    item.state = ItemProgress::Running { fraction, message };
                }
            }
            AsrEvent::Done(id, result) => {
                if self.active.as_ref().is_some_and(|active| active.id == id) {
                    self.active = None;
                }
                self.cancel_requested = false;
                if let Some(item) = self.items.iter_mut().find(|it| it.id == id) {
                    match result {
                        Ok((transcript, elapsed)) => {
                            item.transcript = Some(transcript);
                            item.state = ItemProgress::Done(elapsed);
                        }
                        // 用户取消不算失败。
                        Err(e) if audio::is_cancelled(&e) => item.state = ItemProgress::Idle,
                        Err(e) => item.state = ItemProgress::Failed(e.to_string()),
                    }
                }
                self.pump(cx);
            }
        }
        cx.notify();
    }

    // ── 输入 ────────────────────────────────────────────────────────────────

    /// 收到一组文件路径：只留音频，其余的提示一句。
    pub(crate) fn add_paths(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        let (audio_files, others): (Vec<PathBuf>, Vec<PathBuf>) = paths
            .into_iter()
            .partition(|p| crate::images::file_kind(p) == crate::images::FileKind::Audio);
        if !others.is_empty() {
            self.show_hint(format!("{} 个文件不是音频，已跳过", others.len()), cx);
        }
        let mut last = None;
        for path in audio_files {
            let label = self.unique_label(&file_label(&path));
            last = Some(self.push_item(label, false, Some(path), None));
        }
        if let Some(id) = last {
            self.selected = Some(id);
        }
        self.pump(cx);
        cx.notify();
    }

    fn pick_files(&mut self, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("选择音频文件".into()),
        });
        cx.spawn(async move |this, cx| {
            let picked = receiver.await;
            let _ = this.update(cx, |this, cx| {
                if let Ok(Ok(Some(files))) = picked {
                    this.add_paths(files, cx);
                }
            });
        })
        .detach();
    }

    /// 录音按钮：没在录就打开麦克风，正在录就停下来交给识别。
    fn toggle_recording(&mut self, cx: &mut Context<Self>) {
        if self.recorder_busy {
            return;
        }
        let Some(recorder) = self.recorder.take() else {
            // 扬声器放出来的声音会被录进去，录音前先停掉播放。
            self.stop_playing();
            self.recorder_busy = true;
            let task = cx.background_spawn(async move { Recorder::start(None) });
            cx.spawn(async move |this, cx| {
                let result = task.await;
                let _ = this.update(cx, |page, cx| page.recorder_ready(result, cx));
            })
            .detach();
            cx.notify();
            return;
        };
        self.recorder_busy = true;
        self.record_started = None;
        let task = cx.background_spawn(async move { recorder.stop() });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |page, cx| page.recording_stopped(result, cx));
        })
        .detach();
        cx.notify();
    }

    fn recorder_ready(&mut self, result: anyhow::Result<Recorder>, cx: &mut Context<Self>) {
        self.recorder_busy = false;
        match result {
            Ok(recorder) => {
                self.recorder = Some(recorder);
                self.record_started = Some(Instant::now());
            }
            Err(e) => self.show_hint(format!("无法录音：{e}"), cx),
        }
        cx.notify();
    }

    fn recording_stopped(&mut self, result: anyhow::Result<Pcm>, cx: &mut Context<Self>) {
        self.recorder_busy = false;
        self.record_started = None;
        match result {
            Ok(pcm) if pcm.duration() < MIN_RECORD_SECONDS => {
                self.show_hint("录音太短，已丢弃", cx);
            }
            Ok(pcm) => {
                self.recordings += 1;
                let label = self.unique_label(&format!("录音 {}", self.recordings));
                let id = self.push_item(label, true, None, Some(Arc::new(pcm)));
                self.selected = Some(id);
                tlog(&format!("asr: 录音 {id} 结束，进入队列"));
                self.pump(cx);
            }
            Err(e) => self.show_hint(format!("录音失败：{e}"), cx),
        }
        cx.notify();
    }

    fn record_elapsed(&self) -> f64 {
        self.record_started
            .map(|at| at.elapsed().as_secs_f64())
            .unwrap_or(0.0)
    }

    fn remove_item(&mut self, id: u64, cx: &mut Context<Self>) {
        if self.active.as_ref().is_some_and(|active| active.id == id) {
            if let Some(active) = &self.active {
                request_cancel(&active.cancel);
                self.cancel_requested = true;
            }
        }
        if self
            .playing
            .as_ref()
            .is_some_and(|(playing_id, _)| *playing_id == id)
        {
            self.stop_playing();
        }
        self.items.retain(|it| it.id != id);
        if self.selected == Some(id) {
            self.selected = self.items.last().map(|it| it.id);
        }
        cx.notify();
    }

    fn clear_items(&mut self, cx: &mut Context<Self>) {
        if let Some(active) = &self.active {
            request_cancel(&active.cancel);
            self.cancel_requested = true;
        }
        self.stop_playing();
        self.items.clear();
        self.selected = None;
        cx.notify();
    }

    /// 取消当前这一条；排队中的留在队列里。
    /// 取消当前这一条。模型正在加载时取消要等加载完才生效，这期间按钮显示「正在取消」。
    fn cancel_active(&mut self, cx: &mut Context<Self>) {
        if let Some(active) = &self.active {
            request_cancel(&active.cancel);
            self.cancel_requested = true;
        }
        cx.notify();
    }

    /// 把一条重新排队（换了语言或数字规整之后，或者失败重试）。
    fn retry_item(&mut self, id: u64, cx: &mut Context<Self>) {
        if self.active.is_some() {
            return;
        }
        if let Some(item) = self.items.iter_mut().find(|it| it.id == id) {
            item.transcript = None;
            item.state = ItemProgress::Queued;
        }
        self.selected = Some(id);
        self.pump(cx);
        cx.notify();
    }

    // ── 播放原音 ───────────────────────────────────────────────────────────

    fn stop_playing(&mut self) {
        if let Some((_, playback)) = self.playing.take() {
            playback.stop();
        }
    }

    fn toggle_play(&mut self, cx: &mut Context<Self>) {
        if self.playing.is_some() {
            self.stop_playing();
            cx.notify();
            return;
        }
        let Some(item) = self.selected_item() else {
            return;
        };
        let Some(pcm) = item.pcm.as_ref().map(Arc::clone) else {
            return;
        };
        let id = item.id;
        let task =
            cx.background_spawn(async move { audio::play(&pcm, None::<Box<dyn FnOnce() + Send>>) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |page, cx| match result {
                Ok(playback) => {
                    page.playing = Some((id, playback));
                    cx.notify();
                }
                Err(e) => page.show_hint(format!("无法播放：{e}"), cx),
            });
        })
        .detach();
    }

    /// 正在播放的条目的进度（0 到 1）；播放的不是这一条时返回 `None`。
    fn played_fraction(&self, id: Option<u64>) -> Option<f32> {
        let (playing_id, playback) = self.playing.as_ref()?;
        if Some(*playing_id) != id {
            return None;
        }
        let duration = playback.duration();
        Some(if duration > 0.0 {
            (playback.position() / duration) as f32
        } else {
            0.0
        })
    }

    // ── 结果操作 ───────────────────────────────────────────────────────────

    /// 结果区当前显示的文字。
    fn selected_text(&self) -> Option<String> {
        let transcript = self.selected_item()?.transcript.as_ref()?;
        Some(match self.view {
            TextView::Plain => transcript.text.clone(),
            TextView::Timestamps => transcript.timestamped_text(),
            TextView::Srt => transcript.srt(),
        })
    }

    fn copy_text(&mut self, cx: &mut Context<Self>) {
        match self.selected_text() {
            Some(text) if !text.is_empty() => {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                self.show_hint("已复制到剪贴板", cx);
            }
            _ => self.show_hint("没有可复制的内容", cx),
        }
    }

    /// `ext` 是 `txt` 或 `srt`。
    fn save_transcript(&self, ext: &str, cx: &mut App) {
        let Some(item) = self.selected_item() else {
            return;
        };
        let Some(transcript) = item.transcript.as_ref() else {
            return;
        };
        let text = if ext == "srt" {
            transcript.srt()
        } else {
            transcript.timestamped_text()
        };
        let name = format!("{} · 语音识别.{ext}", file_stem(&item.label));
        save_text(&self.settings, text, &name, cx);
    }

    // ── 渲染 ────────────────────────────────────────────────────────────────

    /// 页头右侧：引擎和模型包的状态。
    fn render_packs(&self, cx: &mut Context<Self>) -> AnyElement {
        status_chips(self.engine_ok, apps::asr::ASR_PACKS, cx)
    }

    fn render_left(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let mut column = v_flex().w(px(LEFT_WIDTH)).flex_none().h_full().gap_3();

        // 输入卡片
        let recording = self.recorder.is_some();
        let record_button = (if recording {
            Button::new("asr-record")
                .danger()
                .compact()
                .icon(IconName::Square)
                .label("停止录音")
        } else {
            Button::new("asr-record")
                .primary()
                .compact()
                .icon(IconName::Mic)
                .label("开始录音")
        })
        .disabled(self.recorder_busy)
        .on_click(cx.listener(|this, _ev: &ClickEvent, _w, cx| this.toggle_recording(cx)));
        let actions = h_flex()
            .flex_wrap()
            .gap_2()
            .child(
                Button::new("asr-pick")
                    .outline()
                    .compact()
                    .icon(IconName::FolderOpen)
                    .label("选择文件")
                    .on_click(cx.listener(|this, _ev: &ClickEvent, _w, cx| this.pick_files(cx))),
            )
            .child(record_button)
            .child(div().flex_1())
            .child(
                Button::new("asr-clear")
                    .ghost()
                    .compact()
                    .icon(IconName::Trash)
                    .tooltip("清空列表")
                    .disabled(self.items.is_empty())
                    .on_click(cx.listener(|this, _ev: &ClickEvent, _w, cx| this.clear_items(cx))),
            );

        let record_strip = if self.recorder_busy || recording {
            let level = self
                .recorder
                .as_ref()
                .map(|recorder| recorder.level())
                .unwrap_or(0.0);
            let title = if recording {
                format!("录音中 {}", format_duration(self.record_elapsed()))
            } else {
                "正在打开麦克风…".to_string()
            };
            Some(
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
                                    .bg(theme.danger),
                            )
                            .child(div().text_sm().text_color(theme.foreground).child(title))
                            .child(div().flex_1())
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child("再点一次结束并识别"),
                            ),
                    )
                    .child(level_meter(level, cx))
                    .into_any_element(),
            )
        } else {
            None
        };

        let drag_over = self
            .drag_over
            .is_some_and(|at| at.elapsed() < DRAG_AFTERGLOW);
        let list = if self.items.is_empty() {
            drop_placeholder("把音频文件拖到这里，或点「开始录音」", drag_over, cx)
        } else {
            let mut list = v_flex().w_full().gap_1();
            for item in &self.items {
                list = list.child(self.render_item(item, cx));
            }
            list.into_any_element()
        };
        let body = v_flex()
            .id("asr-drop")
            .w_full()
            .flex_1()
            .min_h_0()
            .gap_2()
            .when(drag_over, |this| this.bg(theme.drop_target))
            .rounded_md()
            .child(list);
        let body = track_file_drops::<AsrPage>(body, cx).overflow_y_scrollbar();
        column = column.child(
            card(cx)
                .w_full()
                .flex_1()
                .min_h_0()
                .gap_3()
                .p_3()
                .child(actions)
                .children(record_strip)
                .child(body),
        );

        // 参数卡片
        let itn = apps::param_bool(&self.params, "itn", true);
        let entity = cx.entity();
        let language = select_control::<AsrPage>(
            "asr",
            "language",
            "语言",
            &language_options(),
            apps::param_str(&self.params, "language", "auto"),
            cx,
        );
        column = column.child(
            card(cx)
                .w_full()
                .flex_none()
                .gap_3()
                .p_3()
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.foreground)
                        .child("识别参数"),
                )
                .child(language)
                .child(
                    Switch::new("asr-param-itn")
                        .checked(itn)
                        .label("数字规整")
                        .on_click(move |checked: &bool, _window, cx| {
                            entity.update(cx, |this: &mut Self, cx| {
                                this.params.insert("itn".into(), Value::Bool(*checked));
                                cx.notify();
                            });
                        }),
                )
                .child(div().text_xs().text_color(theme.muted_foreground).child(
                    "数字规整把口语里的数字、日期写成书面形式。改了参数后点「重新识别」生效。",
                )),
        );
        column.into_any_element()
    }

    fn render_item(&self, item: &AsrItem, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let id = item.id;
        let selected = self.selected == Some(id);
        let playing = self
            .playing
            .as_ref()
            .is_some_and(|(playing_id, _)| *playing_id == id);
        let icon = if item.recorded {
            IconName::Mic
        } else {
            IconName::AudioLines
        };
        let duration = match item.pcm.as_ref() {
            Some(pcm) => format_duration(pcm.duration()),
            None => "…".to_string(),
        };
        let mut detail = h_flex().gap_1p5().flex_wrap().child(state_tag(&item.state));
        if let Some(message) = item.state.detail() {
            detail = detail.child(
                div()
                    .min_w_0()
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
            .child(Icon::new(icon).size_4().flex_none().text_color(if playing {
                theme.primary
            } else {
                theme.muted_foreground
            }))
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
            .child(
                div()
                    .flex_none()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(duration),
            )
            .id(SharedString::from(format!("asr-item-{id}")))
            .on_click(cx.listener(move |this, _ev: &ClickEvent, _w, cx| {
                this.selected = Some(id);
                cx.notify();
            }));
        let tail = h_flex().gap_0p5().flex_none().child(
            Button::new(SharedString::from(format!("asr-item-remove-{id}")))
                .ghost()
                .compact()
                .icon(IconName::X)
                .tooltip("移除")
                .on_click(
                    cx.listener(move |this, _ev: &ClickEvent, _w, cx| this.remove_item(id, cx)),
                ),
        );
        h_flex()
            .w_full()
            .gap_1()
            .child(main)
            .child(tail)
            .into_any_element()
    }

    fn render_result(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let item = self.selected_item();
        let current_id = item.map(|it| it.id);
        let source = item.map(|it| it.label.clone()).unwrap_or_default();
        let has_transcript = item.is_some_and(|it| it.transcript.is_some());
        let can_play = item.is_some_and(|it| it.pcm.is_some());
        let can_retry = item.is_some_and(|it| {
            matches!(
                it.state,
                ItemProgress::Done(_) | ItemProgress::Failed(_) | ItemProgress::Idle
            )
        });
        let playing = self.playing.is_some();
        let hint = self
            .hint
            .as_ref()
            .filter(|(_, at)| at.elapsed() < HINT_WINDOW)
            .map(|(message, _)| message.clone());

        let entity = cx.entity();
        let mut buttons = h_flex().gap_1();
        if can_retry {
            buttons = buttons.child(
                Button::new("asr-retry")
                    .ghost()
                    .compact()
                    .icon(IconName::RefreshCw)
                    .label("重新识别")
                    .on_click(cx.listener(move |this, _ev: &ClickEvent, _w, cx| {
                        if let Some(id) = this.selected {
                            this.retry_item(id, cx);
                        }
                    })),
            );
        }
        if can_play {
            buttons = buttons.child(
                Button::new("asr-play")
                    .ghost()
                    .compact()
                    .icon(if playing {
                        IconName::Square
                    } else {
                        IconName::Play
                    })
                    .label(if playing {
                        "停止播放"
                    } else {
                        "播放原音"
                    })
                    .on_click(cx.listener(|this, _ev: &ClickEvent, _w, cx| this.toggle_play(cx))),
            );
        }
        if has_transcript {
            buttons = buttons
                .child(
                    Button::new("asr-copy")
                        .ghost()
                        .compact()
                        .icon(IconName::Copy)
                        .label("复制")
                        .on_click(cx.listener(|this, _ev: &ClickEvent, _w, cx| this.copy_text(cx))),
                )
                .child(
                    Button::new("asr-save")
                        .ghost()
                        .compact()
                        .icon(IconName::Save)
                        .label("保存  ▾")
                        .dropdown_menu(move |menu, _window, _cx| {
                            let txt = entity.clone();
                            let srt = entity.clone();
                            menu.item(PopupMenuItem::new("带时间戳的文本（.txt）").on_click(
                                move |_ev, _w, cx| {
                                    txt.update(cx, |this: &mut Self, cx| {
                                        this.save_transcript("txt", cx)
                                    })
                                },
                            ))
                            .item(
                                PopupMenuItem::new("字幕（.srt）").on_click(move |_ev, _w, cx| {
                                    srt.update(cx, |this: &mut Self, cx| {
                                        this.save_transcript("srt", cx)
                                    })
                                }),
                            )
                        }),
                );
        }

        let header = h_flex()
            .w_full()
            .justify_between()
            .gap_2()
            .px_3()
            .py_2()
            .child(
                v_flex()
                    .flex_none()
                    .max_w(px(120.))
                    .gap_0p5()
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.foreground)
                            .child("识别结果"),
                    )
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
                        .media(EmptyMedia::new().child(Icon::new(IconName::Mic)))
                        .title(EmptyTitle::new().child("等待输入"))
                        .description(
                            EmptyDescription::new()
                                .child("拖入音频文件，或者点「开始录音」说一段话"),
                        ),
                )
                .into_any_element(),
            Some(it) => match (&it.state, it.transcript.as_ref()) {
                (ItemProgress::Running { fraction, message }, _) => {
                    let bar = Progress::new("asr-progress").value(if *fraction <= 0.0 {
                        0.03
                    } else {
                        *fraction
                    });
                    v_flex()
                        .flex_1()
                        .min_h_0()
                        .items_center()
                        .justify_center()
                        .gap_3()
                        .p_3()
                        .children(
                            it.pcm
                                .as_ref()
                                .map(|_| waveform(Arc::clone(&it.peaks), None, cx)),
                        )
                        .child(div().w(px(260.)).child(bar))
                        .child(
                            div()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child(message.clone()),
                        )
                        .child(
                            Button::new("asr-cancel")
                                .outline()
                                .compact()
                                .icon(IconName::X)
                                .label(if self.cancel_requested {
                                    "正在取消…"
                                } else {
                                    "取消"
                                })
                                .disabled(self.cancel_requested)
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
                            .child("识别失败"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .text_center()
                            .child(message.clone()),
                    )
                    .into_any_element(),
                (_, Some(transcript)) => {
                    let played = self.played_fraction(current_id);
                    let mut stats = vec![format!("时长 {}", format_duration(transcript.duration))];
                    if !transcript.lang.is_empty() {
                        stats.insert(0, language_name(&transcript.lang));
                    }
                    stats.push(format!("识别耗时 {:.1} 秒", transcript.elapsed));
                    let stats = stats.join(" · ");
                    // 没检测到语音：正文换成一句说明
                    let text = self
                        .selected_text()
                        .filter(|text| !text.trim().is_empty())
                        .unwrap_or_else(|| {
                            transcript
                                .message
                                .clone()
                                .unwrap_or_else(|| "这段音频里没有检测到语音".to_string())
                        });
                    v_flex()
                        .flex_1()
                        .min_h_0()
                        .child(
                            v_flex()
                                .w_full()
                                .flex_none()
                                .gap_2()
                                .p_3()
                                .child(waveform(Arc::clone(&it.peaks), played, cx))
                                .child(
                                    h_flex()
                                        .w_full()
                                        .justify_between()
                                        .gap_2()
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child(stats),
                                        )
                                        .child(div().w(px(236.)).child(segmented::<AsrPage>(
                                            cx,
                                            &[
                                                (
                                                    "asr-plain",
                                                    "纯文本",
                                                    IconName::FileText,
                                                    self.view == TextView::Plain,
                                                ),
                                                (
                                                    "asr-ts",
                                                    "时间戳",
                                                    IconName::Clock,
                                                    self.view == TextView::Timestamps,
                                                ),
                                                (
                                                    "asr-srt",
                                                    "字幕",
                                                    IconName::Captions,
                                                    self.view == TextView::Srt,
                                                ),
                                            ],
                                        ))),
                                ),
                        )
                        .child(divider(&theme))
                        .child(
                            div()
                                .id("asr-output")
                                .flex_1()
                                .min_h_0()
                                .p_3()
                                .text_sm()
                                .text_color(theme.foreground)
                                .overflow_y_scrollbar()
                                .child(text),
                        )
                        .into_any_element()
                }
                (_, None) => Empty::new()
                    .flex_1()
                    .min_h_0()
                    .header(
                        EmptyHeader::new()
                            .media(EmptyMedia::new().child(Icon::new(IconName::LoaderCircle)))
                            .title(EmptyTitle::new().child("等待处理"))
                            .description(
                                EmptyDescription::new().child("引擎和模型就绪后会自动开始"),
                            ),
                    )
                    .into_any_element(),
            },
        };

        let running = self.active.is_some();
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
        let mut footer_text = format!("{} 段音频 · 完成 {done}", self.items.len());
        if running {
            footer_text.push_str(" · 识别中…");
        }
        if queued > 0 {
            footer_text.push_str(&format!(" · 排队 {queued}"));
        }
        let footer = h_flex()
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
            .child(h_flex().flex_1().justify_end().children(
                hint.map(|message| div().text_xs().text_color(theme.success).child(message)),
            ));

        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .gap_3()
            .children(engine_banner("asr", cx))
            .children(packs_banner("asr", apps::asr::ASR_PACKS, cx))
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
}

impl ParamPick for AsrPage {
    fn pick_param(&mut self, key: &str, value: String, _cx: &mut Context<Self>) {
        self.params.insert(key.to_string(), Value::String(value));
    }
}

impl Segmented for AsrPage {
    fn pick_segment(&mut self, index: usize, cx: &mut Context<Self>) {
        self.view = match index {
            0 => TextView::Plain,
            2 => TextView::Srt,
            _ => TextView::Timestamps,
        };
        cx.notify();
    }
}

impl FileDrop for AsrPage {
    fn files_dropped(&mut self, files: Vec<PathBuf>, cx: &mut Context<Self>) {
        self.drag_over = None;
        self.add_paths(files, cx);
    }

    fn drag_over(&mut self, cx: &mut Context<Self>) {
        self.drag_over = Some(Instant::now());
        cx.notify();
    }
}

impl Render for AsrPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let meta = app_meta();
        let header = page_header(
            meta.map(|meta| meta.name).unwrap_or("语音识别"),
            meta.map(|meta| meta.description)
                .unwrap_or("把录音或音频文件转成文字"),
            self.render_packs(cx),
            cx,
        );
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
