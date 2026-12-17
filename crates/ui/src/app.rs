//! 工作台根视图：标题栏 + 侧栏导航（通到窗口底，底部是品牌区）+ 当前路由的页面。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::Sender;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::sidebar::{
    Sidebar, SidebarGroup, SidebarItem, SidebarMenu, SidebarMenuItem, SidebarToggleButton,
};
use gpui_kit::component::theme::{ActiveTheme, Theme, ThemeMode};
use gpui_kit::component::{Collapsible, Icon, TitleBar, WindowExt as _};
use gpui_kit::*;
use smol::Timer;

use apps::{AppId, Category};

use crate::icons::icon_for;
use crate::logging::tlog;
use crate::models_page::ModelsPage;
use crate::ocr_worker::OcrJob;
use crate::pages::asr::{AsrPage, ASR_APP_ID};
use crate::pages::chat::ChatPage;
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
    Models,
}

/// 侧栏里的一块：带标题的分组，或者不带标题的菜单。
/// `Sidebar` 要求所有子项是同一种类型，而首页要单独成一个菜单（不套分组，免得上头空出一行标题），所以包一层。
#[derive(Clone)]
enum SidebarBlock {
    Group(SidebarGroup<SidebarMenuItem>),
    Menu(SidebarMenu),
}

impl Collapsible for SidebarBlock {
    fn is_collapsed(&self) -> bool {
        match self {
            Self::Group(group) => group.is_collapsed(),
            Self::Menu(menu) => menu.is_collapsed(),
        }
    }

    fn collapsed(self, collapsed: bool) -> Self {
        match self {
            Self::Group(group) => Self::Group(group.collapsed(collapsed)),
            Self::Menu(menu) => Self::Menu(menu.collapsed(collapsed)),
        }
    }
}

impl SidebarItem for SidebarBlock {
    fn render(
        self,
        id: impl Into<ElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> impl IntoElement {
        match self {
            Self::Group(group) => group.render(id, window, cx).into_any_element(),
            Self::Menu(menu) => menu.render(id, window, cx).into_any_element(),
        }
    }
}

pub struct AppShell {
    pub(crate) settings: Entity<AppSettings>,
    route: Route,
    sidebar_collapsed: bool,
    pub(crate) topmost: bool,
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
        };
        let weak = cx.entity().downgrade();
        shell.ocr.update(cx, |page, _| page.attach_shell(weak.clone()));
        shell.chat.update(cx, |page, _| page.attach_shell(weak.clone()));
        shell
            .settings_page
            .update(cx, |page, _| page.attach_shell(weak.clone()));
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
        let version = modelhub::version();
        if version == self.hub_version {
            return;
        }
        // 模型中心有变化（下载进度、安装完成）。子页面各有自己的缓存视图，
        // 父视图重绘不会带着它们重绘，所以要逐个通知。
        self.hub_version = version;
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

    /// 打开设置弹窗（先显示第一页）。设置不占侧栏的位置，也不占用页面。
    pub(crate) fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        SettingsPage::open(&self.settings_page, window, cx);
    }

    /// 去首页（对话页）；`text` 是要附上的识别文字（没有就只是跳过去）。
    pub(crate) fn ask_ai(&mut self, text: Option<String>, cx: &mut Context<Self>) {
        self.chat.update(cx, |page, cx| page.set_context(text, cx));
        self.navigate(Route::Home, cx);
    }

    /// 调试用（启动参数 `--ask`）：去首页，把这句话直接发出去。
    pub(crate) fn ask_and_send(&mut self, text: String, cx: &mut Context<Self>) {
        self.navigate(Route::Home, cx);
        self.chat.update(cx, |page, cx| page.submit(text, cx));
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
                    self.toast_error(message, cx);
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

    pub(crate) fn toggle_topmost(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let want = !self.topmost;
        if win_top::apply_topmost(window, want) {
            self.topmost = want;
        }
        // 设置弹窗里的置顶开关跟着变
        self.settings_page
            .update(cx, |page, _| page.set_topmost(self.topmost));
        cx.notify();
    }

    /// 标题栏的主题按钮只在深色 / 浅色之间切换；「跟随系统」只在设置里选。
    /// 当前是「跟随系统」时，按实际显示的颜色决定切到哪一个。
    fn toggle_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = if cx.theme().is_dark() {
            ThemeSetting::Light
        } else {
            ThemeSetting::Dark
        };
        tlog(&format!("toggle_theme: {}", next.label()));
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
        let chrome = chrome_bg(cx);

        // 左边只放折叠按钮和产品名：当前在哪一页，侧栏的高亮和页面自己的页头已经说明了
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
            .child(div().text_sm().text_color(fg).child("喵Agent"));

        // 图标表示现在的明暗：深色时是月亮，点了切到浅色
        let theme_icon = if cx.theme().is_dark() {
            IconName::Moon
        } else {
            IconName::Sun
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
                    Button::new("titlebar-settings")
                        .ghost()
                        .compact()
                        .icon(IconName::Settings)
                        .tooltip("设置")
                        .on_click({
                            let e = entity.clone();
                            move |_ev, window, cx| {
                                e.update(cx, |s, cx| s.open_settings(window, cx))
                            }
                        }),
                )
                .child(
                    Button::new("titlebar-theme")
                        .ghost()
                        .compact()
                        .icon(theme_icon)
                        .tooltip("切换深色 / 浅色")
                        .on_click({
                            let e = entity.clone();
                            move |_ev, window, cx| e.update(cx, |s, cx| s.toggle_theme(window, cx))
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

        TitleBar::new()
            .border_b_0()
            .bg(chrome)
            .child(left)
            .child(right)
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
            // 组件只在展开时把导航项限定成 28 像素高，折叠后是由内边距撑开的 30 像素；
            // 两种状态统一成 28，切换时图标不会忽大忽小
            .h_7()
            .active(self.route == route)
            .on_click(move |_ev, _w, cx| {
                entity.update(cx, |shell, cx| shell.navigate(route.clone(), cx));
            })
    }

    /// 侧栏放导航，底部留一条品牌区（现在只有版本号）。
    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let collapsed = self.sidebar_collapsed;

        let mut sidebar = Sidebar::new("main-sidebar")
            .collapsible(true)
            .collapsed(collapsed)
            .border_r_0()
            .bg(chrome_bg(cx))
            .w(px(180.));
        // 首页就是对话页：启动后直接跟模型聊，让它去调用各个工具。
        // 它单独放一个菜单、不套分组：分组即使没有标题也会占一行 32 像素，首页上方会空出一大块。
        let mut home = SidebarMenu::new().child(self.nav_item(
            "home",
            "首页",
            IconName::House,
            Route::Home,
            cx,
        ));
        // 折叠后组件会给侧栏内容多留 8 像素上边距（写死在组件里，改不了）；展开时在首页这个菜单上
        // 补同样的量，首页那一项在两种状态下位置一致。（侧栏自身的 padding 会被组件在渲染时清掉，
        // 所以只能加在菜单上。）
        if !collapsed {
            home = home.pt_2();
        }
        sidebar = sidebar.child(SidebarBlock::Menu(home));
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
                sidebar = sidebar.child(SidebarBlock::Group(
                    SidebarGroup::new(category.label()).children(items),
                ));
            }
        }

        let mut sidebar = sidebar.child(SidebarBlock::Group(
            SidebarGroup::new("管理")
                .child(self.nav_item("models", "模型管理", IconName::Package, Route::Models, cx)),
        ));
        // 底部的品牌区：现在只放版本号。折叠后侧栏只有 48 像素宽，放不下，就不显示这一区
        if !collapsed {
            let muted = cx.theme().muted_foreground;
            sidebar = sidebar.footer(
                // 左边距和导航项的图标对齐
                div()
                    .pl_2()
                    .text_xs()
                    .text_color(muted)
                    .child(concat!("v", env!("CARGO_PKG_VERSION"))),
            );
        }
        sidebar
    }

    fn render_route(&self) -> AnyElement {
        match &self.route {
            Route::Tool(id) if *id == OCR_APP_ID => self.ocr.clone().into_any_element(),
            Route::Tool(id) if *id == ASR_APP_ID => self.asr.clone().into_any_element(),
            Route::Tool(id) if *id == TTS_APP_ID => self.tts.clone().into_any_element(),
            Route::Tool(id) if *id == TRANSLATE_APP_ID => {
                self.translate.clone().into_any_element()
            }
            Route::Tool(id) if *id == CAPTION_APP_ID => self.live.clone().into_any_element(),
            Route::Home => self.chat.clone().into_any_element(),
            Route::Tool(id) => match self.tools.get(*id) {
                Some(page) => page.clone().into_any_element(),
                None => div().p_6().child("这个应用还没有页面").into_any_element(),
            },
            Route::Models => self.models.clone().into_any_element(),
        }
    }

    /// 快捷键注册失败这类一句话的提醒，用浮出的通知显示（几秒后自动消失），
    /// 不占状态条。同一种通知只留一条，新的替换旧的；主窗口不在了就只留日志。
    fn toast_error(&mut self, message: String, cx: &mut Context<Self>) {
        let _ = self.window.update(cx, |_, window, cx| {
            window.push_notification(Notification::error(message).id::<HotkeyNotice>(), cx);
        });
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
                    // 侧栏从标题栏下面一直通到窗口底；内容区下面不再有状态条
                    .child(self.render_sidebar(cx))
                    .child(div().flex_1().min_w_0().h_full().child(self.render_route())),
            )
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

/// 标题栏和侧栏共用的底色：比内容区深一档，靠它和内容区分隔（这两处不画边框线）。
pub(crate) fn chrome_bg(cx: &App) -> Hsla {
    if cx.theme().is_dark() {
        hsla(0., 0., 0.09, 1.)
    } else {
        hsla(0., 0., 0.961, 1.)
    }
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
        Route::Models => "模型管理",
    }
}

/// 快捷键出错的那类浮出通知：同一种只留一条，新的会替换旧的。
struct HotkeyNotice;
