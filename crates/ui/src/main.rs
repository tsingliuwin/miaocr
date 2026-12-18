// 无条件 GUI 子系统：debug 构建也不弹终端。日志与 panic 全走文件，而且默认不记日志：
// 排查问题时用 `--log`（或环境变量 MIAOCR_LOG=1、设置里的「记录调试日志」）打开，
// 写到 ~/.miaocr/logs/run.log，tail -f 就能看实时输出；panic 始终写 logs/panic.log。
#![windows_subsystem = "windows"]

//! 喵Agent 的 GPUI 前端入口（gpui-kit 0.13）。
//!
//! 这里只做启动：装日志钩子、初始化各运行时、开主窗口。界面在 `app.rs`（根视图）。
//! 阻塞型工作（截屏、模型推理、同步 HTTP）全部跑在 `ocr_worker` 的常驻线程或
//! 各应用自己的后台线程上，界面线程只负责渲染与调度，避免前台执行器被卡住。

use std::sync::Arc;
use std::time::Duration;

use gpui_kit::component::TitleBar;
use gpui_kit::*;
use smol::Timer;

mod agent_bridge;
mod app;
mod assets_page;
mod capture;
mod icons;
mod images;
mod logging;
mod mac_perm;
mod math;
mod models_page;
mod ocr_worker;
mod overlay;
mod pages;
mod platform;
mod popup;
#[cfg(target_os = "windows")]
mod region_picker;
mod reply_text;
mod session;
mod settings;
mod settings_page;
mod tray;
mod win_top;
mod workbench;
mod worker;

use app::{AppShell, Route};
use logging::tlog;
use ocr_worker::spawn_ocr_worker;
use pages::ocr::{backend_from_name, default_backend};
use settings::AppSettings;

fn main() {
    logging::install_panic_hook();
    let args: Vec<String> = std::env::args().collect();
    // 调试日志默认不记。要不要记在第一条日志之前定下来（--log / MIAOCR_LOG / 设置里的开关）。
    logging::set_enabled(logging::requested(&args));
    // gpui 内部的报错只走 log 门面，接进同一个开关里
    logging::install_dependency_logger();
    // 旧版本单独放的 agent_config.json 并进 settings.json（里面有 API Key，不留第二份）
    AppSettings::migrate();
    // 上次运行留下的临时文件（问 AI 截的整屏图、命令行的中转文件）清掉；刚写的可能有人在用，留着
    miaocr_cli::paths::clear_tmp_in(&settings::data_dir());
    let probe = args.iter().any(|a| a == "--probe");
    // --no-focus：窗口照常打开，但不抢前台的焦点（后台启动、脚本验证时用）
    let no_focus = args.iter().any(|a| a == "--no-focus");
    // --popup <文字>：调试用，启动后弹一个显示这段文字的结果浮窗
    // --snip：调试用，启动后直接走一遍截图识别（配合 MIAOCR_SNIP_REGION 给定区域）
    let snip = args.iter().any(|a| a == "--snip");
    let popup_text = args
        .iter()
        .position(|a| a == "--popup")
        .and_then(|index| args.get(index + 1))
        .cloned()
        .filter(|text| !text.is_empty());
    let route = start_route(&args);
    let files = start_files(&args);
    // --attach <路径>（可重复，调试用）：启动后把文件加到首页输入框的附件栏
    let attach = files_after(&args, "--attach");
    tlog(&format!(
        "main: probe={probe} route={} files={}",
        route_label(&route),
        files.len()
    ));

    // 注册完整图标资源：gpui-kit 默认只内嵌组件自用的那一部分，
    // 我们用到 Pin / Sparkles / Eraser 等，需要显式接管 asset source。
    gpui_kit::application()
        .with_assets(gpui_kit::assets::AllAssets)
        .run(move |cx: &mut App| {
            let jobs = spawn_ocr_worker();

            // 心跳：前台执行器要是被卡住，run.log 里的心跳会先停。
            // 只在记调试日志时跑，平时不为它每 300 毫秒醒一次。
            if logging::enabled() {
                cx.spawn(async move |_cx: &mut AsyncApp| {
                    let t0 = std::time::Instant::now();
                    loop {
                        Timer::after(Duration::from_millis(300)).await;
                        logging::safe_eprint(&format!(
                            "[hb +{:?}ms] heartbeat",
                            t0.elapsed().as_millis()
                        ));
                    }
                })
                .detach();
            }

            if probe {
                run_probe(cx);
            }

            let data_dir = settings::data_dir();
            vision::init(
                data_dir.clone(),
                Arc::new(|msg: &str| logging::safe_eprint(&format!("[vision] {msg}"))),
                Arc::new(|| {}),
            );
            modelhub::init(settings::models_dir(), logging::app_logger());
            // 音频引擎子进程的 stderr 和录音 / 播放的报错也进 run.log
            audio::set_log(logging::app_logger());

            let settings = cx.new(|_| AppSettings::load());
            tools::set_current_backend(
                settings
                    .read(cx)
                    .selected_backend
                    .as_deref()
                    .map(backend_from_name)
                    .unwrap_or_else(default_backend),
            );
            infer::init(settings.read(cx).threads_or_default());
            if let Some(device) = infer::apply_env_device() {
                tlog(&format!("推理设备：{}（MIAOCR_DEVICE）", device.label()));
            }
            let start_files = files.clone();
            let open_settings = open_settings_at_start(&args);
            let ask = ask_at_start(&args);

            gpui_kit::init(cx);
            // 组件自带的文字（下拉的「请选择」、设置导航里的搜索框等）用中文
            gpui_kit::component::set_locale("zh-CN");
            load_fonts(cx);
            let theme = settings.read(cx).theme();

            // TitleBar::window_options：隐藏原生标题栏、由组件自绘
            //（拖拽 / 双击 / 窗口控件全走 GPUI 的命中测试，行为原生）。
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                        None,
                        size(px(1080.0), px(720.0)),
                        cx,
                    ))),
                    window_min_size: Some(size(px(880.0), px(600.0))),
                    focus: !no_focus,
                    ..TitleBar::window_options()
                },
                cx,
                move |window, cx| {
                    window.set_window_title("喵Agent");
                    app::apply_theme(theme, window, cx);
                    // 点关闭：开着「缩到托盘」且托盘在，就把窗口藏起来（任务栏上也不留），
                    // 程序留在托盘里；从托盘菜单或结果浮窗再把它叫回来
                    window.on_window_should_close(cx, {
                        let settings = settings.clone();
                        move |window, cx| {
                            let settings = settings.read(cx);
                            let hotkey = settings
                                .hotkey()
                                .map(|hotkey| format!("按 {hotkey} 随时截图识别。"))
                                .unwrap_or_default();
                            if settings.close_to_tray && tray::running() {
                                win_top::hide(window);
                                tray::notify(&format!(
                                    "喵Agent 还在托盘里运行。{hotkey}右键托盘图标可以退出。"
                                ));
                                false
                            } else {
                                true
                            }
                        }
                    });
                    let shell = cx.new(|cx| {
                        AppShell::new(window, jobs.clone(), settings.clone(), route.clone(), cx)
                    });
                    // `--settings` / `--page settings`：启动后直接打开设置弹窗。
                    // 弹窗挂在窗口的组件根节点上，那个节点要等 open_window 的这个闭包返回后才建好，
                    // 所以推迟到这次更新结束后再开。
                    let ask = ask.clone();
                    if open_settings || ask.is_some() {
                        let shell = shell.clone();
                        window.defer(cx, move |window, cx| {
                            shell.update(cx, |shell, cx| {
                                if open_settings {
                                    shell.open_settings(window, cx);
                                }
                                if let Some(text) = ask {
                                    shell.ask_and_send(text, cx);
                                }
                            });
                        });
                    }
                    // 启动时带上的文件（拖到 exe 上、或命令行传入）直接交给对应的页面。
                    if !start_files.is_empty() {
                        shell.update(cx, |shell, cx| shell.open_files(start_files.clone(), cx));
                    }
                    if !attach.is_empty() {
                        shell.update(cx, |shell, cx| shell.attach_files(attach.clone(), cx));
                    }
                    if snip {
                        let shell = shell.clone();
                        cx.spawn(async move |cx: &mut AsyncApp| {
                            Timer::after(Duration::from_millis(1200)).await;
                            let _ = shell.update(cx, |shell, cx| shell.snip(cx));
                        })
                        .detach();
                    }
                    shell
                },
            )
            // gpui-kit 0.13：open_window 异步开窗，Task 必须 detach，否则会被当作取消。
            .detach_and_log_err(cx);
            if !no_focus {
                cx.activate(true);
            }
            if let Some(text) = popup_text {
                // 调试：等主窗口画出来再弹浮窗，免得位置算到还没就绪的显示器信息上
                cx.spawn(async move |cx: &mut AsyncApp| {
                    Timer::after(Duration::from_millis(800)).await;
                    let _ = cx.update(|cx| {
                        popup::show(text, popup::PopupKind::Text, None, !no_focus, cx)
                    });
                })
                .detach();
            }
        });
}

/// 启动参数决定打开哪一页。配合截图脚本逐页检查界面。
fn start_route(args: &[String]) -> Route {
    let Some(index) = args.iter().position(|a| a == "--page") else {
        return Route::Home;
    };
    match args.get(index + 1).map(String::as_str) {
        Some("models") => Route::Models,
        Some("assets") => Route::Assets,
        // 设置是弹窗，由 open_settings_at_start 打开；这里只要有一页垫着
        Some("settings") => Route::Home,
        // 首页就是对话页，两个名字都认
        Some("chat") | Some("home") | None => Route::Home,
        Some(id) => match apps::get(id) {
            Some(app) => Route::Tool(app.meta().id),
            None => {
                tlog(&format!("start_route: 没有叫 {id} 的页面，打开首页"));
                Route::Home
            }
        },
    }
}

/// `--ask <问题>`（调试用）：启动后直接去首页把这句话发出去。
fn ask_at_start(args: &[String]) -> Option<String> {
    args.iter()
        .position(|a| a == "--ask")
        .and_then(|index| args.get(index + 1))
        .cloned()
        .filter(|text| !text.is_empty())
}

/// `--settings` 或 `--page settings`：启动后直接打开设置弹窗。
fn open_settings_at_start(args: &[String]) -> bool {
    args.iter().any(|a| a == "--settings")
        || args.windows(2).any(|pair| pair[0] == "--page" && pair[1] == "settings")
}

/// 命令行里的 `--open <路径>`（可重复）：启动后直接把这些文件交给能处理它们的页面。
fn start_files(args: &[String]) -> Vec<std::path::PathBuf> {
    files_after(args, "--open")
}

/// 命令行里跟在 `flag` 后面的路径（`--open`、`--attach` 都可重复）。
fn files_after(args: &[String], flag: &str) -> Vec<std::path::PathBuf> {
    args.iter()
        .enumerate()
        .filter(|(_, a)| a.as_str() == flag)
        .filter_map(|(index, _)| args.get(index + 1))
        .map(std::path::PathBuf::from)
        .collect()
}

fn route_label(route: &Route) -> &'static str {
    match route {
        Route::Home => "home",
        Route::Tool(id) => apps::get(id).map(|a| a.meta().name).unwrap_or(id),
        Route::Models => "models",
        Route::Assets => "assets",
    }
}

/// 调试用：启动 1 秒后打开选区，结束即退出，用来单独验证选区覆盖层。
fn run_probe(cx: &mut App) {
    #[cfg(target_os = "windows")]
    cx.spawn(async move |cx: &mut AsyncApp| {
        tlog("[probe] 1 秒后启动原生选区");
        Timer::after(Duration::from_secs(1)).await;
        let result = cx
            .background_executor()
            .spawn(async { region_picker::pick_region() })
            .await;
        tlog(&format!("[probe] 选区结束: {result:?}"));
        std::process::exit(if result.is_ok() { 0 } else { 1 });
    })
    .detach();
    #[cfg(not(target_os = "windows"))]
    {
        let _ = cx;
        tlog("[probe] 这个平台暂不支持 --probe");
    }
}

/// 平台默认字体：gpui-kit 自带资源不含中文字形，这里补一份系统字体。
fn load_fonts(cx: &mut App) {
    #[cfg(target_os = "windows")]
    let candidates = [
        "C:\\Windows\\Fonts\\msyh.ttc",
        "C:\\Windows\\Fonts\\simhei.ttf",
        "C:\\Windows\\Fonts\\simsun.ttc",
    ];
    #[cfg(target_os = "macos")]
    let candidates = [
        "/System/Library/Fonts/PingFang.ttc",
        "/System/Library/Fonts/STHeiti Light.ttc",
    ];
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let candidates: [&str; 0] = [];

    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            let fonts = vec![std::borrow::Cow::Owned(bytes)];
            if cx.text_system().add_fonts(fonts).is_ok() {
                tlog(&format!("load_fonts: 已加载 {path}"));
                break;
            }
        }
    }
}
