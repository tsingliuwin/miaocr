//! 设置页：通用、文字识别（云端）、问 AI、关于。

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::Disableable as _;
use gpui_kit::component::group_box::GroupBox;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::theme::ActiveTheme;
use gpui_kit::*;

use crate::app::{h_flex, v_flex};
use crate::logging::tlog;
use crate::settings::{AgentConfig, AppSettings, ThemeSetting};
use crate::tray;
use crate::workbench::{page_header, threads_stepper};

pub struct SettingsPage {
    settings: Entity<AppSettings>,
    agent: AgentConfig,
    input_baidu_token: Entity<InputState>,
    input_baidu_model: Entity<InputState>,
    input_api_key: Entity<InputState>,
    input_agent_model: Entity<InputState>,
    input_base_url: Entity<InputState>,
    input_output_dir: Entity<InputState>,
    hint: String,
}

impl SettingsPage {
    pub fn new(
        window: &mut Window,
        settings: Entity<AppSettings>,
        cx: &mut Context<Self>,
    ) -> Self {
        let agent = AgentConfig::load();
        let s = settings.read(cx).clone();
        let input_baidu_token = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("百度 AI Studio Token")
                .default_value(s.baidu_token.clone())
        });
        let input_baidu_model = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("PaddleOCR-VL-1.6")
                .default_value(s.baidu_model.clone())
        });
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
        Self {
            settings,
            agent,
            input_baidu_token,
            input_baidu_model,
            input_api_key,
            input_agent_model,
            input_base_url,
            input_output_dir,
            hint: String::new(),
        }
    }

    /// 把输入框里的百度配置写回设置文件。
    fn save_ocr(&mut self, cx: &mut Context<Self>) {
        let baidu_token = self.input_baidu_token.read(cx).value().to_string();
        let baidu_model = self.input_baidu_model.read(cx).value().trim().to_string();
        self.settings.update(cx, |s, _| {
            s.baidu_token = baidu_token;
            s.baidu_model = if baidu_model.is_empty() {
                "PaddleOCR-VL-1.6".to_string()
            } else {
                baidu_model
            };
            s.save();
        });
        self.hint = "已保存".to_string();
        cx.notify();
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
        self.input_baidu_token
            .update(cx, |st, cx| st.set_value(s.baidu_token.clone(), window, cx));
        self.input_baidu_model
            .update(cx, |st, cx| st.set_value(s.baidu_model.clone(), window, cx));
        self.input_api_key
            .update(cx, |st, cx| st.set_value(self.agent.api_key.clone(), window, cx));
        self.input_agent_model
            .update(cx, |st, cx| st.set_value(self.agent.model.clone(), window, cx));
        self.input_base_url
            .update(cx, |st, cx| st.set_value(self.agent.base_url.clone(), window, cx));
        self.input_output_dir
            .update(cx, |st, cx| st.set_value(shown_dir, window, cx));
        tlog("settings: 已从磁盘重载");
        self.hint = "已重载".to_string();
        cx.notify();
    }

    fn set_baidu_flag(&mut self, which: u8, value: bool, cx: &mut Context<Self>) {
        self.settings.update(cx, |s, _| {
            match which {
                0 => s.baidu_use_orientation = value,
                1 => s.baidu_use_unwarping = value,
                _ => s.baidu_use_chart = value,
            }
            s.save();
        });
        cx.notify();
    }

    fn set_theme(&mut self, theme: ThemeSetting, window: &mut Window, cx: &mut Context<Self>) {
        crate::app::apply_theme(theme, window, cx);
        self.settings.update(cx, |s, _| {
            s.set_theme(theme);
            s.save();
        });
        cx.notify();
    }

    fn save_agent(&mut self, cx: &mut Context<Self>) {
        self.agent = AgentConfig {
            api_key: self.input_api_key.read(cx).value().trim().to_string(),
            model: {
                let m = self.input_agent_model.read(cx).value().trim().to_string();
                if m.is_empty() {
                    "deepseek-chat".to_string()
                } else {
                    m
                }
            },
            base_url: {
                let b = self.input_base_url.read(cx).value().trim().to_string();
                if b.is_empty() {
                    "https://api.deepseek.com".to_string()
                } else {
                    b
                }
            },
        };
        self.agent.save();
        self.hint = "已保存".to_string();
        cx.notify();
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

    fn theme_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let current = self.settings.read(cx).theme();
        let entity = cx.entity();
        let theme = cx.theme();
        let button = Button::new("settings-theme")
            .outline()
            .compact()
            .label(format!("{}  ▾", current.label()))
            .dropdown_menu(move |menu, _window, _cx| {
                let mut menu = menu;
                for option in [
                    ThemeSetting::System,
                    ThemeSetting::Light,
                    ThemeSetting::Dark,
                ] {
                    let e = entity.clone();
                    menu = menu.item(
                        PopupMenuItem::new(option.label())
                            .checked(option == current)
                            .on_click(move |_ev, window, cx| {
                                e.update(cx, |this: &mut SettingsPage, cx| {
                                    this.set_theme(option, window, cx);
                                });
                            }),
                    );
                }
                menu
            });
        h_flex()
            .w_full()
            .justify_between()
            .gap_3()
            .child(div().text_sm().text_color(theme.foreground).child("主题"))
            .child(button)
            .into_any_element()
    }

    fn set_close_to_tray(&mut self, value: bool, cx: &mut Context<Self>) {
        self.settings.update(cx, |s, _| {
            s.close_to_tray = value;
            s.save();
        });
        cx.notify();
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
        cx.notify();
    }

    fn set_hotkey(&mut self, value: String, cx: &mut Context<Self>) {
        self.settings.update(cx, |s, _| {
            s.hotkey = value;
            s.save();
        });
        cx.notify();
    }

    /// 截图识别的全局快捷键：下拉里选预设。托盘没起来时说明一句。
    fn tray_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let current = self.settings.read(cx).hotkey.clone();
        let shown = tray::HOTKEY_OPTIONS
            .iter()
            .find(|(value, _)| *value == current)
            .map(|(_, label)| label.to_string())
            .unwrap_or_else(|| current.clone());
        let entity = cx.entity();
        let button = Button::new("settings-hotkey")
            .outline()
            .compact()
            .disabled(!tray::running())
            .label(format!("{shown}  ▾"))
            .dropdown_menu(move |menu, _window, _cx| {
                let mut menu = menu;
                for (value, label) in tray::HOTKEY_OPTIONS {
                    let e = entity.clone();
                    menu = menu.item(
                        PopupMenuItem::new(*label)
                            .checked(*value == current)
                            .on_click(move |_ev, _window, cx| {
                                e.update(cx, |this: &mut SettingsPage, cx| {
                                    this.set_hotkey(value.to_string(), cx);
                                });
                            }),
                    );
                }
                menu
            });
        let note = if tray::running() {
            "在任何程序里按下都会框选屏幕，识别结果贴着选区弹出来"
        } else {
            "托盘没有启动（--no-tray，或这个平台暂不支持），快捷键不生效"
        };
        h_flex()
            .w_full()
            .justify_between()
            .gap_3()
            .py_1()
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(div().text_sm().text_color(theme.foreground).child("截图识别快捷键"))
                    .child(div().text_xs().text_color(theme.muted_foreground).child(note)),
            )
            .child(button)
            .into_any_element()
    }

    fn check_row(&self, label: &'static str, on: bool, which: u8, cx: &mut Context<Self>) -> AnyElement {
        Checkbox::new(("settings-baidu-flag", which as usize))
            .label(label)
            .checked(on)
            .on_click(cx.listener(move |this, checked: &bool, _w, cx| {
                this.set_baidu_flag(which, *checked, cx);
            }))
            .into_any_element()
    }

    fn field_row(label: &'static str, input: &Entity<InputState>, cx: &App) -> AnyElement {
        let theme = cx.theme();
        v_flex()
            .w_full()
            .gap_1()
            .py_1()
            .child(div().text_xs().text_color(theme.muted_foreground).child(label))
            .child(div().w_full().child(Input::new(input)))
            .into_any_element()
    }

    fn hint_row(&self, cx: &App) -> AnyElement {
        div()
            .text_xs()
            .text_color(cx.theme().success)
            .child(self.hint.clone())
            .into_any_element()
    }
}

impl Render for SettingsPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let settings = self.settings.read(cx);
        let baidu_use_orientation = settings.baidu_use_orientation;
        let baidu_use_unwarping = settings.baidu_use_unwarping;
        let baidu_use_chart = settings.baidu_use_chart;
        let close_to_tray = settings.close_to_tray;
        let version = env!("CARGO_PKG_VERSION");
        let data_dir = crate::settings::data_dir();
        // 复选框显示的是实际生效的状态（启动参数、环境变量也能打开日志），不是设置文件里的值
        let log_on = crate::logging::enabled();
        // log_file_path() 会顺手把日志文件建出来，关着的时候别碰磁盘
        let log_path = if log_on {
            crate::logging::log_file_path()
        } else {
            data_dir.join("run.log")
        };

        let general = GroupBox::new()
            .title("通用")
            .child(self.theme_row(cx))
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .gap_3()
                    .py_1()
                    .child(
                        v_flex()
                            .gap_0p5()
                            .child(div().text_sm().text_color(theme.foreground).child("推理线程"))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child("模型推理使用的 CPU 线程数"),
                            ),
                    )
                    .child(threads_stepper(&self.settings, "settings", cx)),
            )
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .gap_3()
                    .py_1()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(div().text_sm().text_color(theme.foreground).child("结果保存目录"))
                            .child(div().w_full().child(Input::new(&self.input_output_dir).disabled(true))),
                    )
                    .child(
                        Button::new("settings-pick-dir")
                            .outline()
                            .compact()
                            .icon(IconName::FolderOpen)
                            .label("更改")
                            .on_click(cx.listener(|this, _ev, window, cx| {
                                this.pick_output_dir(window, cx)
                            })),
                    ),
            )
            .child(self.tray_row(cx))
            .child(
                Checkbox::new(("settings-tray", 0usize))
                    .label("关闭窗口时缩到托盘（程序继续运行，右键托盘图标可以退出）")
                    .checked(close_to_tray)
                    .on_click(cx.listener(|this, checked: &bool, _w, cx| {
                        this.set_close_to_tray(*checked, cx)
                    })),
            );

        let ocr = GroupBox::new()
            .title("文字识别 · 百度 AI Studio（云端，可选）")
            .child(Self::field_row("Token", &self.input_baidu_token, cx))
            .child(Self::field_row("云端模型", &self.input_baidu_model, cx))
            .child(self.check_row("方向矫正", baidu_use_orientation, 0, cx))
            .child(self.check_row("去畸变", baidu_use_unwarping, 1, cx))
            .child(self.check_row("图表识别", baidu_use_chart, 2, cx));

        let agent = GroupBox::new()
            .title("问 AI（OpenAI 兼容接口）")
            .child(Self::field_row("接口地址", &self.input_base_url, cx))
            .child(Self::field_row("API Key", &self.input_api_key, cx))
            .child(Self::field_row("模型", &self.input_agent_model, cx));

        let actions = h_flex()
            .gap_2()
            .child(
                Button::new("settings-save-ocr")
                    .primary()
                    .compact()
                    .label("保存识别设置")
                    .on_click(cx.listener(|this, _ev, _w, cx| this.save_ocr(cx))),
            )
            .child(
                Button::new("settings-save-agent")
                    .primary()
                    .compact()
                    .label("保存问 AI 设置")
                    .on_click(cx.listener(|this, _ev, _w, cx| this.save_agent(cx))),
            )
            .child(
                Button::new("settings-reload")
                    .outline()
                    .compact()
                    .label("从磁盘重载")
                    .on_click(cx.listener(|this, _ev, window, cx| this.reload(window, cx))),
            )
            .child(self.hint_row(cx));

        let about = GroupBox::new().title("关于").child(
            v_flex()
                .gap_1()
                .py_1()
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.foreground)
                        .child(format!("喵Agent v{version} · 本地小模型工具箱")),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(format!("数据目录：{}", data_dir.display())),
                        )
                        .child(
                            Button::new("settings-open-data-dir")
                                .ghost()
                                .compact()
                                .icon(IconName::FolderOpen)
                                .on_click(move |_ev, _w, cx| {
                                    crate::images::reveal_path(&data_dir, cx)
                                }),
                        ),
                )
                .child({
                    let log_text = if log_on {
                        format!("运行日志：{}", log_path.display())
                    } else {
                        format!("运行日志：未开启，打开后写到 {}", log_path.display())
                    };
                    let mut row = h_flex().gap_2().child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(log_text),
                    );
                    if log_on {
                        row = row.child(
                            Button::new("settings-open-log")
                                .ghost()
                                .compact()
                                .icon(IconName::FileText)
                                .on_click(move |_ev, _w, cx| {
                                    crate::images::reveal_path(&log_path, cx)
                                }),
                        );
                    }
                    row.child(
                        Checkbox::new(("settings-debug-log", 0usize))
                            .label("记录调试日志")
                            .checked(log_on)
                            .on_click(cx.listener(|this, checked: &bool, _w, cx| {
                                this.set_debug_log(*checked, cx)
                            })),
                    )
                }),
        );

        div()
            .id("settings-scroll")
            .size_full()
            .overflow_y_scrollbar()
            .child(
                v_flex()
                    .w_full()
                    .max_w(px(880.))
                    .p_5()
                    .gap_4()
                    .child(page_header(
                        "设置",
                        "改动会立即保存到 ~/.miaocr/settings.json。",
                        div().into_any_element(),
                        cx,
                    ))
                    .child(general)
                    .child(ocr)
                    .child(agent)
                    .child(actions)
                    .child(about),
            )
    }
}
