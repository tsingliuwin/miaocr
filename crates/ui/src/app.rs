//! 工作台根视图：标题栏 + 侧栏导航 + 当前路由的页面 + 状态条。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::Sender;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::sidebar::{Sidebar, SidebarGroup, SidebarMenuItem, SidebarToggleButton};
use gpui_kit::component::status_bar::StatusBar;
use gpui_kit::component::theme::{ActiveTheme, Theme, ThemeMode};
use gpui_kit::component::{Icon, TitleBar};
use gpui_kit::*;
use smol::Timer;

use apps::{AppId, Category};
use modelhub::{PackCategory, PackStatus};

use crate::home::HomePage;
use crate::icons::icon_for;
use crate::logging::tlog;
use crate::models_page::ModelsPage;
use crate::ocr_worker::OcrJob;
use crate::pages::asr::{AsrPage, ASR_APP_ID};
use crate::pages::chat::{ChatPage, CHAT_PAGE_ID};
use crate::pages::compose::live::{LiveCaptionPage, CAPTION_APP_ID};
use crate::pages::compose::translate::{TranslatePage, TRANSLATE_APP_ID};
use crate::pages::ocr::OcrPage;
use crate::pages::tool::ToolPage;
use crate::pages::tts::{TtsPage, TTS_APP_ID};
use crate::settings::{AppSettings, ThemeSetting};
use crate::tray::{self, Hotkey, TrayAction};
use crate::settings_page::SettingsPage;
use crate::win_top;

/// 根视图的弱引用：结果浮窗这种不在主窗口里的界面要借它跳转页面。
static SHELL: std::sync::Mutex<Option<WeakEntity<AppShell>>> = std::sync::Mutex::new(None);

/// 有专用页面的应用：文字识别（引擎选择、实时选区）、语音识别、语音合成、
/// 截图翻译朗读（流水线）、实时字幕。其余应用都走通用工作台。
const SPECIAL_PAGES: &[&str] = &[
    OCR_APP_ID,
    ASR_APP_ID,
    TTS_APP_ID,
    TRANSLATE_APP_ID,
    CAPTION_APP_ID,
];
pub const OCR_APP_ID: &str = "ocr";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    Home,
    Tool(AppId),
    /// 「问 AI」对话页。
    Chat,
    Models,
    Settings,
}

pub struct AppShell {
    pub(crate) settings: Entity<AppSettings>,
    route: Route,
    sidebar_collapsed: bool,
    topmost: bool,
    home: Entity<HomePage>,
    ocr: Entity<OcrPage>,
    asr: Entity<AsrPage>,
    tts: Entity<TtsPage>,
    translate: Entity<TranslatePage>,
    live: Entity<LiveCaptionPage>,
    chat: Entity<ChatPage>,
    tools: HashMap<AppId, Entity<ToolPage>>,
    models: Entity<ModelsPage>,
    settings_page: Entity<SettingsPage>,
    /// 上次看到的模型中心版本号，变了才重绘状态条。
    hub_version: u64,
    tick_count: u32,
    /// 主窗口。缩到托盘之后要靠它把窗口叫回来，截图识别也在它的页面里发起。
    window: AnyWindowHandle,
    /// 结果浮窗要不要抢焦点（`--no-focus` 启动时不抢）。
    popup_focus: bool,
    /// 已经交给托盘线程的快捷键；设置变了才重新注册。
    hotkey_applied: Option<Hotkey>,
    /// 状态条右侧临时显示的一句话（快捷键注册失败之类）。
    notice: Option<(String, std::time::Instant)>,
}

/// 按设置切换主题。
pub(crate) fn apply_theme(setting: ThemeSetting, window: &mut Window, cx: &mut App) {
    match setting {
        ThemeSetting::System => Theme::sync_system_appearance(Some(window), cx),
        ThemeSetting::Light => Theme::change(ThemeMode::Light, Some(window), cx),
        ThemeSetting::Dark => Theme::change(ThemeMode::Dark, Some(window), cx),
    }
}

impl AppShell {
    /// `window` 用来创建带输入框的子页面（设置页）。
    pub fn new(
        window: &mut Window,
        jobs: Sender<OcrJob>,
        settings: Entity<AppSettings>,
        start_route: Route,
        cx: &mut Context<Self>,
    ) -> Self {
        let sidebar_collapsed = settings.read(cx).sidebar_collapsed;
        let home = cx.new(|cx| HomePage::new(settings.clone(), cx));
        let ocr = cx.new(|cx| OcrPage::new(jobs.clone(), settings.clone(), cx));
        let asr = cx.new(|cx| AsrPage::new(settings.clone(), cx));
        let tts = cx.new(|cx| TtsPage::new(window, settings.clone(), cx));
        let translate = cx
            .new(|cx| TranslatePage::new(jobs.clone(), settings.clone(), window, cx));
        let live = cx.new(|cx| LiveCaptionPage::new(settings.clone(), cx));
        let chat = cx.new(|cx| ChatPage::new(window, cx));
        let models = cx.new(|_| ModelsPage::new(settings.clone()));
        let settings_page = cx.new(|cx| SettingsPage::new(window, settings.clone(), cx));

        let mut tools = HashMap::new();
        for app in apps::all().iter() {
            if SPECIAL_PAGES.contains(&app.meta().id) {
                continue;
            }
            let page = cx
                .new(|cx| ToolPage::new(app.as_ref(), jobs.clone(), settings.clone(), window, cx));
            tools.insert(app.meta().id, page);
        }

        let popup_focus = !std::env::args().any(|a| a == "--no-focus");
        let mut shell = Self {
            settings: settings.clone(),
            route: Route::Home,
            sidebar_collapsed,
            topmost: false,
            home,
            ocr,
            asr,
            tts,
            translate,
            live,
            chat,
            tools,
            models,
            settings_page,
            hub_version: modelhub::version(),
            tick_count: 0,
            window: window.window_handle(),
            popup_focus,
            hotkey_applied: None,
            notice: None,
        };
        let weak = cx.entity().downgrade();
        shell.home.update(cx, |home, _| home.attach_shell(weak.clone()));
        shell.ocr.update(cx, |page, _| page.attach_shell(weak.clone()));
        shell.chat.update(cx, |page, _| page.attach_shell(weak));
        *SHELL.lock().unwrap_or_else(|e| e.into_inner()) = Some(cx.entity().downgrade());
        // 托盘图标和全局快捷键。`--no-tray` 关掉它（调试脚本用，免得抢走用户自己那份程序的快捷键）
        if std::env::args().any(|a| a == "--no-tray") {
            tlog("tray: --no-tray，不启动托盘");
        } else {
            let hotkey = settings.read(cx).hotkey();
            if tray::start(hotkey) {
                shell.hotkey_applied = hotkey;
            }
        }
        sync_external_config();
        shell.route = start_route;

        // 轮询模型中心：有变化才重绘；顺带每 5 秒对照一次磁盘。
        cx.spawn(async move |this, cx| loop {
            Timer::after(std::time::Duration::from_millis(300)).await;
            if this.update(cx, |this, cx| this.tick(cx)).is_err() {
                break;
            }
        })
        .detach();
        shell
    }

    fn tick(&mut self, cx: &mut Context<Self>) {
        self.tick_count = self.tick_count.wrapping_add(1);
        if self.tick_count % 17 == 0 {
            modelhub::refresh();
            sync_external_config();
        }
        self.pump_tray(cx);
        if self.notice.as_ref().is_some_and(|(_, at)| at.elapsed() > std::time::Duration::from_secs(8)) {
            self.notice = None;
            cx.notify();
        }
        let version = modelhub::version();
        if version == self.hub_version {
            return;
        }
        // 模型中心有变化（下载进度、安装完成）。子页面各有自己的缓存视图，
        // 父视图重绘不会带着它们重绘，所以要逐个通知。
        self.hub_version = version;
        self.home.update(cx, |_, cx| cx.notify());
        self.ocr.update(cx, |_, cx| cx.notify());
        self.asr.update(cx, |_, cx| cx.notify());
        self.tts.update(cx, |_, cx| cx.notify());
        self.translate.update(cx, |_, cx| cx.notify());
        self.live.update(cx, |_, cx| cx.notify());
        self.models.update(cx, |_, cx| cx.notify());
        for page in self.tools.values() {
            page.update(cx, |_, cx| cx.notify());
        }
        cx.notify();
    }

    pub(crate) fn navigate(&mut self, route: Route, cx: &mut Context<Self>) {
        if self.route != route {
            tlog(&format!("navigate: {}", route_label(&route)));
            self.route = route;
        }
        cx.notify();
    }

    /// 把一组文件交给能处理它们的应用。图片优先交给当前所在的应用页
    /// （它接受图片的话），否则交给文字识别；音频交给语音识别，文本交给语音合成。
    pub(crate) fn open_files(&mut self, files: Vec<PathBuf>, cx: &mut Context<Self>) {
        let (images, others): (Vec<PathBuf>, Vec<PathBuf>) = files
            .into_iter()
            .partition(|p| crate::images::file_kind(p) == crate::images::FileKind::Image);
        let (audio_files, others): (Vec<PathBuf>, Vec<PathBuf>) = others
            .into_iter()
            .partition(|p| crate::images::file_kind(p) == crate::images::FileKind::Audio);
        if !audio_files.is_empty() {
            self.asr
                .update(cx, |page, cx| page.add_paths(audio_files, cx));
            self.navigate(Route::Tool(ASR_APP_ID), cx);
        }
        if !images.is_empty() {
            // 正停在截图翻译朗读页：图片交给它
            if let Route::Tool(id) = &self.route {
                if *id == TRANSLATE_APP_ID {
                    self.translate.update(cx, |page, cx| {
                        use crate::workbench::ImageInput as _;
                        page.receive_paths(images, cx)
                    });
                    return;
                }
            }
            let current_tool = match &self.route {
                Route::Tool(id) if *id != OCR_APP_ID => self
                    .tools
                    .get(*id)
                    .filter(|page| page.read(cx).accepts_images())
                    .cloned(),
                _ => None,
            };
            match current_tool {
                Some(page) => page.update(cx, |page, cx| {
                    use crate::workbench::ImageInput as _;
                    page.receive_paths(images, cx)
                }),
                None => {
                    self.ocr.update(cx, |page, cx| page.add_paths(images, cx));
                    self.navigate(Route::Tool(OCR_APP_ID), cx);
                }
            }
        }
        // 文本文件交给语音合成（载入文字框）
        let (texts, others): (Vec<PathBuf>, Vec<PathBuf>) = others.into_iter().partition(|p| {
            matches!(
                p.extension()
                    .and_then(|ext| ext.to_str())
                    .map(|ext| ext.to_ascii_lowercase())
                    .as_deref(),
                Some("txt" | "md")
            )
        });
        if let Some(path) = texts.first().cloned() {
            self.tts
                .update(cx, |page, cx| page.open_text_file(path, cx));
            self.navigate(Route::Tool(TTS_APP_ID), cx);
        }
        if !others.is_empty() {
            tlog(&format!(
                "open_files: {} 个文件暂时没有对应的应用，已忽略",
                others.len()
            ));
        }
    }

    pub(crate) fn open_image(
        &mut self,
        image: image::DynamicImage,
        label: &str,
        cx: &mut Context<Self>,
    ) {
        self.ocr
            .update(cx, |page, cx| page.add_image(image, label, cx));
        self.navigate(Route::Tool(OCR_APP_ID), cx);
    }

    /// 去「问 AI」对话页；`text` 是要附上的识别文字（没有就只是跳过去）。
    pub(crate) fn ask_ai(&mut self, text: Option<String>, cx: &mut Context<Self>) {
        self.chat.update(cx, |page, cx| page.set_context(text, cx));
        self.navigate(Route::Chat, cx);
    }

    /// 跳到文字识别页并开始截图选区。
    pub(crate) fn start_capture(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.navigate(Route::Tool(OCR_APP_ID), cx);
        self.ocr
            .update(cx, |page, cx| page.start_select(window, cx));
    }

    /// 托盘和快捷键那边的动作；快捷键设置变了就重新注册。
    fn pump_tray(&mut self, cx: &mut Context<Self>) {
        for action in tray::take_actions() {
            match action {
                TrayAction::Show => self.reveal(cx),
                TrayAction::Snip => self.snip(cx),
                TrayAction::Quit => {
                    tlog("tray: 从托盘退出");
                    tray::stop();
                    // shutdown 收掉窗口和退出回调，quit 才真正结束消息循环
                    cx.shutdown();
                    cx.quit();
                    return;
                }
                TrayAction::HotkeyError(message) => {
                    tlog(&format!("tray: {message}"));
                    self.notice = Some((message, std::time::Instant::now()));
                }
            }
        }
        let wanted = self.settings.read(cx).hotkey();
        if wanted != self.hotkey_applied && tray::running() {
            tray::set_hotkey(wanted);
            self.hotkey_applied = wanted;
            tlog(&format!("tray: 快捷键改为 {}", wanted.map(|hotkey| hotkey.to_string()).unwrap_or_else(|| "不启用".into())));
        }
    }

    /// 把主窗口叫到前台（缩到托盘之后，或者从结果浮窗跳回来）。
    pub(crate) fn reveal(&mut self, cx: &mut Context<Self>) {
        let _ = self.window.update(cx, |_, window, cx| {
            if !win_top::is_hidden(window) {
                window.activate_window();
                return;
            }
            // 藏着的这段时间 gpui 收不到鼠标事件，各元素缓存的悬停状态停在藏之前；
            // 按鼠标现在的真实位置补一次，否则关闭按钮会按悬停色画（见 win_top::refresh_hover），
            // 然后让下一帧用补过的状态重画
            win_top::refresh_hover(window, cx);
            window.refresh();
            // 交换链里留着的那一帧还是藏之前的样子，直接显示会先闪一下旧画面：
            // 先让 DWM 不合成这个窗口，等新的一帧提交了再露出来（见 win_top::cloak）
            let cloaked = win_top::cloak(window, true);
            win_top::unhide(window);
            window.activate_window();
            if !cloaked {
                return;
            }
            // 等新的一帧画完、提交之后再撤掉 cloak。`on_next_frame` 的回调在一帧的开头跑，
            // 所以在第一个回调里再注册一个，它要等这一帧提交之后才轮到。
            //
            // 这两步必须放在最后：gpui 处理帧请求时先把已注册的回调取出来再执行，而上面的
            // `unhide` / `activate_window` 会在本次更新途中同步触发一次取帧，那次取帧更新不了
            // 正被借用的 App，取出来的回调就丢了——窗口会一直 cloak 到兜底定时器把它放开。
            window.on_next_frame(|window, _| {
                window.on_next_frame(|window, _| {
                    win_top::cloak(window, false);
                });
            });
            // 兜底：帧回调万一丢了或者一直不来，也不能让窗口一直露不出来
            let handle = window.window_handle();
            cx.spawn(async move |cx| {
                Timer::after(std::time::Duration::from_millis(300)).await;
                let _ = handle.update(cx, |_, window, _| win_top::cloak(window, false));
            })
            .detach();
        });
    }

    /// 把主窗口叫到前台，再去「问 AI」。`text` 是要附上的识别文字。
    pub(crate) fn reveal_and_ask_ai(&mut self, text: Option<String>, cx: &mut Context<Self>) {
        // 先跳页面、后叫回窗口：`reveal` 要把帧回调注册在本次更新的最后（原因见它的注释）
        self.ask_ai(text, cx);
        self.reveal(cx);
    }

    /// 截图识别：框选一块屏幕，识别后在选区旁弹出结果。
    /// 托盘菜单和全局快捷键走这条流程，主窗口缩在托盘里时也能用。
    pub(crate) fn snip(&mut self, cx: &mut Context<Self>) {
        let ocr = self.ocr.clone();
        let focus = self.popup_focus;
        let _ = self.window.update(cx, move |_, window, cx| {
            ocr.update(cx, |page, cx| page.start_snip(window, cx, focus))
        });
    }

    fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.sidebar_collapsed = !self.sidebar_collapsed;
        let collapsed = self.sidebar_collapsed;
        self.settings.update(cx, |s, _| {
            s.sidebar_collapsed = collapsed;
            s.save();
        });
        cx.notify();
    }

    fn toggle_topmost(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let want = !self.topmost;
        if win_top::apply_topmost(window, want) {
            self.topmost = want;
        }
        cx.notify();
    }

    fn cycle_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = match self.settings.read(cx).theme() {
            ThemeSetting::System => ThemeSetting::Light,
            ThemeSetting::Light => ThemeSetting::Dark,
            ThemeSetting::Dark => ThemeSetting::System,
        };
        tlog(&format!("cycle_theme: {}", next.label()));
        apply_theme(next, window, cx);
        self.settings.update(cx, |s, _| {
            s.set_theme(next);
            s.save();
        });
        cx.notify();
    }

    /// 统一标题栏：整条可拖拽，children 里的交互按钮依然能收到点击
    /// （GPUI 会先派发 NC 鼠标事件），右端由 TitleBar 自动接窗口控件。
    fn render_title_bar(&self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let entity = cx.entity();
        let fg = cx.theme().foreground;
        let muted = cx.theme().muted_foreground;

        let left = h_flex()
            .gap_2()
            .child(titlebar_clickable(
                SidebarToggleButton::new()
                    .collapsed(self.sidebar_collapsed)
                    .accessibility_label("折叠或展开侧栏")
                    .on_click({
                        let e = entity.clone();
                        move |_ev, _w, cx| e.update(cx, |s, cx| s.toggle_sidebar(cx))
                    }),
            ))
            .child(div().text_sm().text_color(fg).child("喵Agent"))
            .child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child(self.page_subtitle()),
            );

        let theme_icon = match self.settings.read(cx).theme() {
            ThemeSetting::System => IconName::Contrast,
            ThemeSetting::Light => IconName::Sun,
            ThemeSetting::Dark => IconName::Moon,
        };
        let pin_icon = if self.topmost {
            IconName::PinOff
        } else {
            IconName::Pin
        };
        let right = titlebar_clickable(
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(
                    Button::new("titlebar-theme")
                        .ghost()
                        .compact()
                        .icon(theme_icon)
                        .tooltip("切换主题：跟随系统 / 浅色 / 深色")
                        .on_click({
                            let e = entity.clone();
                            move |_ev, window, cx| e.update(cx, |s, cx| s.cycle_theme(window, cx))
                        }),
                )
                .child(
                    Button::new("titlebar-pin")
                        .ghost()
                        .compact()
                        .icon(pin_icon)
                        .tooltip(if self.topmost {
                            "取消置顶"
                        } else {
                            "置顶"
                        })
                        .on_click({
                            let e = entity.clone();
                            move |_ev, window, cx| {
                                e.update(cx, |s, cx| s.toggle_topmost(window, cx))
                            }
                        }),
                ),
        );

        TitleBar::new().child(left).child(right)
    }

    fn page_subtitle(&self) -> String {
        match &self.route {
            Route::Home => "本地小模型工具箱".to_string(),
            Route::Tool(id) => apps::get(id)
                .map(|a| a.meta().name.to_string())
                .unwrap_or_default(),
            Route::Chat => "问 AI".to_string(),
            Route::Models => "模型下载与管理".to_string(),
            Route::Settings => "偏好设置".to_string(),
        }
    }

    fn nav_item(
        &self,
        id: &'static str,
        label: &'static str,
        icon: IconName,
        route: Route,
        cx: &mut Context<Self>,
    ) -> SidebarMenuItem {
        let entity = cx.entity();
        SidebarMenuItem::new(label)
            .id(id)
            .icon(Icon::new(icon))
            .active(self.route == route)
            .on_click(move |_ev, _w, cx| {
                entity.update(cx, |shell, cx| shell.navigate(route.clone(), cx));
            })
    }

    /// 侧栏只放导航：品牌在标题栏，运行时信息在状态条，这里不再重复。
    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let collapsed = self.sidebar_collapsed;

        let mut sidebar = Sidebar::new("main-sidebar")
            .collapsible(true)
            .collapsed(collapsed)
            .w(px(224.))
            .child(SidebarGroup::new("").child(self.nav_item(
                "home",
                "首页",
                IconName::House,
                Route::Home,
                cx,
            )));
        for category in [Category::Vision, Category::Audio, Category::Composite] {
            let items: Vec<SidebarMenuItem> = apps::by_category(category)
                .into_iter()
                .map(|app| {
                    let meta = app.meta();
                    self.nav_item(
                        meta.id,
                        meta.name,
                        icon_for(meta.icon),
                        Route::Tool(meta.id),
                        cx,
                    )
                })
                .collect();
            if !items.is_empty() {
                sidebar = sidebar.child(SidebarGroup::new(category.label()).children(items));
            }
        }

        sidebar
            .child(
                SidebarGroup::new("智能助手").child(self.nav_item(
                    CHAT_PAGE_ID,
                    "问 AI",
                    IconName::Sparkles,
                    Route::Chat,
                    cx,
                )),
            )
            .child(
            SidebarGroup::new("管理")
                .child(self.nav_item("models", "模型管理", IconName::Package, Route::Models, cx))
                .child(self.nav_item("settings", "设置", IconName::Settings, Route::Settings, cx)),
        )
    }

    fn render_route(&self) -> AnyElement {
        match &self.route {
            Route::Home => self.home.clone().into_any_element(),
            Route::Tool(id) if *id == OCR_APP_ID => self.ocr.clone().into_any_element(),
            Route::Tool(id) if *id == ASR_APP_ID => self.asr.clone().into_any_element(),
            Route::Tool(id) if *id == TTS_APP_ID => self.tts.clone().into_any_element(),
            Route::Tool(id) if *id == TRANSLATE_APP_ID => {
                self.translate.clone().into_any_element()
            }
            Route::Tool(id) if *id == CAPTION_APP_ID => self.live.clone().into_any_element(),
            Route::Chat => self.chat.clone().into_any_element(),
            Route::Tool(id) => match self.tools.get(*id) {
                Some(page) => page.clone().into_any_element(),
                None => div().p_6().child("这个应用还没有页面").into_any_element(),
            },
            Route::Models => self.models.clone().into_any_element(),
            Route::Settings => self.settings_page.clone().into_any_element(),
        }
    }

    fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let hover_bg = theme.accent;
        let entity = cx.entity();

        let snapshots = modelhub::snapshots();
        let mut left = h_flex().gap_2();
        for (idx, category) in modelhub::categories().into_iter().enumerate() {
            let packs: Vec<_> = snapshots
                .iter()
                .filter(|s| s.pack.category == category)
                .collect();
            // 音频引擎开发时就在 exe 旁边、发布时随包带着，不以模型中心的记录为准
            let (label, color) = if category == PackCategory::Engine && audio::engine_available() {
                (category.label().to_string(), theme.success)
            } else {
                category_summary(category, &packs, cx)
            };
            let chip = h_flex()
                .gap_1p5()
                .px_2()
                .py_0p5()
                .rounded_md()
                .cursor_pointer()
                .id(("status-category", idx))
                .child(div().size(px(7.)).rounded_full().bg(color))
                .child(div().child(label));
            let chip = chip.hover(|s| s.bg(hover_bg)).on_click({
                let e = entity.clone();
                move |_ev, _w, cx| e.update(cx, |shell, cx| shell.navigate(Route::Models, cx))
            });
            left = left.child(chip);
        }

        let downloading = snapshots.iter().find_map(|s| match &s.status {
            PackStatus::Downloading {
                done,
                total,
                speed_bps,
                file,
                ..
            } => Some((*done, *total, *speed_bps, file.clone())),
            _ => None,
        });
        if let Some((done, total, speed_bps, file)) = downloading {
            let bar = Progress::new("status-download")
                .value(if total > 0 {
                    done as f32 / total as f32
                } else {
                    0.0
                })
                .w(px(90.));
            left = left.child(
                h_flex()
                    .gap_2()
                    .child(bar)
                    .child(div().text_xs().child(format!(
                        "{} · {}/s",
                        short_file(&file),
                        modelhub::format_bytes(speed_bps)
                    ))),
            );
        }

        let mut right = h_flex().gap_3();
        if let Some((message, _)) = &self.notice {
            right = right
                .child(div().text_xs().text_color(theme.danger).child(message.clone()));
        }
        let right = right
            .child(format!(
                "{} · {} 线程",
                match infer::device() {
                    infer::Device::Gpu => "GPU",
                    _ => "CPU",
                },
                infer::threads()
            ))
            .child(format!(
                "已加载 {}",
                modelhub::format_bytes(infer::SessionCache::global().loaded_bytes())
            ))
            .child(concat!("v", env!("CARGO_PKG_VERSION")));

        StatusBar::new().left(left).right(right)
    }
}

impl AppShell {
    /// 根视图（主窗口还在时才有）。给主窗口之外的界面用：结果浮窗要靠它跳转页面。
    pub(crate) fn global() -> Option<Entity<AppShell>> {
        SHELL
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().and_then(WeakEntity::upgrade))
    }
}

impl Drop for AppShell {
    fn drop(&mut self) {
        // 主窗口关掉了：不管进程还留不留，托盘图标都收掉
        tray::stop();
    }
}

impl Render for AppShell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(cx.theme().background)
            .child(self.render_title_bar(window, cx))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(self.render_sidebar(cx))
                    .child(div().flex_1().min_w_0().h_full().child(self.render_route())),
            )
            .child(self.render_status_bar(cx))
    }
}

/// 标题栏内可点击元素的「防拖拽护罩」：在冒泡到 TitleBar 的拖拽逻辑之前
/// 吃掉鼠标按下事件，保证 click 能走完（Button 自身不阻断冒泡）。
pub(crate) fn titlebar_clickable(child: impl IntoElement) -> Div {
    div()
        .flex()
        .items_center()
        .child(child)
        .on_mouse_down(MouseButton::Left, |_, window, cx| {
            window.prevent_default();
            cx.stop_propagation();
        })
}

/// 把「问 AI」的接口配置和结果保存目录同步给应用层和工具箱：
/// 启动时调用一次，之后隔几秒对一次，设置页改了就能生效。
fn sync_external_config() {
    let config = crate::settings::AgentConfig::load();
    apps::set_llm_config(apps::LlmConfig {
        base_url: config.base_url,
        api_key: config.api_key,
        model: config.model,
    });
    tools::set_output_dir(crate::settings::AppSettings::load().output_dir());
}

/// 横向弹性容器。
pub(crate) fn h_flex() -> Div {
    div().flex().flex_row().items_center()
}

/// 纵向弹性容器。
pub(crate) fn v_flex() -> Div {
    div().flex().flex_col()
}

fn route_label(route: &Route) -> &'static str {
    match route {
        Route::Home => "首页",
        Route::Tool(id) => apps::get(id).map(|a| a.meta().name).unwrap_or(id),
        Route::Chat => "问 AI",
        Route::Models => "模型管理",
        Route::Settings => "设置",
    }
}

fn short_file(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// 一个类别下所有模型包的汇总状态：显示文字与状态点颜色。
fn category_summary(
    category: PackCategory,
    packs: &[&modelhub::PackSnapshot],
    cx: &App,
) -> (String, Hsla) {
    let theme = cx.theme();
    let label = category.label();
    if packs.is_empty() {
        return (label.to_string(), theme.muted_foreground);
    }
    if packs.iter().all(|p| p.status.is_ready()) {
        return (label.to_string(), theme.success);
    }
    if let Some((done, total)) = packs.iter().find_map(|p| match &p.status {
        PackStatus::Downloading { done, total, .. } => Some((*done, *total)),
        _ => None,
    }) {
        let pct = if total > 0 {
            (done as f32 / total as f32 * 100.0) as u32
        } else {
            0
        };
        return (format!("{label} 下载中 {pct}%"), theme.primary);
    }
    if packs
        .iter()
        .any(|p| matches!(p.status, PackStatus::Failed(_)))
    {
        return (format!("{label} 下载失败"), theme.danger);
    }
    let ready = packs.iter().filter(|p| p.status.is_ready()).count();
    let text = if ready == 0 {
        format!("{label} 未下载")
    } else {
        format!("{label} {ready}/{}", packs.len())
    };
    (text, theme.warning)
}
