//! 首页：「问 AI」对话页，消息列表加一个输入框。
//!
//! 程序启动就在这一页：用户直接对话，模型去调用各个本地小模型。模型能调用工具箱里的全部工具
//!（截屏、OCR、剪贴板，以及应用注册表里的每一个应用 `app_<id>`——应用都通过命令行程序
//! `miaocr-cli` 执行，和别的 agent 走同一条路径）。途中的工具调用逐条显示，可以随时停；
//! 工具产出的语音、图片直接摆在对话里（能放、能看），不用自己去文件夹里找；
//! 要找文件时把鼠标停在卡片上，卡片外侧会出现「打开所在文件夹」。
//! 对话在后台线程上跑（`agent_bridge::chat_turn`），界面线程只收事件。
//! 每一轮都记进会话文件（`crate::session`），启动时把上一次的对话找回来。
//! 输入框上可以截图、框选屏幕区域、添加图片和文件（也可以拖进来、粘贴进来）：它们作为附件跟着消息
//! 进入对话——图片先在本机识别成文字，文件把路径告诉模型，由它决定要不要调用工具处理；
//! 框选的区域会一直绑着，每发一条消息都带上它此刻的画面和识别文字。

use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use agent::{Artifact, ArtifactKind};
use audio::Pcm;
use gpui_kit::assets::IconName;
use gpui_kit::component::bubble::{Bubble, BubbleVariant};
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::empty::{Empty, EmptyDescription, EmptyHeader, EmptyMedia, EmptyTitle};
use gpui_kit::component::input::{InputEvent, Textarea, TextareaState};
use gpui_kit::component::message::{Message, MessageAlignment, MessageContent};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::scroll::{Scrollbar, ScrollbarAxis};
use gpui_kit::component::text::TextView;
use gpui_kit::component::theme::ActiveTheme;
use gpui_kit::component::{Disableable as _, Icon, Sizable as _, WindowExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use llm::ChatMessage;
use smol::Timer;
use vision::BackendType;

use crate::agent_bridge::{self, Attachment, ChatEvent, RegionSnapshot};
use crate::app::{h_flex, v_flex, AppShell};
use crate::logging::tlog;
use crate::ocr_worker::OcrJob;
use crate::session::{self, NoticeKind, Record, Region, ToolEnd};
use crate::settings::AgentConfig;
use crate::workbench::{
    audio_card, file_card, image_card, AudioHost, AudioPlayer, CardAction, CardSide, HoverBar, WAVE_BUCKETS,
};
use miaocr_cli::paths;

/// 轮询间隔：看一眼接口设置文件有没有改。
const TICK: Duration = Duration::from_millis(500);
/// 消息列表的最大宽度。
const LIST_WIDTH: f32 = 840.;
/// 拖着文件在页面上方时的高亮，这么久没有新的拖动事件就收掉（拖离时没有事件）。
const DRAG_OVER: Duration = Duration::from_millis(400);
/// 图片卡缩略图的最长边（像素）。卡片里显示最长 360，留一倍余量给高分屏。
const PREVIEW_EDGE: u32 = 720;
/// 离最底下不到这么多像素，就算用户停在底部：卡片加载完把内容顶高之后可以接着跟。
const TAIL_SLACK: f32 = 8.;
/// 一条消息最多带这么多附件；单个附件最大 100 MB。
const MAX_ATTACHMENTS: usize = 20;
const MAX_ATTACHMENT_BYTES: u64 = 100 * 1024 * 1024;
/// 输入框附件栏里图片缩略图的边长。
const CHIP_EDGE: f32 = 48.;
/// 恢复会话时，最后一轮没有答完（程序在回答之前被关）就补上这一句。
const UNFINISHED: &str = "上一轮没有答完（程序在回答之前被关闭），可以接着问";
/// 点一下就能发出去的几个例子。
const EXAMPLES: &[&str] = &[
    "我屏幕左上角现在写了什么？",
    "把「你好，我是喵Agent」读出来",
    "把剪贴板里的文字翻译成英文",
];

/// 一次工具调用的状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolState {
    Running,
    Done,
    Failed,
    /// 被用户点了「停止」：不算出错，用灰色标。
    Stopped,
}

impl From<ToolEnd> for ToolState {
    fn from(end: ToolEnd) -> Self {
        match end {
            ToolEnd::Done => Self::Done,
            ToolEnd::Failed => Self::Failed,
            ToolEnd::Stopped => Self::Stopped,
        }
    }
}

/// 消息列表里的一条。
#[derive(Debug, Clone)]
enum Entry {
    User {
        text: String,
        /// 这句话带的附件（截图、选区的画面、图片、文件），画在气泡下面。
        attachments: Vec<Attachment>,
    },
    Assistant { text: String, pending: bool },
    Tool {
        name: String,
        detail: String,
        state: ToolState,
        /// 这次调用产出的文件（图片、音频…），画在工具行下面。
        artifacts: Vec<Artifact>,
    },
    Notice(String),
    Error(String),
}

/// 卡片要用的数据：图片的缩略图、音频的波形和采样。第一次用到时在后台解码，按文件路径缓存。
enum Preview {
    Image(Arc<RenderImage>),
    Audio { pcm: Arc<Pcm>, peaks: Arc<Vec<f32>> },
}

/// 播放出错的那类浮出通知：同一种只留一条。
struct PlayError;

pub struct ChatPage {
    shell: Option<WeakEntity<AppShell>>,
    input: Entity<TextareaState>,
    /// 消息列表的滚动条句柄，用来在新消息到达时滚到底。
    entries: Vec<Entry>,
    scroll: ScrollHandle,
    /// 交给模型的会话历史（不含系统提示词）。
    history: Vec<ChatMessage>,
    /// 这一轮对话记在哪个会话文件里；新开对话之后、发第一句之前是 `None`（空对话不落盘）。
    session: Option<session::SessionWriter>,
    busy: bool,
    cancel: Arc<AtomicBool>,
    config: AgentConfig,
    /// 接口设置文件的修改时间，变了就重新读。
    config_mtime: Option<SystemTime>,
    /// 下一次渲染时滚到最底下、清空输入框。
    follow_tail: bool,
    clear_input: bool,
    /// 回车按下之后记一下，渲染时再读输入框（那时才能安全地读、也才拿得到窗口）。
    send_requested: bool,
    /// 第几轮对话。新一轮开始后，上一轮线程迟到的事件一律丢弃。
    turn: u64,
    /// 最近一次有文件拖过页面的时间。
    drag_over: Option<Instant>,
    /// 工具产出的缩略图、波形，按文件路径缓存。
    previews: HashMap<PathBuf, Preview>,
    /// 正在放的那条音频；同一时间只放一段。键是（消息序号，产出序号）。
    player: AudioPlayer<(usize, usize)>,
    /// 窗口句柄：播放出错时弹通知用。
    window: Option<AnyWindowHandle>,
    /// 常驻 OCR 线程的投递端：截图、读选区、识别附件都在它上面做。
    jobs: Sender<OcrJob>,
    /// 输入框里还没发出去的附件；文件暂存在 `tmp/`，发送时挪进这个会话的附件目录。
    attachments: Vec<Attachment>,
    /// 绑定的屏幕区域：每发一条消息都带上它此刻的画面和识别文字，直到用户去掉。
    region: Option<Region>,
    /// 正在截图或框选（主窗口这时是收起的）。
    capturing: bool,
    /// 发送前的准备（读选区、识别图片）正在进行。
    preparing: bool,
    /// 鼠标正停在哪一张卡片上（消息序号，产出序号）：停着时卡片外侧才出现操作区。
    hovered_card: Option<(usize, usize)>,
}

impl AudioHost for ChatPage {
    type Key = (usize, usize);

    fn player(&mut self) -> &mut AudioPlayer<(usize, usize)> {
        &mut self.player
    }

    fn playback_failed(&mut self, message: String, cx: &mut Context<Self>) {
        self.toast(format!("无法播放：{message}"), cx);
    }
}

impl ChatPage {
    pub fn new(window: &mut Window, jobs: Sender<OcrJob>, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("问点什么，或者让我看看屏幕…")
                .submit_on_enter(true)
        });
        cx.subscribe(
            &input,
            |this, _state, event: &InputEvent, cx| {
                // 回车发送，Shift+回车换行（输入框自己处理）
                if let InputEvent::PressEnter { shift: false, .. } = event {
                    this.send_requested = true;
                    cx.notify();
                }
            },
        )
        .detach();
        let config = AgentConfig::load();
        let mut page = Self {
            shell: None,
            input,
            scroll: ScrollHandle::new(),
            entries: Vec::new(),
            history: Vec::new(),
            session: None,
            busy: false,
            cancel: Arc::new(AtomicBool::new(false)),
            config_mtime: config_mtime(),
            config,
            follow_tail: false,
            clear_input: false,
            send_requested: false,
            turn: 0,
            drag_over: None,
            previews: HashMap::new(),
            player: AudioPlayer::default(),
            window: None,
            jobs,
            attachments: Vec::new(),
            region: None,
            capturing: false,
            preparing: false,
            hovered_card: None,
        };
        page.restore(cx);
        cx.spawn(async move |this, cx| loop {
            Timer::after(TICK).await;
            if this.update(cx, |this, cx| this.tick(cx)).is_err() {
                break;
            }
        })
        .detach();
        page
    }

    pub(crate) fn attach_shell(&mut self, shell: WeakEntity<AppShell>) {
        self.shell = Some(shell);
    }

    fn tick(&mut self, cx: &mut Context<Self>) {
        // 设置页改了接口，这里跟着换
        let mtime = config_mtime();
        if mtime != self.config_mtime {
            self.config_mtime = mtime;
            self.config = AgentConfig::load();
            cx.notify();
        }
    }

    // ── 会话记录 ───────────────────────────────────────────────────────────

    /// 启动时把上一次的对话找回来：消息列表按会话文件里的记录重放，交给模型的历史也接上，
    /// 并且接着写进同一个文件（之后工具产出的文件名还带着同一个会话 id）。
    fn restore(&mut self, cx: &mut Context<Self>) {
        let data_dir = crate::settings::data_dir();
        let Some(loaded) = session::load_latest(&data_dir) else {
            return;
        };
        if loaded.records.is_empty() {
            return;
        }
        if loaded.damaged > 0 {
            tlog(&format!(
                "chat: 会话 {} 里有 {} 行读不懂，跳过了",
                loaded.id, loaded.damaged
            ));
        }
        let (entries, unfinished) = replay(&loaded.records);
        self.history = session::history_of(&loaded.records);
        self.entries = entries;
        // 框选过的屏幕区域也跟着会话回来：接着聊时每条消息照样带上它当前的内容
        self.region = session::region_of(&loaded.records);
        if unfinished {
            tlog("chat: 上一次的最后一轮没有答完");
        }
        match session::SessionWriter::open(&data_dir, &loaded.id, loaded.torn_tail) {
            Ok(writer) => {
                tools::set_session(Some(writer.id().to_string()));
                self.session = Some(writer);
            }
            Err(e) => tlog(&format!("chat: 会话文件接不上，这一轮不记录：{e}")),
        }
        // 卡片要用的缩略图、波形在后台解码；还原出来的对话直接停在最底下
        let artifacts: Vec<Artifact> = self
            .entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Tool { artifacts, .. } => Some(artifacts.as_slice()),
                // 用户消息带的附件排在工具产出之后，所以下面按路径去重时不会把它们挤掉
                _ => None,
            })
            .flatten()
            .cloned()
            .chain(
                self.entries
                    .iter()
                    .filter_map(|entry| match entry {
                        Entry::User { attachments, .. } => Some(attachments.as_slice()),
                        _ => None,
                    })
                    .flatten()
                    .map(|attachment| attachment.artifact.clone()),
            )
            .collect();
        for artifact in &artifacts {
            self.load_preview(artifact, cx);
        }
        if self.region.is_some() {
            tlog("chat: 恢复了框选的屏幕区域");
        }
        self.follow_tail = true;
        tlog(&format!(
            "chat: 恢复了会话 {}，{} 条",
            loaded.id,
            self.entries.len()
        ));
    }

    /// 发第一句话时开一个会话：会话 id 是现在的时刻，之后工具产出的文件名以它开头。
    fn ensure_session(&mut self) {
        if self.session.is_some() {
            return;
        }
        match session::SessionWriter::create(&crate::settings::data_dir(), &self.config.model) {
            Ok(writer) => {
                tlog(&format!("chat: 新会话 {}", writer.id()));
                tools::set_session(Some(writer.id().to_string()));
                self.session = Some(writer);
                // 会话开始之前就框选好的区域也记进去，重启后才找得回来
                if let Some(region) = self.region {
                    self.record(Record::Region { region: Some(region) });
                }
            }
            Err(e) => tlog(&format!("chat: 建不了会话文件，这一轮不记录：{e}")),
        }
    }

    /// 往会话文件里记一条。写不进去只在日志里说一声，对话照常进行。
    fn record(&mut self, record: Record) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        if let Err(e) = session.append(&record) {
            tlog(&format!("chat: 会话记录写不进去：{e}"));
        }
    }

    /// 接口能不能用：填了 API Key，或者用的是不联网的模拟接口。
    fn configured(&self) -> bool {
        agent_bridge::is_mock(&self.config) || !self.config.api_key.trim().is_empty()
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

    /// 打开设置弹窗（没配置接口时横幅上的「去设置」用）。
    fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.with_shell(cx, |shell, cx| shell.open_settings(window, cx));
    }

    /// 发送一条消息：输入框里的，或者点示例填进来的。带着输入框里还没发出去的附件和绑定的选区。
    pub(crate) fn submit(&mut self, text: String, cx: &mut Context<Self>) {
        let text = text.trim().to_string();
        if self.busy || self.preparing || self.capturing {
            return;
        }
        if text.is_empty() && self.attachments.is_empty() && self.region.is_none() {
            return;
        }
        self.tick(cx);
        self.clear_input = true;
        self.follow_tail = true;
        self.ensure_session();
        // 暂存的附件挪进这个会话的附件目录（建不了会话文件就先留在 tmp/）
        let mut attachments = std::mem::take(&mut self.attachments);
        for attachment in &mut attachments {
            self.move_into_session(attachment);
        }
        // 选区要现读、没识别过的图片要识别：要一点时间，先亮「准备中」，好了再发出这一轮
        let needs_reading = self.region.is_some()
            || attachments
                .iter()
                .any(|a| a.artifact.kind == ArtifactKind::Image && a.ocr.is_none());
        if !needs_reading {
            self.start_turn(text, attachments, None, cx);
            return;
        }
        self.preparing = true;
        cx.notify();
        let jobs = self.jobs.clone();
        let region = self.region;
        let session = self.session.as_ref().map(|s| s.id().to_string());
        cx.spawn(async move |this, cx| {
            let snapshot = match region {
                Some(region) => Some(read_region(&jobs, region, session.as_deref()).await),
                None => None,
            };
            for attachment in &mut attachments {
                prepare_attachment(&jobs, attachment).await;
            }
            let _ = this.update(cx, |page, cx| {
                page.preparing = false;
                page.start_turn(text, attachments, snapshot, cx);
            });
        })
        .detach();
    }

    /// 附件都准备好了，真正发出这一轮：记下用户的话，起后台线程跑对话。
    fn start_turn(
        &mut self,
        text: String,
        attachments: Vec<Attachment>,
        snapshot: Option<RegionSnapshot>,
        cx: &mut Context<Self>,
    ) {
        let reading_failed = snapshot.as_ref().and_then(|s| s.error.clone());
        // 选区这一刻的画面也是这条消息的附件：卡片摆在气泡下面，重启后也还在
        let mut shown = attachments.clone();
        if let Some(image) = snapshot.as_ref().and_then(|s| s.image.clone()) {
            shown.push(image);
        }
        self.entries.push(Entry::User {
            text: text.clone(),
            attachments: shown.clone(),
        });
        for attachment in &shown {
            self.load_preview(&attachment.artifact, cx);
        }
        self.ensure_session();
        self.record(Record::User {
            text: text.clone(),
            attachments: shown,
        });
        self.entries.push(Entry::Assistant {
            text: String::new(),
            pending: true,
        });
        if let Some(error) = reading_failed {
            self.toast(format!("选区没有读到，这一轮不带它：{error}"), cx);
        }

        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Arc::clone(&cancel);
        self.busy = true;
        self.turn += 1;
        let turn = self.turn;
        let config = self.config.clone();
        let ctx = agent_bridge::AgentContext {
            region: self.region,
            backend: current_backend().log_name().to_string(),
            ocr_text: String::new(),
            attachments,
            region_snapshot: snapshot,
        };
        // 历史用克隆：这一轮失败时界面上的旧对话还留着，下一轮照样能接着问
        let history = self.history.clone();
        let (tx, rx) = smol::channel::unbounded::<ChatEvent>();
        let spawned = std::thread::Builder::new().name("app-chat".into()).spawn(move || {
            let mut finished = false;
            let _ = std::panic::catch_unwind(AssertUnwindSafe(|| {
                agent_bridge::chat_turn(&config, Some(&ctx), &text, history, cancel, tx.clone());
                finished = true;
            }));
            if !finished {
                tlog("chat: 对话线程异常退出");
                let _ = smol::block_on(tx.send(ChatEvent::Finished {
                    answer: Err("对话线程异常退出，请重试".into()),
                    stopped: false,
                }));
            }
        });
        if let Err(e) = spawned {
            // 「正在思考」那条换成错误提示
            self.busy = false;
            self.entries.pop();
            let message = format!("无法启动对话线程：{e}");
            self.entries.push(Entry::Error(message.clone()));
            self.record(Record::Notice {
                kind: NoticeKind::Error,
                text: message,
            });
            tlog(&format!("chat: 无法启动线程 {e}"));
        } else {
            cx.spawn(async move |this, cx| {
                while let Ok(event) = rx.recv().await {
                    let finished = matches!(event, ChatEvent::Finished { .. });
                    let gone = this
                        .update(cx, |page, cx| {
                            // 用户已经开了新对话：这一轮迟到的事件不要再写进去
                            if page.turn == turn {
                                page.on_event(event, cx);
                            }
                        })
                        .is_err();
                    if finished || gone {
                        break;
                    }
                }
            })
            .detach();
        }
        cx.notify();
    }

    fn on_event(&mut self, event: ChatEvent, cx: &mut Context<Self>) {
        match event {
            ChatEvent::ToolCall { name, detail } => {
                // 插在「正在思考」那条的前面，保持时间顺序
                let at = self
                    .entries
                    .iter()
                    .rposition(|e| matches!(e, Entry::Assistant { pending: true, .. }))
                    .unwrap_or(self.entries.len());
                self.entries.insert(
                    at,
                    Entry::Tool {
                        name: name.clone(),
                        detail: detail.clone(),
                        state: ToolState::Running,
                        artifacts: Vec::new(),
                    },
                );
                self.record(Record::ToolCall { name, detail });
            }
            ChatEvent::ToolResult { name, ok, cancelled, artifacts } => {
                let (state, end) = match (ok, cancelled) {
                    (true, _) => (ToolState::Done, ToolEnd::Done),
                    (false, true) => (ToolState::Stopped, ToolEnd::Stopped),
                    (false, false) => (ToolState::Failed, ToolEnd::Failed),
                };
                // 改最后一条同名的、还在跑的记录
                for entry in self.entries.iter_mut().rev() {
                    if let Entry::Tool { name: n, state: current, artifacts: slot, .. } = entry {
                        if n == &name && *current == ToolState::Running {
                            *current = state;
                            *slot = artifacts.clone();
                            break;
                        }
                    }
                }
                self.record(Record::ToolResult {
                    name,
                    state: end,
                    artifacts: artifacts.clone(),
                });
                // 卡片要用的缩略图、波形先在后台解码好
                for artifact in &artifacts {
                    self.load_preview(artifact, cx);
                }
            }
            ChatEvent::Finished { answer, stopped } => {
                self.busy = false;
                if matches!(self.entries.last(), Some(Entry::Assistant { pending: true, .. })) {
                    let replacement = match answer {
                        Ok((text, history)) => {
                            // 只记这一轮新加进历史的消息（对话太长、最早的被丢掉时整份记）
                            let update = session::history_update(&self.history, &history);
                            self.history = history;
                            let text = if text.trim().is_empty() {
                                "（模型没有返回内容）".to_string()
                            } else {
                                text
                            };
                            self.record(Record::Assistant { text: text.clone() });
                            self.record(update);
                            Some(Entry::Assistant { text, pending: false })
                        }
                        Err(message) => {
                            let kind = if stopped {
                                NoticeKind::Stopped
                            } else {
                                NoticeKind::Error
                            };
                            self.record(Record::Notice {
                                kind,
                                text: message.clone(),
                            });
                            Some(if stopped {
                                Entry::Notice(message)
                            } else {
                                Entry::Error(message)
                            })
                        }
                    };
                    if let Some(replacement) = replacement {
                        *self.entries.last_mut().expect("刚才看过有元素") = replacement;
                    }
                }
            }
        }
        self.follow_tail = true;
        cx.notify();
    }

    /// 列表现在是不是停在最底下（[`TAIL_SLACK`] 像素以内）。
    fn at_tail(&self) -> bool {
        self.scroll.offset().y + self.scroll.max_offset().y <= px(TAIL_SLACK)
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            self.cancel.store(true, Ordering::SeqCst);
            // 正在跑的应用工具是命令行子进程：现在就能把它结束掉，不用等它自己跑完
            tools::abort_app_tool();
            cx.notify();
        }
    }

    fn new_conversation(&mut self, cx: &mut Context<Self>) {
        self.cancel.store(true, Ordering::SeqCst);
        tools::abort_app_tool();
        self.entries.clear();
        self.history.clear();
        // 上一段对话的文件就此收尾；下一句发出去时再开一个新的
        self.session = None;
        tools::set_session(None);
        self.busy = false;
        // 还在跑的那一轮之后发出的事件都作废
        self.turn += 1;
        self.clear_input = false;
        self.send_requested = false;
        // 上一段对话里的语音不再放
        self.player.stop();
        // 还没发出去的附件连同暂存的文件一起清掉，框选的区域也解除
        self.discard_attachments();
        self.region = None;
        self.preparing = false;
        // 卡片都没了，悬停记录也清掉（免得新对话里同位置的卡片一上来就带着操作区）
        self.hovered_card = None;
        cx.notify();
    }

    // ── 附件：截图、选区、文件 ─────────────────────────────────────────────

    /// 「截图」：收起主窗口，截下它所在的那块显示器，作为附件放进输入框。
    fn capture_screen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.capturing {
            return;
        }
        self.capturing = true;
        cx.notify();
        let jobs = self.jobs.clone();
        crate::capture::capture_screen_hidden(window, cx, &jobs, |this, shot, hidden, cx| {
            this.capturing = false;
            this.restore_window(hidden, cx);
            match shot {
                Ok(image) => {
                    this.stage_image(&image, "屏幕截图", cx);
                }
                Err(e) => this.toast(format!("截图失败：{e}"), cx),
            }
        });
    }

    /// 「选区」：收起主窗口，让用户在屏幕上框一块区域；之后每条消息都带上它此刻的内容。
    fn pick_region(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.capturing {
            return;
        }
        self.capturing = true;
        cx.notify();
        let jobs = self.jobs.clone();
        crate::capture::pick_region_hidden(window, cx, &jobs, |this, picked, hidden, cx| {
            this.capturing = false;
            this.restore_window(hidden, cx);
            match picked {
                Ok(Some((region, _image))) => this.bind_region(region, cx),
                Ok(None) => {}
                Err(e) => this.toast(format!("选区失败：{e}"), cx),
            }
        });
    }

    /// 截图前把窗口收起来了的话，现在把它恢复回来。
    fn restore_window(&mut self, hidden: bool, cx: &mut Context<Self>) {
        if hidden {
            self.with_shell(cx, |shell, cx| shell.reveal(cx));
        }
    }

    fn bind_region(&mut self, region: Region, cx: &mut Context<Self>) {
        self.region = Some(region);
        self.record(Record::Region { region: Some(region) });
        cx.notify();
    }

    fn clear_region(&mut self, cx: &mut Context<Self>) {
        self.region = None;
        self.record(Record::Region { region: None });
        cx.notify();
    }

    /// 「附件」：弹出文件选择框，选中的图片、音频、文件都加进来。
    fn pick_files(&mut self, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("选择图片或文件".into()),
        });
        cx.spawn(async move |this, cx| {
            let picked = receiver.await;
            let _ = this.update(cx, |this, cx| {
                if let Ok(Ok(Some(files))) = picked {
                    this.attach_paths(files, cx);
                }
            });
        })
        .detach();
    }

    /// 在输入框里粘贴：剪贴板里是图片或文件时作为附件，返回 true 表示这次粘贴已经处理了；
    /// 纯文字照常交给输入框。
    fn paste(&mut self, item: &ClipboardItem, cx: &mut Context<Self>) -> bool {
        let mut paths = Vec::new();
        let mut handled = false;
        for entry in item.entries() {
            match entry {
                ClipboardEntry::Image(image) => {
                    if let Ok(decoded) = image::load_from_memory(&image.bytes) {
                        handled |= self.stage_image(&decoded, "粘贴的图片", cx);
                    }
                }
                ClipboardEntry::ExternalPaths(copied) => paths.extend(copied.paths().iter().cloned()),
                _ => {}
            }
        }
        if !paths.is_empty() {
            handled = true;
            self.attach_paths(paths, cx);
        }
        handled
    }

    /// 还能再加附件吗？满了就提示一句。
    fn has_slot(&mut self, cx: &mut Context<Self>) -> bool {
        if self.attachments.len() >= MAX_ATTACHMENTS {
            self.toast(format!("一条消息最多带 {MAX_ATTACHMENTS} 个附件"), cx);
            return false;
        }
        true
    }

    /// 把一张截图存成暂存文件，加进输入框的附件栏。
    fn stage_image(&mut self, image: &image::DynamicImage, label: &str, cx: &mut Context<Self>) -> bool {
        if !self.has_slot(cx) {
            return false;
        }
        let path = match paths::staged_attachment_path(&crate::settings::data_dir(), "png") {
            Ok(path) => path,
            Err(e) => {
                self.toast(format!("存不下截图：{e}"), cx);
                return false;
            }
        };
        if let Err(e) = crate::images::save_png(image, &path) {
            self.toast(format!("存不下截图：{e}"), cx);
            return false;
        }
        let mut attachment = Attachment::new(ArtifactKind::Image, path, label);
        attachment.artifact.width = Some(image.width());
        attachment.artifact.height = Some(image.height());
        attachment.bytes = std::fs::metadata(attachment.path()).map(|m| m.len()).unwrap_or(0);
        self.push_attachment(attachment, cx);
        true
    }

    /// 把文件复制一份到暂存目录，加进输入框的附件栏（原文件不动）。
    pub(crate) fn attach_paths(&mut self, files: Vec<PathBuf>, cx: &mut Context<Self>) {
        for file in files {
            if !self.has_slot(cx) {
                break;
            }
            let Ok(meta) = std::fs::metadata(&file) else {
                self.toast(format!("读不到文件：{}", file.display()), cx);
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            if meta.len() > MAX_ATTACHMENT_BYTES {
                self.toast(format!("文件太大（超过 100 MB）：{}", file.display()), cx);
                continue;
            }
            let extension = file
                .extension()
                .and_then(|ext| ext.to_str())
                .unwrap_or("bin")
                .to_string();
            let staged = match paths::staged_attachment_path(&crate::settings::data_dir(), &extension) {
                Ok(path) => path,
                Err(e) => {
                    self.toast(format!("存不下附件：{e}"), cx);
                    continue;
                }
            };
            if let Err(e) = std::fs::copy(&file, &staged) {
                self.toast(format!("复制不了文件：{e}"), cx);
                continue;
            }
            let label = file
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| file.display().to_string());
            let kind = match crate::images::file_kind(&file) {
                crate::images::FileKind::Image => ArtifactKind::Image,
                crate::images::FileKind::Audio => ArtifactKind::Audio,
                crate::images::FileKind::Other => ArtifactKind::File,
            };
            let mut attachment = Attachment::new(kind, staged, label);
            attachment.bytes = meta.len();
            if kind == ArtifactKind::Image {
                // 只读图片头，不解码整张图
                if let Ok((w, h)) = image::image_dimensions(attachment.path()) {
                    attachment.artifact.width = Some(w);
                    attachment.artifact.height = Some(h);
                }
            }
            self.push_attachment(attachment, cx);
        }
    }

    fn push_attachment(&mut self, attachment: Attachment, cx: &mut Context<Self>) {
        self.load_preview(&attachment.artifact, cx);
        self.attachments.push(attachment);
        cx.notify();
    }

    /// 从输入框的附件栏去掉一个，暂存的文件一起删掉。
    fn remove_attachment(&mut self, index: usize, cx: &mut Context<Self>) {
        if index >= self.attachments.len() {
            return;
        }
        let attachment = self.attachments.remove(index);
        let _ = std::fs::remove_file(attachment.path());
        self.previews.remove(attachment.path());
        cx.notify();
    }

    fn discard_attachments(&mut self) {
        for attachment in self.attachments.drain(..) {
            let _ = std::fs::remove_file(attachment.path());
        }
    }

    /// 发送时把暂存的附件挪进这个会话的附件目录（`attachments/<会话id>/名字-时分秒.扩展名`）。
    /// 挪不动就留在 `tmp/`，这一轮照样能发。
    fn move_into_session(&mut self, attachment: &mut Attachment) {
        let Some(session) = self.session.as_ref() else {
            return;
        };
        let data_dir = crate::settings::data_dir();
        let from = attachment.path().to_path_buf();
        if !from.starts_with(paths::tmp_dir_in(&data_dir)) {
            return;
        }
        let extension = from
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or("bin")
            .to_string();
        let stem = Path::new(attachment.label())
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("附件");
        let name = format!("{stem}-{}", paths::now_local().clock());
        let Ok(target) = paths::unused_path_in(
            &paths::attachment_dir_in(&data_dir, session.id()),
            &name,
            &extension,
        ) else {
            return;
        };
        match std::fs::rename(&from, &target) {
            Ok(()) => {
                if let Some(preview) = self.previews.remove(&from) {
                    self.previews.insert(target.clone(), preview);
                }
                attachment.artifact.path = target;
            }
            Err(e) => tlog(&format!("chat: 附件挪不进会话目录，先用暂存的那份：{e}")),
        }
    }

    /// 拖进来的文件作为附件（图片、音频、其它文件都收）。
    fn drop_files(&mut self, paths: &ExternalPaths, cx: &mut Context<Self>) {
        self.drag_over = None;
        let files = paths.paths().to_vec();
        if !files.is_empty() {
            self.attach_paths(files, cx);
        }
    }

    // ── 工具产出的卡片 ─────────────────────────────────────────────────────

    /// 把产出的缩略图（图片）或波形（音频）在后台线程解码好，回来放进缓存。
    fn load_preview(&mut self, artifact: &Artifact, cx: &mut Context<Self>) {
        let path = artifact.path.clone();
        if self.previews.contains_key(&path) {
            return;
        }
        let load_path = path.clone();
        let task = match artifact.kind {
            ArtifactKind::Image => cx.background_spawn(async move {
                crate::images::load_image(&load_path).ok().map(|image| {
                    // 透明的地方垫上棋盘格：抠图的结果才看得出抠掉了哪里
                    Preview::Image(crate::images::render_image_visible(&image, PREVIEW_EDGE))
                })
            }),
            ArtifactKind::Audio => cx.background_spawn(async move {
                audio::wav::read(&load_path).ok().map(|pcm| Preview::Audio {
                    peaks: Arc::new(pcm.waveform(WAVE_BUCKETS)),
                    pcm: Arc::new(pcm),
                })
            }),
            // 视频、其它文件没有可预览的内容
            ArtifactKind::Video | ArtifactKind::File => return,
        };
        cx.spawn(async move |this, cx| {
            if let Some(preview) = task.await {
                let _ = this.update(cx, |page, cx| {
                    page.previews.insert(path, preview);
                    // 卡片长出个子来会把后面的内容顶下去：用户还停在底部的话接着跟，往上翻了就别打扰
                    if page.at_tail() {
                        page.follow_tail = true;
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn artifact_path(&self, entry: usize, artifact: usize) -> Option<PathBuf> {
        match self.entries.get(entry)? {
            Entry::Tool { artifacts, .. } => artifacts
                .get(artifact)
                .map(|artifact| artifact.path.clone()),
            // 用户消息带的附件（截图、选区的画面……）排在同一条消息里
            Entry::User { attachments, .. } => attachments
                .get(artifact)
                .map(|attachment| attachment.artifact.path.clone()),
            _ => None,
        }
    }

    /// 用系统默认的程序打开产出文件：只有文件卡（含视频）用，音频和图片在对话里直接放、直接看。
    fn open_artifact(&mut self, entry: usize, artifact: usize, cx: &mut Context<Self>) {
        if let Some(path) = self.artifact_path(entry, artifact) {
            cx.open_with_system(&path);
        }
    }

    /// 在系统的文件管理器里显示产出文件（所在的文件夹）。
    fn reveal_artifact(&mut self, entry: usize, artifact: usize, cx: &mut Context<Self>) {
        if let Some(path) = self.artifact_path(entry, artifact) {
            cx.reveal_path(&path);
        }
    }

    /// 点了播放 / 暂停：正在放的这条就停；否则停掉别的、放这条。
    fn toggle_audio(&mut self, entry: usize, artifact: usize, cx: &mut Context<Self>) {
        let Some(path) = self.artifact_path(entry, artifact) else {
            return;
        };
        let Some(Preview::Audio { pcm, .. }) = self.previews.get(&path) else {
            return;
        };
        let pcm = Arc::clone(pcm);
        self.player.toggle((entry, artifact), pcm, cx);
    }

    /// 一句话的提醒用浮出的通知（几秒后自动消失）。
    fn toast(&mut self, message: String, cx: &mut Context<Self>) {
        if let Some(window) = self.window {
            let _ = window.update(cx, |_, window, cx| {
                window.push_notification(Notification::error(message).id::<PlayError>(), cx);
            });
        }
    }

    /// 一条工具产出的卡片：音频能放，图片能看，其余是文件。
    /// `side` 是卡片靠在哪一边：靠左的卡片（工具产出）操作区在右边，靠右的（用户带的附件）在左边。
    fn render_artifact(
        &self,
        entry: usize,
        n: usize,
        artifact: &Artifact,
        side: CardSide,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = format!("chat-art-{entry}-{n}");
        let open = Rc::new(cx.listener(move |this, _ev, _window, cx| this.open_artifact(entry, n, cx)));
        match artifact.kind {
            ArtifactKind::Audio => {
                let (peaks, seconds) = match self.previews.get(&artifact.path) {
                    Some(Preview::Audio { pcm, peaks }) => (Some(Arc::clone(peaks)), pcm.duration()),
                    _ => (None, artifact.seconds.unwrap_or(0.0)),
                };
                let playing = self.player.playing(&(entry, n));
                let toggle = Rc::new(cx.listener(move |this, _ev, _window, cx| this.toggle_audio(entry, n, cx)));
                audio_card(
                    id,
                    &artifact.label,
                    seconds,
                    peaks,
                    playing.is_some(),
                    playing.map(|playing| playing.position()).unwrap_or(0.0),
                    toggle,
                    Some(self.hover_bar(entry, n, side, None, cx)),
                    cx,
                )
            }
            ArtifactKind::Image => {
                let preview = match self.previews.get(&artifact.path) {
                    Some(Preview::Image(preview)) => Some(Arc::clone(preview)),
                    _ => None,
                };
                // 图片的说明（选区的尺寸、文件名）悬停时出现在操作区里
                image_card(
                    id,
                    artifact.width.unwrap_or(4),
                    artifact.height.unwrap_or(3),
                    preview,
                    Some(self.hover_bar(entry, n, side, Some(artifact.label.clone()), cx)),
                    cx,
                )
            }
            ArtifactKind::Video => file_card(id, &artifact.label, "视频 · 用系统的播放器打开", IconName::Film, open, cx),
            ArtifactKind::File => {
                let name = artifact
                    .path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| artifact.path.display().to_string());
                file_card(id, &name, &artifact.label, IconName::File, open, cx)
            }
        }
    }

    /// 音频卡、图片卡外侧的操作区：鼠标停在这张卡片上时才出现（`hovered_card`）。
    /// 现在只有「打开所在文件夹」一个按钮，以后加别的操作再往 `actions` 里放。
    fn hover_bar(
        &self,
        entry: usize,
        n: usize,
        side: CardSide,
        info: Option<String>,
        cx: &mut Context<Self>,
    ) -> HoverBar {
        let hover = cx.listener(move |this, hovered: &bool, _window, cx| {
            let key = (entry, n);
            // 离开的是自己才清掉：鼠标可能已经直接停到另一张卡片上，那一张的记录要留着
            let now = if *hovered {
                Some(key)
            } else if this.hovered_card == Some(key) {
                None
            } else {
                this.hovered_card
            };
            if now != this.hovered_card {
                this.hovered_card = now;
                cx.notify();
            }
        });
        HoverBar {
            side,
            hovered: self.hovered_card == Some((entry, n))
                || forced_hover().is_some_and(|list| list.contains(&(entry, n))),
            on_hover: Rc::new(move |hovered, window, cx| hover(&hovered, window, cx)),
            actions: vec![CardAction {
                icon: IconName::FolderOpen,
                tooltip: "打开所在文件夹".to_string(),
                on_click: Rc::new(cx.listener(move |this, _ev, _window, cx| this.reveal_artifact(entry, n, cx))),
            }],
            info,
        }
    }

    // ── 渲染 ────────────────────────────────────────────────────────────────

    /// 当前用的模型名；走模拟接口时显示成「模拟接口」。
    fn model_label(&self) -> String {
        if agent_bridge::is_mock(&self.config) {
            "模拟接口".to_string()
        } else {
            self.config.model.clone()
        }
    }

    fn render_setup_banner(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        h_flex()
            .w_full()
            .gap_3()
            .p_3()
            .rounded_lg()
            .border_1()
            .border_color(theme.warning)
            .child(Icon::new(IconName::Info).size_4().text_color(theme.warning))
            .child(
                div()
                    .flex_1()
                    .text_sm()
                    .text_color(theme.foreground)
                    .child("还没有配置大模型的接口，填好接口地址和 API Key 后就能开始对话。"),
            )
            .child(
                Button::new("chat-setup")
                    .outline()
                    .compact()
                    .label("去设置")
                    .on_click(cx.listener(|this, _ev, window, cx| this.open_settings(window, cx))),
            )
            .into_any_element()
    }

    fn render_empty(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut examples = v_flex().w_full().max_w(px(460.)).items_stretch().gap_2();
        for (index, example) in EXAMPLES.iter().enumerate() {
            examples = examples.child(
                Button::new(SharedString::from(format!("chat-example-{index}")))
                    .outline()
                    .icon(IconName::Sparkles)
                    .label(example.to_string())
                    .on_click(cx.listener(move |this, _ev, _w, cx| {
                        this.submit(example.to_string(), cx)
                    })),
            );
        }
        v_flex()
            .w_full()
            .items_center()
            .gap_5()
            .py_10()
            .child(
                Empty::new().header(
                    EmptyHeader::new()
                        // 猫头 logo 自带透明底，不要套图标那种灰色小方块
                        .media(EmptyMedia::new().mb_3().child(match crate::images::logo() {
                            Some(logo) => img(logo)
                                .size(px(72.))
                                .object_fit(ObjectFit::Contain)
                                .into_any_element(),
                            None => Icon::new(IconName::MessageSquare).into_any_element(),
                        }))
                        .title(EmptyTitle::new().text_xl().child("你好，我是喵Agent"))
                        // 说明按句子分两行写：容器只有 24rem 宽，连成一句会在词中间被折行
                        .description(EmptyDescription::new().child(
                            v_flex()
                                .items_center()
                                .gap_1()
                                .child("读屏幕、认图片、听录音、开口说话，都交给本机的小模型。")
                                .child("不知道从哪儿开始，就从下面挑一句。"),
                        )),
                ),
            )
            .child(examples)
            .into_any_element()
    }

    fn render_entry(&self, index: usize, entry: &Entry, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let id = ("chat-entry", index as u64);
        match entry {
            Entry::User { text, attachments } => {
                let mut content = MessageContent::new();
                // 只有附件、没写文字时不画空气泡
                if !text.is_empty() {
                    content = content.bubble(
                        Bubble::new()
                            .with_variant(BubbleVariant::Filled)
                            .child(text.clone()),
                    );
                }
                if !attachments.is_empty() {
                    // 卡片靠右排成一列；悬停时的操作区在卡片左边，这一列要用满宽度才放得下说明
                    let cards = v_flex()
                        .w_full()
                        .gap_2()
                        .items_end()
                        .children(
                            attachments
                                .iter()
                                .enumerate()
                                .map(|(n, attachment)| {
                                    self.render_artifact(index, n, &attachment.artifact, CardSide::Right, cx)
                                }),
                        );
                    content = content.child(cards);
                }
                Message::new()
                    .id(id)
                    .alignment(MessageAlignment::End)
                    .content(content)
                    .into_any_element()
            }
            Entry::Assistant { text, pending } => {
                let bubble = if *pending {
                    Bubble::new().with_variant(BubbleVariant::Muted).child(
                        h_flex()
                            .gap_2()
                            .child(Icon::new(IconName::LoaderCircle).size_4())
                            .child("正在思考…"),
                    )
                } else {
                    // 回复按 Markdown 排：诗的换行、列表、代码块才显示得对
                    Bubble::new()
                        .with_variant(BubbleVariant::Outline)
                        .child(TextView::markdown(("chat-md", index as u64), text.clone()))
                };
                Message::new()
                    .id(id)
                    .content(MessageContent::new().bubble(bubble))
                    .into_any_element()
            }
            Entry::Tool { name, detail, state, artifacts } => {
                let (icon, color, label) = match state {
                    ToolState::Running => (IconName::Wrench, theme.primary, "调用中"),
                    ToolState::Done => (IconName::CircleCheck, theme.success, "完成"),
                    ToolState::Failed => (IconName::CircleX, theme.danger, "失败"),
                    ToolState::Stopped => (IconName::Ban, theme.muted_foreground, "已停止"),
                };
                let chip = h_flex()
                    .max_w_full()
                    .gap_2()
                    .px_3()
                    .py_1p5()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.border)
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(Icon::new(icon).size_3p5().text_color(color))
                    .child(div().flex_none().text_color(theme.foreground).child(tool_label(name)))
                    .child(div().flex_1().min_w_0().truncate().child(match detail.trim() {
                        "" => String::new(),
                        detail => format!("· {detail}"),
                    }))
                    .child(div().flex_none().text_color(color).child(label))
                    .into_any_element();
                if artifacts.is_empty() {
                    return chip;
                }
                // 卡片靠左，悬停时的操作区在卡片右边；这一列按内容排宽度，卡片右边的空白不响应悬停
                let cards = v_flex().w_full().items_start().gap_2().pl_3().children(
                    artifacts
                        .iter()
                        .enumerate()
                        .map(|(n, artifact)| self.render_artifact(index, n, artifact, CardSide::Left, cx)),
                );
                v_flex()
                    .w_full()
                    .max_w(px(560.))
                    .items_start()
                    .gap_1p5()
                    .child(chip)
                    .child(cards)
                    .into_any_element()
            }
            Entry::Notice(text) => div()
                .w_full()
                .text_center()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(text.clone())
                .into_any_element(),
            Entry::Error(text) => Message::new()
                .id(id)
                .content(
                    MessageContent::new().bubble(
                        Bubble::new()
                            .with_variant(BubbleVariant::Destructive)
                            .child(text.clone()),
                    ),
                )
                .into_any_element(),
        }
    }

    /// 底部的输入框。外层这层就是输入框本身：和页面同色的底、圆角、细边框（聚焦时边框也不变）；
    /// 里面的文本区不带自己的边框和底色（原先灰色卡片里再套一个白框，显得又厚又灰）。
    /// 最上面一条是附件栏（有附件或框选了区域才出现），中间是文本区，最下面一行是
    /// 截图 / 选区 / 附件 / 新对话，靠右是模型名和发送（这一行不显示操作提示）。
    fn render_composer(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let busy = self.busy;
        let capturing = self.capturing;
        let stopping = busy && self.cancel.load(Ordering::SeqCst);
        let has_text = !self.input.read(cx).value().trim().is_empty();
        let nothing_to_send = !has_text && self.attachments.is_empty() && self.region.is_none();
        let button: AnyElement = if busy {
            Button::new("chat-stop")
                .outline()
                .small()
                .icon(IconName::Square)
                .label(if stopping { "正在停止…" } else { "停止" })
                .disabled(stopping)
                .on_click(cx.listener(|this, _ev, _w, cx| this.stop(cx)))
                .into_any_element()
        } else if self.preparing {
            // 读选区、识别图片只要一小会儿，这时还不能发下一条
            Button::new("chat-prepare")
                .outline()
                .small()
                .icon(IconName::LoaderCircle)
                .label("准备中…")
                .disabled(true)
                .into_any_element()
        } else {
            Button::new("chat-send")
                .primary()
                .small()
                .icon(IconName::Send)
                .label("发送")
                .disabled(nothing_to_send)
                .on_click(cx.listener(|this, _ev, _w, _cx| this.send_requested = true))
                .into_any_element()
        };
        // 粘贴进来的图片、文件作为附件；纯文字照常交给输入框
        let page = cx.entity();
        v_flex()
            .w_full()
            .gap_1()
            // 底部留白比四周小一点：下面那行（提示、模型名、发送）是整块里最矮的一行，不用占那么高
            .pt_2()
            .px_2()
            .pb_1p5()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .when(theme.shadow, |this| {
                this.shadow(vec![BoxShadow {
                    color: hsla(0., 0., 0., 0.06),
                    offset: point(px(0.), px(1.)),
                    blur_radius: px(3.),
                    spread_radius: px(0.),
                    inset: false,
                }])
            })
            .children(self.render_attachment_strip(cx))
            .child(
                div()
                    .w_full()
                    .h(px(76.))
                    .child(
                        Textarea::new(&self.input)
                            .appearance(false)
                            .size_full()
                            .on_paste(move |item: &ClipboardItem, _window, cx| {
                                cx.update_entity(&page, |page: &mut Self, cx| page.paste(item, cx))
                            }),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap_3()
                    .px_2()
                    // 附件类的三个按钮在这一行的最左边，然后是「新对话」（还没有对话时是灰的）
                    .child(
                        Button::new("chat-shot")
                            .ghost()
                            .compact()
                            .icon(IconName::Camera)
                            .label("截图")
                            .disabled(capturing)
                            .on_click(cx.listener(|this, _ev, window, cx| this.capture_screen(window, cx))),
                    )
                    .child(
                        Button::new("chat-region")
                            .ghost()
                            .compact()
                            .icon(IconName::Crop)
                            .label("选区")
                            .disabled(capturing)
                            .on_click(cx.listener(|this, _ev, window, cx| this.pick_region(window, cx))),
                    )
                    .child(
                        Button::new("chat-attach")
                            .ghost()
                            .compact()
                            .icon(IconName::Paperclip)
                            .label("附件")
                            .on_click(cx.listener(|this, _ev, _w, cx| this.pick_files(cx))),
                    )
                    .child(
                        Button::new("chat-new")
                            .ghost()
                            .compact()
                            .icon(IconName::Plus)
                            .label("新对话")
                            .disabled(self.entries.is_empty())
                            .on_click(cx.listener(|this, _ev, _w, cx| this.new_conversation(cx))),
                    )
                    // 这一行不显示「Enter 发送」之类的操作提示；中间撑开，让模型名和发送靠右
                    .child(div().flex_1())
                    // 模型名放在发送按钮前面，一眼能看到这句话会交给谁；纯文字，不带底色
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(self.model_label()),
                    )
                    .child(button),
            )
            .into_any_element()
    }

    /// 输入框上方的附件栏：还没发出去的附件（图片是缩略图，其它是「图标 + 文件名」）和框选的区域。
    /// 什么都没有时返回空。
    fn render_attachment_strip(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.attachments.is_empty() && self.region.is_none() && !self.capturing {
            return None;
        }
        let theme = cx.theme().clone();
        let mut row = h_flex().w_full().flex_wrap().gap_2().pb_1();
        if let Some((_, _, w, h)) = self.region {
            row = row.child(
                h_flex()
                    .gap_1p5()
                    .pl_2()
                    .pr_0p5()
                    .py_0p5()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.border)
                    .text_xs()
                    .child(Icon::new(IconName::Crop).size_3p5().text_color(theme.muted_foreground))
                    .child(div().text_color(theme.foreground).child(format!("选区 · {w}×{h}")))
                    .child(
                        Button::new("chat-region-clear")
                            .ghost()
                            .compact()
                            .icon(IconName::X)
                            .on_click(cx.listener(|this, _ev, _w, cx| this.clear_region(cx))),
                    ),
            );
        }
        for (index, attachment) in self.attachments.iter().enumerate() {
            row = row.child(self.render_chip(index, attachment, cx));
        }
        let hint = if self.capturing {
            Some("正在截图或选区，按 Esc 取消…")
        } else if self.region.is_some() {
            Some("发送时会带上这块区域当前的内容")
        } else {
            None
        };
        if let Some(hint) = hint {
            row = row.child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(hint.to_string()),
            );
        }
        Some(row.into_any_element())
    }

    /// 附件栏里的一个附件。图片是方形缩略图，其它是带图标的小块；右上角有去掉它的按钮。
    fn render_chip(&self, index: usize, attachment: &Attachment, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let remove = cx.listener(move |this, _ev, _w, cx| this.remove_attachment(index, cx));
        let close = Button::new(("chat-attach-remove", index as u64))
            .ghost()
            .compact()
            .icon(IconName::X)
            .on_click(remove);
        if attachment.artifact.kind == ArtifactKind::Image {
            let picture = match self.previews.get(attachment.path()) {
                Some(Preview::Image(preview)) => img(Arc::clone(preview))
                    .size_full()
                    .object_fit(ObjectFit::Cover)
                    .into_any_element(),
                _ => div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(Icon::new(IconName::Image).size_4().text_color(theme.muted_foreground))
                    .into_any_element(),
            };
            return div()
                .id(("chat-attach", index as u64))
                .relative()
                .size(px(CHIP_EDGE))
                .flex_none()
                .rounded_md()
                .overflow_hidden()
                .border_1()
                .border_color(theme.border)
                .bg(theme.muted)
                .child(picture)
                .child(div().absolute().top_0().right_0().child(close))
                .into_any_element();
        }
        let icon = match attachment.artifact.kind {
            ArtifactKind::Audio => IconName::Music,
            _ => IconName::File,
        };
        h_flex()
            .id(("chat-attach", index as u64))
            .max_w(px(260.))
            .gap_1p5()
            .pl_2()
            .pr_0p5()
            .py_0p5()
            .rounded_md()
            .border_1()
            .border_color(theme.border)
            .text_xs()
            .child(Icon::new(icon).size_3p5().text_color(theme.muted_foreground))
            .child(div().min_w_0().truncate().text_color(theme.foreground).child(attachment.label().to_string()))
            .child(close)
            .into_any_element()
    }
}

fn config_mtime() -> Option<SystemTime> {
    // 接口配置在设置文件里；主题、线程数这些改动也会动这个文件，多读一次配置不算什么
    crate::settings::settings_mtime()
}

/// 调试开关 `MIAOCR_HOVER_CARD=消息序号,产出序号[;…]`：让这几张卡片一直按「鼠标停在卡片上」画。
/// 给脚本截图用：测试窗口弹出来时真实的鼠标可能正落在里面，合成的鼠标移动靠不住。
fn forced_hover() -> Option<Vec<(usize, usize)>> {
    static FORCED: std::sync::OnceLock<Option<Vec<(usize, usize)>>> = std::sync::OnceLock::new();
    FORCED
        .get_or_init(|| {
            let list = std::env::var("MIAOCR_HOVER_CARD")
                .ok()?
                .split(';')
                .filter_map(|item| {
                    let (entry, n) = item.split_once(',')?;
                    Some((entry.trim().parse().ok()?, n.trim().parse().ok()?))
                })
                .collect::<Vec<_>>();
            (!list.is_empty()).then_some(list)
        })
        .clone()
}

/// 附件和选区用的识别引擎：设置里选的那一个。
fn current_backend() -> BackendType {
    crate::settings::AppSettings::load()
        .selected_backend
        .map(|name| crate::pages::ocr::backend_from_name(&name))
        .unwrap_or_else(crate::pages::ocr::default_backend)
}

/// 在常驻线程上识别一张图片。
async fn ocr_image(jobs: &Sender<OcrJob>, image: image::DynamicImage) -> Result<String, String> {
    let (tx, rx) = smol::channel::bounded(1);
    jobs.send(OcrJob::ImageOcr {
        image,
        backend: current_backend(),
        resp: tx,
    })
    .map_err(|_| "识别线程不可用".to_string())?;
    match rx.recv().await {
        Ok(Ok(text)) => Ok(text),
        Ok(Err(e)) => Err(format!("{e:#}")),
        Err(_) => Err("识别线程已退出".to_string()),
    }
}

/// 读一块选区此刻的内容：截图存进会话的附件目录，再识别出文字。哪一步没成都记在 `error` 里，
/// 这一轮照样能发。
async fn read_region(jobs: &Sender<OcrJob>, region: Region, session: Option<&str>) -> RegionSnapshot {
    let mut snapshot = RegionSnapshot {
        region,
        image: None,
        error: None,
    };
    let image = match crate::capture::capture_region(jobs, region).await {
        Ok(image) => image,
        Err(e) => {
            snapshot.error = Some(e);
            return snapshot;
        }
    };
    match session {
        Some(session) => {
            let data_dir = crate::settings::data_dir();
            let name = format!("选区-{}", paths::now_local().clock());
            let saved = match paths::unused_path_in(&paths::attachment_dir_in(&data_dir, session), &name, "png") {
                Ok(path) => crate::images::save_png(&image, &path)
                    .map(|_| path)
                    .map_err(|e| e.to_string()),
                Err(e) => Err(e.to_string()),
            };
            match saved {
                Ok(path) => {
                    let mut shot = Attachment::new(
                        ArtifactKind::Image,
                        path,
                        format!("选区 · {}×{}", image.width(), image.height()),
                    );
                    shot.artifact.width = Some(image.width());
                    shot.artifact.height = Some(image.height());
                    shot.bytes = std::fs::metadata(shot.path()).map(|meta| meta.len()).unwrap_or(0);
                    snapshot.image = Some(shot);
                }
                Err(e) => snapshot.error = Some(format!("选区的画面存不下来：{e}")),
            }
        }
        None => snapshot.error = Some("会话还没有开始，存不下这一刻的画面".to_string()),
    }
    // 识别不出来（引擎没装好）就不带识别文字，模型会知道
    let ocr = ocr_image(jobs, image).await.ok();
    if let Some(shot) = snapshot.image.as_mut() {
        shot.ocr = ocr;
    }
    snapshot
}

/// 发送前把附件准备好：没识别过的图片识别一遍，文本类文件读出内容。
async fn prepare_attachment(jobs: &Sender<OcrJob>, attachment: &mut Attachment) {
    let path = attachment.path().to_path_buf();
    match attachment.artifact.kind {
        ArtifactKind::Image if attachment.ocr.is_none() => {
            let decoded = smol::unblock(move || crate::images::load_image(&path)).await;
            if let Ok(image) = decoded {
                if let Ok(text) = ocr_image(jobs, image).await {
                    attachment.ocr = Some(text);
                }
            }
        }
        ArtifactKind::File if attachment.text.is_none() && agent_bridge::is_text_file(&path) => {
            if let Ok(text) = smol::unblock(move || read_text_file(&path)).await {
                attachment.text = Some(text);
            }
        }
        _ => {}
    }
}

/// 文本类文件的内容：按 UTF-8 尽力解码，最多读 1 MB（够两万个字）。
fn read_text_file(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    const LIMIT: u64 = 1024 * 1024;
    let mut bytes = Vec::new();
    std::fs::File::open(path)?.take(LIMIT).read_to_end(&mut bytes)?;
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if bytes.len() as u64 == LIMIT {
        // 可能截在某个字的中间：末尾的替换字符去掉
        while text.ends_with('\u{FFFD}') {
            text.pop();
        }
    }
    Ok(text)
}

/// 把会话文件里的记录重放成消息列表：和对话进行时一条一条插进去的结果一样
///（工具行插在「正在思考」那条前面，回答到了换掉它）。返回（条目，最后一轮是不是没有答完）。
/// 文件已经不在的产出不带回来。
fn replay(records: &[Record]) -> (Vec<Entry>, bool) {
    let mut entries: Vec<Entry> = Vec::new();
    // 有一轮开着：用户的话记下了，回答还没到。「正在思考」那条排在最后
    let mut open = false;
    for record in records {
        match record {
            Record::Meta { .. } | Record::History { .. } | Record::Region { .. } => {}
            Record::User { text, attachments } => {
                // 上一轮没答完（程序中途被关）就又来了一句：先把那一轮收掉
                finish_turn(&mut entries, &mut open, Entry::Notice(UNFINISHED.to_string()));
                entries.push(Entry::User {
                    text: text.clone(),
                    // 文件已经不存在的附件不带回来
                    attachments: attachments
                        .iter()
                        .filter(|attachment| attachment.path().exists())
                        .cloned()
                        .collect(),
                });
                entries.push(Entry::Assistant {
                    text: String::new(),
                    pending: true,
                });
                open = true;
            }
            Record::ToolCall { name, detail } => {
                if !open {
                    continue;
                }
                let at = entries.len() - 1;
                entries.insert(
                    at,
                    Entry::Tool {
                        name: name.clone(),
                        detail: detail.clone(),
                        state: ToolState::Running,
                        artifacts: Vec::new(),
                    },
                );
            }
            Record::ToolResult { name, state, artifacts } => {
                for entry in entries.iter_mut().rev() {
                    if let Entry::Tool { name: n, state: current, artifacts: slot, .. } = entry {
                        if n == name && *current == ToolState::Running {
                            *current = ToolState::from(*state);
                            *slot = artifacts
                                .iter()
                                .filter(|artifact| artifact.path.exists())
                                .cloned()
                                .collect();
                            break;
                        }
                    }
                }
            }
            Record::Assistant { text } => finish_turn(
                &mut entries,
                &mut open,
                Entry::Assistant {
                    text: text.clone(),
                    pending: false,
                },
            ),
            Record::Notice { kind, text } => finish_turn(
                &mut entries,
                &mut open,
                match kind {
                    NoticeKind::Stopped => Entry::Notice(text.clone()),
                    NoticeKind::Error => Entry::Error(text.clone()),
                },
            ),
        }
    }
    let unfinished = open;
    if open {
        finish_turn(&mut entries, &mut open, Entry::Notice(UNFINISHED.to_string()));
    }
    // 没等到结果的工具调用（程序中途被关）标成已停止
    for entry in &mut entries {
        if let Entry::Tool { state, .. } = entry {
            if *state == ToolState::Running {
                *state = ToolState::Stopped;
            }
        }
    }
    (entries, unfinished)
}

/// 一轮结束：开着的这一轮里「正在思考」的那条换成 `replacement`。
fn finish_turn(entries: &mut [Entry], open: &mut bool, replacement: Entry) {
    if *open {
        if let Some(last) = entries.last_mut() {
            *last = replacement;
        }
    }
    *open = false;
}

#[cfg(test)]
mod tests {
    // 这个模块 glob 引入了 gpui_kit：测试模块只导入要用的，不能 `use super::*`（gpui 的 `test` 宏会盖掉 `#[test]`）
    use super::{replay, Entry, ToolState, UNFINISHED};
    use crate::session::{NoticeKind, Record, ToolEnd};
    use agent::{Artifact, ArtifactKind};
    use std::path::PathBuf;

    fn user(text: &str) -> Record {
        Record::User {
            text: text.into(),
            attachments: Vec::new(),
        }
    }

    fn assistant(text: &str) -> Record {
        Record::Assistant { text: text.into() }
    }

    fn tool(name: &str) -> Record {
        Record::ToolCall {
            name: name.into(),
            detail: String::new(),
        }
    }

    fn result(name: &str, state: ToolEnd, artifacts: Vec<Artifact>) -> Record {
        Record::ToolResult {
            name: name.into(),
            state,
            artifacts,
        }
    }

    /// 答完的一轮：用户的话、工具行、回答各就各位；文件已经不在的产出不带回来
    #[test]
    fn replay_rebuilds_a_finished_conversation() {
        let keep = std::env::temp_dir().join(format!("miaocr-replay-{}.png", std::process::id()));
        std::fs::write(&keep, b"png").unwrap();
        let gone = PathBuf::from("Z:/miaocr/不存在的产出.wav");
        assert!(!gone.exists());
        let records = vec![
            Record::Meta {
                version: 1,
                id: "20261217-154102".into(),
                created: String::new(),
                model: "m".into(),
            },
            user("把「你好」读出来"),
            tool("app_tts"),
            result(
                "app_tts",
                ToolEnd::Done,
                vec![
                    Artifact {
                        path: keep.clone(),
                        ..Artifact::default()
                    },
                    Artifact {
                        path: gone.clone(),
                        ..Artifact::default()
                    },
                ],
            ),
            assistant("读好了。"),
            Record::History {
                messages: vec![],
                full: false,
            },
            user("再来一次"),
            Record::Notice {
                kind: NoticeKind::Stopped,
                text: "已停止".into(),
            },
        ];
        let (entries, unfinished) = replay(&records);
        assert!(!unfinished);
        assert_eq!(entries.len(), 5);
        assert!(matches!(&entries[0], Entry::User { text, .. } if text == "把「你好」读出来"));
        match &entries[1] {
            Entry::Tool { name, state, artifacts, .. } => {
                assert_eq!(name, "app_tts");
                assert_eq!(*state, ToolState::Done);
                assert_eq!(artifacts.len(), 1, "文件不在的那个不带回来");
                assert_eq!(artifacts[0].path, keep);
            }
            other => panic!("第二项应该是工具行：{other:?}"),
        }
        assert!(matches!(&entries[2], Entry::Assistant { text, pending: false } if text == "读好了。"));
        assert!(matches!(&entries[3], Entry::User { text, .. } if text == "再来一次"));
        assert!(matches!(&entries[4], Entry::Notice(text) if text == "已停止"));
        let _ = std::fs::remove_file(&keep);
    }

    /// 程序在回答之前被关：没等到结果的工具标成已停止，最后补一句说明
    #[test]
    fn replay_closes_a_turn_cut_off_by_a_shutdown() {
        let records = vec![
            user("第一问"),
            tool("screenshot"),
            tool("ocr_read"),
            result("ocr_read", ToolEnd::Done, vec![]),
        ];
        let (entries, unfinished) = replay(&records);
        assert!(unfinished);
        assert_eq!(entries.len(), 4);
        assert!(matches!(&entries[1], Entry::Tool { state: ToolState::Stopped, .. }), "截图没有等到结果");
        assert!(matches!(&entries[2], Entry::Tool { state: ToolState::Done, .. }), "结果配到同名的那一条上");
        assert!(matches!(&entries[3], Entry::Notice(text) if text == UNFINISHED));
    }

    /// 被关之后又接着聊过：前面那一轮收掉，后面的照常
    #[test]
    fn replay_handles_a_turn_followed_by_later_ones() {
        let records = vec![
            user("第一问"),
            tool("app_tts"),
            user("第二问"),
            assistant("第二答"),
            user("第三问"),
            Record::Notice {
                kind: NoticeKind::Error,
                text: "接口返回 401".into(),
            },
        ];
        let (entries, unfinished) = replay(&records);
        assert!(!unfinished);
        assert_eq!(entries.len(), 7);
        assert!(matches!(&entries[1], Entry::Tool { state: ToolState::Stopped, .. }));
        assert!(matches!(&entries[2], Entry::Notice(text) if text == UNFINISHED));
        assert!(matches!(&entries[3], Entry::User { text, .. } if text == "第二问"));
        assert!(matches!(&entries[4], Entry::Assistant { text, pending: false } if text == "第二答"));
        assert!(matches!(&entries[5], Entry::User { text, .. } if text == "第三问"));
        assert!(matches!(&entries[6], Entry::Error(text) if text == "接口返回 401"));
    }

    /// 用户消息带的附件跟着消息回来；文件已经不在的不带；选区记录不产生消息
    #[test]
    fn replay_brings_attachments_back_with_their_message() {
        let keep = std::env::temp_dir().join(format!("miaocr-replay-attach-{}.png", std::process::id()));
        std::fs::write(&keep, b"png").unwrap();
        let gone = PathBuf::from("Z:/miaocr/不存在的附件.pdf");
        let mut shot = crate::agent_bridge::Attachment::new(ArtifactKind::Image, keep.clone(), "截图-181520.png");
        shot.ocr = Some("文件  编辑".into());
        let pdf = crate::agent_bridge::Attachment::new(ArtifactKind::File, gone.clone(), "说明.pdf");
        let records = vec![
            Record::Region {
                region: Some((0, 0, 800, 600)),
            },
            Record::User {
                text: "这两份材料说了什么".into(),
                attachments: vec![shot.clone(), pdf],
            },
            assistant("第一份是一张截图。"),
        ];
        let (entries, unfinished) = replay(&records);
        assert!(!unfinished);
        assert_eq!(entries.len(), 2);
        match &entries[0] {
            Entry::User { text, attachments } => {
                assert_eq!(text, "这两份材料说了什么");
                assert_eq!(attachments.len(), 1, "文件不在的附件不带回来");
                assert_eq!(attachments[0], shot);
            }
            other => panic!("第一项应该是用户消息：{other:?}"),
        }
        assert!(matches!(&entries[1], Entry::Assistant { text, pending: false } if text == "第一份是一张截图。"));
        let _ = std::fs::remove_file(&keep);
    }
}

/// 工具行上显示的名字：应用工具显示应用的中文名（「语音合成」），基础工具也换成中文；
/// 不认识的照原样显示。
fn tool_label(name: &str) -> String {
    if let Some(app) = apps::all()
        .iter()
        .find(|app| tools::tool_name(app.meta().id) == name)
    {
        return app.meta().name.to_string();
    }
    match name {
        "screenshot" => "截屏",
        "ocr_read" => "屏幕识字",
        "clipboard_read" => "读剪贴板",
        "clipboard_write" => "写剪贴板",
        "file_read" => "读文件",
        "file_write" => "写文件",
        "mouse_click" => "点击",
        "keyboard_type" => "输入文字",
        "scroll" => "滚动",
        "web_fetch" => "抓取网页",
        other => other,
    }
    .to_string()
}

impl Render for ChatPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 播放出错时要弹通知，得有窗口句柄
        self.window = Some(window.window_handle());
        if std::mem::take(&mut self.send_requested) && !self.busy && !self.preparing && !self.capturing {
            // 只有附件、或者只框了选区，没写文字也能发
            let text = self.input.read(cx).value().trim().to_string();
            if !text.is_empty() || !self.attachments.is_empty() || self.region.is_some() {
                self.submit(text, cx);
            }
        }
        if std::mem::take(&mut self.clear_input) {
            self.input
                .update(cx, |state, cx| state.set_value(String::new(), window, cx));
        }

        let theme = cx.theme().clone();

        // 页面顶上不放标题、说明和按钮：这一页只有对话和输入框
        let mut list = v_flex()
            .w_full()
            .max_w(px(LIST_WIDTH))
            .mx_auto()
            .gap_3()
            .pt_4()
            .pb_3();
        if self.entries.is_empty() {
            list = list.child(self.render_empty(cx));
        } else {
            if !self.configured() {
                list = list.child(self.render_setup_banner(cx));
            }
            for (index, entry) in self.entries.iter().enumerate() {
                list = list.child(self.render_entry(index, entry, cx));
            }
        }
        let composer = self.render_composer(cx);

        // 新消息到了就滚到最底下
        if std::mem::take(&mut self.follow_tail) {
            self.scroll
                .set_offset(point(px(0.), px(f32::NEG_INFINITY)));
        }

        let dragging = self.drag_over.is_some_and(|t| t.elapsed() < DRAG_OVER);
        div()
            .id("chat-page")
            .size_full()
            .flex()
            .flex_col()
            .when(dragging, |this| this.bg(theme.accent))
            .on_drag_move(cx.listener(
                |this, _ev: &DragMoveEvent<ExternalPaths>, _w, cx| {
                    this.drag_over = Some(Instant::now());
                    cx.notify();
                },
            ))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _w, cx| this.drop_files(paths, cx)))
            .child(self.render_scroller(list))
            .child(div().flex_none().px_5().pb_5().child(composer))
    }
}

impl ChatPage {
    /// 消息列表的滚动区域：占标题栏和输入框之间的全部高度，内容超出就滚动，右边是组件的滚动条。
    ///
    /// 没有用组件的 `overflow_y_scrollbar()`：它会把传进去的元素当成「被滚动的内容」，另外建一个
    /// 滚动区域并用它自己的句柄——页面这边的 `self.scroll` 就挂错了地方，`set_offset` 滚不动它
    /// （回复短、内容不溢出时看不出来）。这里照它的结构搭，滚动区域直接用自己的句柄。
    fn render_scroller(&self, list: Div) -> impl IntoElement {
        let area = div()
            .id("chat-scroll")
            .size_full()
            .flex()
            .flex_col()
            .track_scroll(&self.scroll.clone())
            .overflow_y_scroll()
            // 内容按自身高度排（至少铺满），这样才会超出滚动区域、才滚得起来
            .child(div().flex_none().min_h_full().px_5().child(list));
        div()
            .flex_1()
            .min_h_0()
            .relative()
            .flex()
            .flex_col()
            .child(area)
            .child(div().absolute().inset_0().child(
                Scrollbar::new(&self.scroll)
                    .id("chat-scrollbar")
                    .axis(ScrollbarAxis::Vertical)
                    .viewport_from_layout(),
            ))
    }
}
