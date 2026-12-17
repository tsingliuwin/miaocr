//! 设置：标题栏的设置图标打开的圆角弹窗。弹窗用 gpui-component 的 `Dialog`，里面是组件自带的
//! `Settings`：左侧是可以搜索的导航（只有页面，不折叠出分组的子项），右侧是分组后的设置项。改动即时保存到 `~/.miaocr/settings.json`
//!（模型接口存在 `agent_config.json`）。页面是 通用 / 模型 / 关于（快捷键在「通用」里）；项目主打本地模型，
//! 百度 AI Studio 那套云端 OCR 配置不在设置里（字段还留在 `settings.json` 里，供那个引擎继续用）。

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants, Toggle, ToggleGroup};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::setting::{
    RenderOptions, SelectIndex, SettingField, SettingGroup, SettingItem, SettingPage, Settings,
    SettingsState,
};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::theme::ActiveTheme;
use gpui_kit::component::{AxisExt as _, Icon, Sizable as _, WindowExt as _};
use gpui_kit::*;

use crate::app::{h_flex, AppShell};
use crate::logging::tlog;
use crate::settings::{AgentConfig, AppSettings, ThemeSetting};
use crate::tray;
use crate::workbench::threads_stepper;

/// 弹窗里内容区的高度。弹窗的高度由内容决定，要给它一个确定的高度，里面的页面才能滚动。
const CONTENT_HEIGHT: Pixels = px(560.);
/// 弹窗宽度。
const DIALOG_WIDTH: Pixels = px(860.);
/// 设置弹窗左侧导航的宽度（和主窗口的侧栏一样宽）。固定不动：组件会在导航和内容之间画一条拖拽分隔线，
/// 宽度固定了才盖得住。
const NAV_WIDTH: Pixels = px(180.);

pub struct SettingsPage {
    settings: Entity<AppSettings>,
    agent: AgentConfig,
    /// 左侧导航选中的页面和搜索词。
    state: Entity<SettingsState>,
    shell: Option<WeakEntity<AppShell>>,
    /// 主窗口现在是不是置顶。开关显示用；真正的状态在 `AppShell` 里。
    topmost: bool,
    input_api_key: Entity<InputState>,
    input_agent_model: Entity<InputState>,
    input_base_url: Entity<InputState>,
    input_output_dir: Entity<InputState>,
}

impl SettingsPage {
    pub fn new(
        window: &mut Window,
        settings: Entity<AppSettings>,
        cx: &mut Context<Self>,
    ) -> Self {
        let agent = AgentConfig::load();
        let s = settings.read(cx).clone();
        let input_api_key = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("sk-…")
                .default_value(agent.api_key.clone())
        });
        let input_agent_model = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("deepseek-chat")
                .default_value(agent.model.clone())
        });
        let input_base_url = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("https://api.deepseek.com")
                .default_value(agent.base_url.clone())
        });
        let input_output_dir = cx.new(|cx| {
            let shown = s
                .output_dir
                .clone()
                .unwrap_or_else(|| s.output_dir().display().to_string());
            InputState::new(window, cx).default_value(shown)
        });
        // 输入框一改就保存，设置里不用再放「保存」按钮
        for input in [&input_api_key, &input_agent_model, &input_base_url] {
            cx.subscribe(input, |this, _state, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.save_agent(cx);
                }
            })
            .detach();
        }
        Self {
            settings,
            agent,
            state: cx.new(|cx| SettingsState::new(window, cx)),
            shell: None,
            topmost: false,
            input_api_key,
            input_agent_model,
            input_base_url,
            input_output_dir,
        }
    }

    /// 记下主窗口的引用：窗口置顶的状态在它那里。这里只存句柄，不去读它——
    /// 这个方法是在主窗口实体的构造过程中调用的，那时候读它会 panic。
    pub(crate) fn attach_shell(&mut self, shell: WeakEntity<AppShell>) {
        self.shell = Some(shell);
    }

    /// 主窗口的置顶状态变了（标题栏的置顶按钮、或者弹窗里的开关），弹窗里的开关跟着变。
    pub(crate) fn set_topmost(&mut self, topmost: bool) {
        self.topmost = topmost;
    }

    /// 打开设置弹窗，先显示第一页。已经开着时就只翻回第一页。
    pub(crate) fn open(entity: &Entity<Self>, window: &mut Window, cx: &mut App) {
        entity.update(cx, |page, cx| page.select(cx));
        // 弹窗已经开着时只翻页，不再往上叠一层
        if window.has_active_dialog(cx) {
            return;
        }
        let page = entity.clone();
        window.open_dialog(cx, move |dialog, _window, cx| {
            let content = page.update(cx, |page, cx| page.element(cx));
            // 不用弹窗自带的标题行（它横跨整个弹窗，导航就通不了顶，右侧第一行就是页面名）。
            // 左、上、下的内边距归零，导航贴着弹窗的左上角一直到底；右侧内容照旧留 16 像素右边距，
            // 关闭按钮由组件定在右上角
            dialog
                .pl_0()
                .pt_0()
                .pb_0()
                .w(DIALOG_WIDTH)
                .child(content)
        });
    }

    fn select(&mut self, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| {
            state.set_selected_index(
                SelectIndex {
                    page_ix: 0,
                    group_ix: None,
                },
                cx,
            )
        });
    }

    /// 弹窗里的内容：左侧导航（通顶）和右侧的当前页，两栏靠底色区分、不画线。
    fn element(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let chrome = crate::app::chrome_bg(cx);
        // 导航用外壳那一档底色；左上、左下两个角跟着弹窗的圆角，不然灰底会从圆角里露出来
        let nav = StyleRefinement::default()
            .bg(chrome)
            .rounded_tl(theme.radius_lg)
            .rounded_bl(theme.radius_lg);
        div()
            .w_full()
            .h(CONTENT_HEIGHT)
            .relative()
            .child(
                Settings::new("app-settings")
                    .state(&self.state)
                    .sidebar_width(NAV_WIDTH)
                    .sidebar_size_range(NAV_WIDTH..NAV_WIDTH)
                    .sidebar_style(&nav)
                    .pages([self.general_page(cx), self.model_page(cx), self.about_page(cx)]),
            )
            // 组件在两栏之间画了一条 1 像素的拖拽分隔线（拖动时还有一个 3 像素宽的圆点），没有接口关掉。
            // 导航宽度固定后它的位置是确定的，用和两侧底色相同的细条盖住
            .child(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left(NAV_WIDTH - px(2.))
                    .w(px(3.))
                    .bg(chrome),
            )
            .child(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left(NAV_WIDTH + px(1.))
                    .w(px(1.))
                    .bg(theme.background),
            )
            .into_any_element()
    }

    // ── 各个页面 ────────────────────────────────────────────────────────────

    fn general_page(&self, cx: &mut Context<Self>) -> SettingPage {
        let entity = cx.entity();
        let settings = self.settings.clone();

        // 外观用分段按钮选：跟随系统 / 浅色 / 深色。换主题要带着窗口刷新，所以自己接点击
        let theme_item = SettingItem::new(
            "主题",
            SettingField::render({
                let entity = cx.entity();
                let settings = self.settings.clone();
                move |_options, _window, cx| {
                    let current = settings.read(cx).theme();
                    // 分组会接管每个按钮自己的点击回调，所以只能用分组级的回调判断点的是哪一项
                    const OPTIONS: [ThemeSetting; 3] = [
                        ThemeSetting::System,
                        ThemeSetting::Light,
                        ThemeSetting::Dark,
                    ];
                    ToggleGroup::new("settings-theme")
                        .segmented()
                        .single()
                        .child(
                            Toggle::new("theme-system")
                                .label("跟随系统")
                                .checked(current == ThemeSetting::System),
                        )
                        .child(
                            Toggle::new("theme-light")
                                .label("浅色")
                                .checked(current == ThemeSetting::Light),
                        )
                        .child(
                            Toggle::new("theme-dark")
                                .label("深色")
                                .checked(current == ThemeSetting::Dark),
                        )
                        .on_click({
                            let entity = entity.clone();
                            move |states: &Vec<bool>, window, cx| {
                                // single 模式下点已经选中的那一项会全部变成未选中，这时保持原样
                                if let Some(option) = states
                                    .iter()
                                    .position(|&on| on)
                                    .and_then(|ix| OPTIONS.get(ix).copied())
                                {
                                    entity.update(cx, |this, cx| this.set_theme(option, window, cx));
                                }
                            }
                        })
                }
            }),
        );

        // 置顶要动真实的窗口，所以用自己的开关；状态和标题栏的图钉是同一个
        let topmost_item = SettingItem::new(
            "窗口置顶",
            SettingField::render({
                let topmost = self.topmost;
                let shell = self.shell.clone();
                move |_options, _window, _cx| {
                    Switch::new("settings-topmost")
                        .checked(topmost)
                        .on_click({
                            let shell = shell.clone();
                            move |_checked, window, cx| {
                                if let Some(shell) = shell.as_ref().and_then(WeakEntity::upgrade) {
                                    shell.update(cx, |shell, cx| shell.toggle_topmost(window, cx));
                                }
                            }
                        })
                }
            }),
        )
        .description("总在其它窗口前面，和标题栏的图钉是同一个开关");

        let close_to_tray_item = SettingItem::new(
            "关闭窗口时缩到托盘",
            SettingField::switch(
                {
                    let settings = settings.clone();
                    move |cx| settings.read(cx).close_to_tray
                },
                {
                    let settings = settings.clone();
                    move |value, cx| {
                        settings.update(cx, |s, _| {
                            s.close_to_tray = value;
                            s.save();
                        });
                        cx.refresh_windows();
                    }
                },
            ),
        )
        .description("程序继续运行，右键托盘图标可以退出");

        let threads_item = SettingItem::render({
            let settings = settings.clone();
            move |_options, _window, cx| threads_stepper(&settings, "settings", cx)
        })
        .id("settings-threads-item");

        let output_dir_item = SettingItem::render({
            let input = self.input_output_dir.clone();
            let entity = entity.clone();
            move |_options, _window, _cx| {
                h_flex()
                    .w_full()
                    .gap_2()
                    .child(div().flex_1().min_w_0().child(Input::new(&input).disabled(true)))
                    .child(
                        Button::new("settings-pick-dir")
                            .outline()
                            .compact()
                            .icon(IconName::FolderOpen)
                            .label("更改")
                            .on_click({
                                let entity = entity.clone();
                                move |_ev, window, cx| {
                                    entity.update(cx, |this, cx| this.pick_output_dir(window, cx))
                                }
                            }),
                    )
            }
        })
        .id("settings-output-dir-item");

        SettingPage::new("通用")
            .icon(Icon::new(IconName::Settings))
            .group(SettingGroup::new().item(Self::heading("外观")).item(theme_item))
            .group(
                SettingGroup::new()
                    .item(Self::heading("窗口"))
                    .item(topmost_item)
                    .item(close_to_tray_item),
            )
            .group(
                SettingGroup::new()
                    .item(Self::heading("快捷键"))
                    .item(self.hotkey_item()),
            )
            .group(
                SettingGroup::new()
                    .item(Self::heading("推理与输出"))
                    .item(threads_item)
                    .item(output_dir_item),
            )
    }

    /// 截图识别的全局快捷键：下拉里选预设。托盘没起来时说明一句。
    fn hotkey_item(&self) -> SettingItem {
        let settings = self.settings.clone();
        let options = tray::HOTKEY_OPTIONS
            .iter()
            .map(|(value, label)| (SharedString::from(*value), SharedString::from(*label)))
            .collect::<Vec<_>>();
        SettingItem::new(
            "截图识别快捷键",
            SettingField::dropdown(
                options,
                {
                    let settings = settings.clone();
                    move |cx| SharedString::from(settings.read(cx).hotkey.clone())
                },
                {
                    let settings = settings.clone();
                    move |value: SharedString, cx| {
                        settings.update(cx, |s, _| {
                            s.hotkey = value.to_string();
                            s.save();
                        });
                        cx.refresh_windows();
                    }
                },
            ),
        )
        .disabled(!tray::running())
        .description(if tray::running() {
            "在任何程序里按下都会框选屏幕，识别结果贴着选区弹出来"
        } else {
            "托盘没有启动（--no-tray，或这个平台暂不支持），快捷键不生效"
        })
    }

    fn model_page(&self, _cx: &mut Context<Self>) -> SettingPage {
        SettingPage::new("模型")
            .icon(Icon::new(IconName::Sparkles))
            .description("OpenAI 兼容接口，DeepSeek 等都可以；改动立即保存")
            .group(
                SettingGroup::new()
                    .item(Self::heading("接口"))
                    .item(Self::input_item("接口地址", &self.input_base_url))
                    .item(Self::input_item("API Key", &self.input_api_key))
                    .item(Self::input_item("模型", &self.input_agent_model)),
            )
    }

    fn about_page(&self, cx: &mut Context<Self>) -> SettingPage {
        let entity = cx.entity();
        let version = env!("CARGO_PKG_VERSION");
        let data_dir = crate::settings::data_dir();
        // 复选框显示的是实际生效的状态（启动参数、环境变量也能打开日志），不是设置文件里的值
        // log_file_path() 会顺手把日志文件建出来，关着的时候别碰磁盘
        let log_path = if crate::logging::enabled() {
            crate::logging::log_file_path()
        } else {
            data_dir.join("run.log")
        };

        let version_item = SettingItem::render(move |_options, _window, _cx| {
            div()
                .text_sm()
                .child(format!("喵Agent v{version} · 本地小模型工具箱"))
        })
        .id("settings-version-item");
        let data_dir_item = SettingItem::render({
            let data_dir = data_dir.clone();
            move |_options, _window, cx| {
                let theme = cx.theme().clone();
                h_flex()
                    .w_full()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(data_dir.display().to_string()),
                    )
                    .child(
                        Button::new("settings-open-data-dir")
                            .ghost()
                            .compact()
                            .icon(IconName::FolderOpen)
                            .on_click({
                                let data_dir = data_dir.clone();
                                move |_ev, _w, cx| crate::images::reveal_path(&data_dir, cx)
                            }),
                    )
            }
        })
        .id("settings-data-dir-item");

        let log_item = SettingItem::render({
            let entity = entity.clone();
            move |_options, _window, cx| {
                let log_on = crate::logging::enabled();
                let theme = cx.theme().clone();
                let mut row = h_flex()
                    .w_full()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(format!(
                                "{}{}",
                                if log_on { "" } else { "未开启，打开后写到 " },
                                log_path.display()
                            )),
                    );
                if log_on {
                    row = row.child(
                        Button::new("settings-open-log")
                            .ghost()
                            .compact()
                            .icon(IconName::FileText)
                            .on_click({
                            let log_path = log_path.clone();
                            move |_ev, _w, cx| crate::images::reveal_path(&log_path, cx)
                        }),
                    );
                }
                row.child(Switch::new("settings-debug-log").checked(log_on).on_click({
                    let entity = entity.clone();
                    move |checked, _window, cx| {
                        entity.update(cx, |this, cx| this.set_debug_log(*checked, cx));
                    }
                }))
            }
        })
        .id("settings-log-item");

        SettingPage::new("关于")
            .icon(Icon::new(IconName::Info))
            .group(
                SettingGroup::new()
                    .item(Self::heading("喵Agent"))
                    .item(version_item)
                    .item(data_dir_item),
            )
            .group(
                SettingGroup::new()
                    .item(Self::heading("运行日志"))
                    .item(log_item)
                    .footer({
                        let entity = entity.clone();
                        move |_window, _cx| {
                            let entity = entity.clone();
                            h_flex().w_full().justify_end().child(
                                Button::new("settings-reload")
                                    .outline()
                                    .compact()
                                    .label("从磁盘重载设置")
                                    .on_click(move |_ev, window, cx| {
                                        entity.update(cx, |this, cx| this.reload(window, cx))
                                    }),
                            )
                        }
                    }),
            )
    }

    /// 分组标题。组件的分组一旦设了 `title`，左侧导航里这一页就会变成能折叠的子菜单，
    /// 所以分组都不设标题，用这一行放在分组开头代替：外观和带标题的分组一样，搜索时这一行不显示。
    fn heading(text: impl Into<SharedString>) -> SettingItem {
        let text: SharedString = text.into();
        SettingItem::render(move |_options, _window, cx| {
            div()
                .text_color(cx.theme().muted_foreground)
                .line_height(relative(1.25))
                .child(text.clone())
        })
    }

    /// 带标题的输入框。密钥类的输入框在创建时已经设成掩码显示。
    /// 宽度和禁用状态照组件自带文本字段的做法来（横排时固定宽度，竖排时占满）。
    fn input_item(title: &'static str, input: &Entity<InputState>) -> SettingItem {
        let input = input.clone();
        let label: SharedString = title.into();
        SettingItem::new(
            title,
            SettingField::render(move |options: &RenderOptions, _window, _cx| {
                let this = Input::new(&input)
                    .aria_label(label.clone())
                    .disabled(options.is_disabled())
                    .with_size(options.size());
                if options.layout().is_horizontal() {
                    this.w_64().into_any_element()
                } else {
                    this.w_full().into_any_element()
                }
            }),
        )
    }

    // ── 保存 ────────────────────────────────────────────────────────────────

    fn save_agent(&mut self, cx: &mut Context<Self>) {
        let model = self.input_agent_model.read(cx).value().trim().to_string();
        let base_url = self.input_base_url.read(cx).value().trim().to_string();
        self.agent = AgentConfig {
            api_key: self.input_api_key.read(cx).value().trim().to_string(),
            model: if model.is_empty() {
                "deepseek-chat".to_string()
            } else {
                model
            },
            base_url: if base_url.is_empty() {
                "https://api.deepseek.com".to_string()
            } else {
                base_url
            },
        };
        self.agent.save();
    }

    /// 从磁盘重读设置，并同步回各个输入框。
    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let s = AppSettings::load();
        self.settings.update(cx, |current, cx| {
            *current = s.clone();
            cx.notify();
        });
        self.agent = AgentConfig::load();
        let shown_dir = s
            .output_dir
            .clone()
            .unwrap_or_else(|| s.output_dir().display().to_string());
        self.input_api_key
            .update(cx, |st, cx| st.set_value(self.agent.api_key.clone(), window, cx));
        self.input_agent_model
            .update(cx, |st, cx| st.set_value(self.agent.model.clone(), window, cx));
        self.input_base_url
            .update(cx, |st, cx| st.set_value(self.agent.base_url.clone(), window, cx));
        self.input_output_dir
            .update(cx, |st, cx| st.set_value(shown_dir, window, cx));
        tlog("settings: 已从磁盘重载");
        cx.refresh_windows();
    }

    fn set_theme(&mut self, theme: ThemeSetting, window: &mut Window, cx: &mut Context<Self>) {
        crate::app::apply_theme(theme, window, cx);
        self.settings.update(cx, |s, _| {
            s.set_theme(theme);
            s.save();
        });
    }

    /// 调试日志的总开关：设置里记一份（下次启动还生效），当前这次运行立刻生效。
    fn set_debug_log(&mut self, value: bool, cx: &mut Context<Self>) {
        self.settings.update(cx, |s, _| {
            s.debug_log = value;
            s.save();
        });
        // 日志里留一行开关的痕迹：关的那一行要在关之前写，开的那一行要在开之后写。
        if value {
            crate::logging::set_enabled(true);
        }
        crate::logging::tlog(if value { "调试日志已打开" } else { "调试日志已关闭" });
        crate::logging::set_enabled(value);
        cx.refresh_windows();
    }

    /// 选一个新的结果保存目录。
    fn pick_output_dir(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("选择结果保存目录".into()),
        });
        let dir_input = self.input_output_dir.clone();
        let settings = self.settings.clone();
        window
            .spawn(cx, async move |cx: &mut AsyncWindowContext| {
                let picked = receiver.await;
                let Some(dir) = picked.ok().and_then(Result::ok).flatten().and_then(|mut d| d.pop()) else {
                    return;
                };
                let shown = dir.display().to_string();
                let _ = cx.update(|window, cx| {
                    settings.update(cx, |s, _| {
                        s.output_dir = Some(shown.clone());
                        s.save();
                    });
                    dir_input.update(cx, |st, cx| st.set_value(shown, window, cx));
                });
            })
            .detach();
    }
}
