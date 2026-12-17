//! 首页：「问 AI」对话页，消息列表加一个输入框。
//!
//! 程序启动就在这一页：用户直接对话，模型去调用各个本地小模型。模型能调用工具箱里的全部工具
//!（截屏、OCR、剪贴板，以及应用注册表里的每一个应用 `app_<id>`）。途中的工具调用逐条显示，
//! 可以随时停。对话在后台线程上跑（`agent_bridge::chat_turn`），界面线程只收事件。
//! 把文件拖到这一页上，会交给能处理它的工具页（和以前首页的投放区一样）。

use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use gpui_kit::assets::IconName;
use gpui_kit::component::bubble::{Bubble, BubbleVariant};
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::empty::{Empty, EmptyDescription, EmptyHeader, EmptyMedia, EmptyTitle};
use gpui_kit::component::input::{InputEvent, Textarea, TextareaState};
use gpui_kit::component::message::{Message, MessageAlignment, MessageContent};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::theme::ActiveTheme;
use gpui_kit::component::{Disableable as _, Icon, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use llm::ChatMessage;
use smol::Timer;

use crate::agent_bridge::{self, AgentContext, ChatEvent};
use crate::app::{h_flex, v_flex, AppShell};
use crate::logging::tlog;
use crate::settings::AgentConfig;

/// 轮询间隔：看一眼接口设置文件有没有改。
const TICK: Duration = Duration::from_millis(500);
/// 消息列表的最大宽度。
const LIST_WIDTH: f32 = 840.;
/// 拖着文件在页面上方时的高亮，这么久没有新的拖动事件就收掉（拖离时没有事件）。
const DRAG_OVER: Duration = Duration::from_millis(400);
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
}

/// 消息列表里的一条。
#[derive(Debug, Clone)]
enum Entry {
    User(String),
    Assistant { text: String, pending: bool },
    Tool {
        name: String,
        detail: String,
        state: ToolState,
    },
    Notice(String),
    Error(String),
}

pub struct ChatPage {
    shell: Option<WeakEntity<AppShell>>,
    input: Entity<TextareaState>,
    /// 消息列表的滚动条句柄，用来在新消息到达时滚到底。
    entries: Vec<Entry>,
    scroll: ScrollHandle,
    /// 交给模型的会话历史（不含系统提示词）。
    history: Vec<ChatMessage>,
    busy: bool,
    cancel: Arc<AtomicBool>,
    config: AgentConfig,
    /// 接口设置文件的修改时间，变了就重新读。
    config_mtime: Option<SystemTime>,
    /// 从文字识别页附上来的识别文字。
    context: Option<String>,
    /// 下一次渲染时滚到最底下、清空输入框。
    follow_tail: bool,
    clear_input: bool,
    /// 回车按下之后记一下，渲染时再读输入框（那时才能安全地读、也才拿得到窗口）。
    send_requested: bool,
    /// 第几轮对话。新一轮开始后，上一轮线程迟到的事件一律丢弃。
    turn: u64,
    /// 最近一次有文件拖过页面的时间。
    drag_over: Option<Instant>,
}

impl ChatPage {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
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
                // 输入框聚焦 / 失焦时外框要换边框色，跟着重画
                if matches!(event, InputEvent::Focus | InputEvent::Blur) {
                    cx.notify();
                }
            },
        )
        .detach();
        let config = AgentConfig::load();
        let page = Self {
            shell: None,
            input,
            scroll: ScrollHandle::new(),
            entries: Vec::new(),
            history: Vec::new(),
            busy: false,
            cancel: Arc::new(AtomicBool::new(false)),
            config_mtime: config_mtime(),
            config,
            context: None,
            follow_tail: false,
            clear_input: false,
            send_requested: false,
            turn: 0,
            drag_over: None,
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

    /// 附上一段识别文字作为这一轮对话的上下文；传 `None` 取消。
    pub(crate) fn set_context(&mut self, text: Option<String>, cx: &mut Context<Self>) {
        self.context = text.filter(|t| !t.trim().is_empty());
        cx.notify();
    }

    /// 发送一条消息：输入框里的，或者点示例填进来的。
    pub(crate) fn submit(&mut self, text: String, cx: &mut Context<Self>) {
        let text = text.trim().to_string();
        if self.busy || text.is_empty() {
            return;
        }
        self.tick(cx);
        self.clear_input = true;
        self.follow_tail = true;
        self.entries.push(Entry::User(text.clone()));
        self.entries.push(Entry::Assistant {
            text: String::new(),
            pending: true,
        });

        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Arc::clone(&cancel);
        self.busy = true;
        self.turn += 1;
        let turn = self.turn;
        let config = self.config.clone();
        // 历史用克隆：这一轮失败时界面上的旧对话还留着，下一轮照样能接着问
        let history = self.history.clone();
        let context = self.context.clone();
        let (tx, rx) = smol::channel::unbounded::<ChatEvent>();
        let spawned = std::thread::Builder::new().name("app-chat".into()).spawn(move || {
            let ctx = context.map(|ocr_text| AgentContext {
                ocr_text,
                ..AgentContext::default()
            });
            let mut finished = false;
            let _ = std::panic::catch_unwind(AssertUnwindSafe(|| {
                agent_bridge::chat_turn(&config, ctx.as_ref(), &text, history, cancel, tx.clone());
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
            self.entries.push(Entry::Error(format!("无法启动对话线程：{e}")));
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
                        name,
                        detail,
                        state: ToolState::Running,
                    },
                );
            }
            ChatEvent::ToolResult { name, ok } => {
                let state = if ok { ToolState::Done } else { ToolState::Failed };
                // 改最后一条同名的、还在跑的记录
                for entry in self.entries.iter_mut().rev() {
                    if let Entry::Tool { name: n, state: current, .. } = entry {
                        if n == &name && *current == ToolState::Running {
                            *current = state;
                            break;
                        }
                    }
                }
            }
            ChatEvent::Finished { answer, stopped } => {
                self.busy = false;
                if let Some(Entry::Assistant { pending, .. }) = self.entries.last_mut() {
                    if *pending {
                        let replacement = match answer {
                            Ok((text, history)) => {
                                self.history = history;
                                let text = if text.trim().is_empty() {
                                    "（模型没有返回内容）".to_string()
                                } else {
                                    text
                                };
                                Some(Entry::Assistant { text, pending: false })
                            }
                            Err(message) => Some(if stopped {
                                Entry::Notice(message)
                            } else {
                                Entry::Error(message)
                            }),
                        };
                        if let Some(replacement) = replacement {
                            *self.entries.last_mut().expect("刚才看过有元素") = replacement;
                        }
                    }
                }
            }
        }
        self.follow_tail = true;
        cx.notify();
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            self.cancel.store(true, Ordering::SeqCst);
            cx.notify();
        }
    }

    fn new_conversation(&mut self, cx: &mut Context<Self>) {
        self.cancel.store(true, Ordering::SeqCst);
        self.entries.clear();
        self.history.clear();
        self.context = None;
        self.busy = false;
        // 还在跑的那一轮之后发出的事件都作废
        self.turn += 1;
        self.clear_input = false;
        self.send_requested = false;
        cx.notify();
    }

    fn detach_context(&mut self, cx: &mut Context<Self>) {
        self.context = None;
        cx.notify();
    }

    /// 拖进来的文件交给能处理它们的工具页：图片去文字识别、音频去语音识别……
    fn drop_files(&mut self, paths: &ExternalPaths, cx: &mut Context<Self>) {
        self.drag_over = None;
        let files = paths.paths().to_vec();
        if !files.is_empty() {
            self.with_shell(cx, |shell, cx| shell.open_files(files, cx));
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

    fn render_header_right(&self, cx: &mut Context<Self>) -> AnyElement {
        h_flex()
            .gap_2()
            .child(
                Button::new("chat-new")
                    .outline()
                    .compact()
                    .icon(IconName::Plus)
                    .label("新对话")
                    .disabled(self.entries.is_empty() && self.context.is_none())
                    .on_click(cx.listener(|this, _ev, _w, cx| this.new_conversation(cx))),
            )
            .into_any_element()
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

    fn render_context_banner(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let chars = self
            .context
            .as_deref()
            .map(|t| t.chars().count())
            .unwrap_or(0);
        h_flex()
            .w_full()
            .justify_center()
            .child(
                h_flex()
                    .gap_2()
                    .p_1p5()
                    .px_3()
                    .rounded_full()
                    .border_1()
                    .border_color(theme.border)
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(Icon::new(IconName::ScanText).size_3())
                    .child(format!("已附上识别文字（{chars} 字），提问时会一起交给模型"))
                    .child(
                        div()
                            .id("chat-detach")
                            .cursor_pointer()
                            .child(Icon::new(IconName::X).size_3())
                            .on_click(cx.listener(|this, _ev, _w, cx| this.detach_context(cx))),
                    ),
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

    fn render_entry(&self, index: usize, entry: &Entry, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let id = ("chat-entry", index as u64);
        match entry {
            Entry::User(text) => Message::new()
                .id(id)
                .alignment(MessageAlignment::End)
                .content(
                    MessageContent::new().bubble(
                        Bubble::new()
                            .with_variant(BubbleVariant::Filled)
                            .child(text.clone()),
                    ),
                )
                .into_any_element(),
            Entry::Assistant { text, pending } => {
                let bubble = if *pending {
                    Bubble::new().with_variant(BubbleVariant::Muted).child(
                        h_flex()
                            .gap_2()
                            .child(Icon::new(IconName::LoaderCircle).size_4())
                            .child("正在思考…"),
                    )
                } else {
                    Bubble::new()
                        .with_variant(BubbleVariant::Outline)
                        .child(text.clone())
                };
                Message::new()
                    .id(id)
                    .content(MessageContent::new().bubble(bubble))
                    .into_any_element()
            }
            Entry::Tool { name, detail, state } => {
                let (icon, color, label) = match state {
                    ToolState::Running => (IconName::Wrench, theme.primary, "调用中"),
                    ToolState::Done => (IconName::CircleCheck, theme.success, "完成"),
                    ToolState::Failed => (IconName::CircleX, theme.danger, "失败"),
                };
                h_flex()
                    .max_w(px(560.))
                    .gap_2()
                    .px_3()
                    .py_1p5()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.border)
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(Icon::new(icon).size_3p5().text_color(color))
                    .child(div().flex_none().text_color(theme.foreground).child(name.clone()))
                    .child(div().flex_1().min_w_0().truncate().child(detail.clone()))
                    .child(div().flex_none().text_color(color).child(label))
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

    /// 底部的输入框。外层这层就是输入框本身：和页面同色的底、圆角、细边框，聚焦时边框换成主色；
    /// 里面的文本区不带自己的边框和底色（原先灰色卡片里再套一个白框，显得又厚又灰）。
    fn render_composer(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let focused = self.input.read(cx).focus_handle(cx).is_focused(window);
        let busy = self.busy;
        let stopping = busy && self.cancel.load(Ordering::SeqCst);
        let button: AnyElement = if busy {
            Button::new("chat-stop")
                .outline()
                .small()
                .icon(IconName::Square)
                .label(if stopping { "正在停止…" } else { "停止" })
                .disabled(stopping)
                .on_click(cx.listener(|this, _ev, _w, cx| this.stop(cx)))
                .into_any_element()
        } else {
            Button::new("chat-send")
                .primary()
                .small()
                .icon(IconName::Send)
                .label("发送")
                .on_click(cx.listener(|this, _ev, _w, _cx| this.send_requested = true))
                .into_any_element()
        };
        v_flex()
            .w_full()
            .gap_1()
            // 底部留白比四周小一点：下面那行（提示、模型名、发送）是整块里最矮的一行，不用占那么高
            .pt_2()
            .px_2()
            .pb_1p5()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(if focused {
                theme.primary
            } else {
                theme.border
            })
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
            .child(
                div()
                    .w_full()
                    .h(px(76.))
                    .child(Textarea::new(&self.input).appearance(false).size_full()),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap_3()
                    .px_2()
                    .child(div().flex_1().text_xs().text_color(theme.muted_foreground).child(
                        "Enter 发送 · Shift+Enter 换行",
                    ))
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
}

fn config_mtime() -> Option<SystemTime> {
    std::fs::metadata(crate::settings::data_dir().join("agent_config.json")).and_then(|m| m.modified()).ok()
}

impl Render for ChatPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.send_requested) && !self.busy {
            let text = self.input.read(cx).value().trim().to_string();
            if !text.is_empty() {
                self.submit(text, cx);
            }
        }
        if std::mem::take(&mut self.clear_input) {
            self.input
                .update(cx, |state, cx| state.set_value(String::new(), window, cx));
        }

        // 页面顶上不放标题和说明，只留右侧的几个操作
        let toolbar = h_flex()
            .w_full()
            .justify_end()
            .child(self.render_header_right(cx));
        let theme = cx.theme().clone();

        let mut list = v_flex().w_full().max_w(px(LIST_WIDTH)).mx_auto().gap_3().py_2();
        if self.entries.is_empty() {
            list = list.child(self.render_empty(cx));
        } else {
            if !self.configured() {
                list = list.child(self.render_setup_banner(cx));
            }
            if self.context.is_some() {
                list = list.child(self.render_context_banner(cx));
            }
            for (index, entry) in self.entries.iter().enumerate() {
                list = list.child(self.render_entry(index, entry, cx));
            }
        }
        let composer = self.render_composer(window, cx);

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
            .child(div().flex_none().px_5().pt_3().pb_1().child(toolbar))
            .child(
                div()
                    .id("chat-scroll")
                    .flex_1()
                    .min_h_0()
                    .px_5()
                    .track_scroll(&self.scroll.clone())
                    
                    .overflow_y_scrollbar()
                    .child(list),
            )
            .child(div().flex_none().px_5().pb_5().child(composer))
    }
}
