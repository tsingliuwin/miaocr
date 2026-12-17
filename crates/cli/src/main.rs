//! `miaocr-cli` 的入口：解析参数、初始化运行时、把结果打到 stdout、定退出码。
//! 具体怎么做都在库里（`args` / `runner` / `protocol`），这里只管输入输出。
//!
//! stdout 上只有结果：文字、产出文件的路径，或者 `--json` 时的一个 JSON 对象。
//! 进度、报错、提示都在 stderr 上。

use std::ffi::OsString;
use std::io::Write;
use std::path::Path;
use std::time::Instant;

use miaocr_cli::args::{self, ModelsCommand, Parsed};
use miaocr_cli::protocol::{Catalog, CommandResult, ErrorCode, PackInfo};
use miaocr_cli::runner;
use serde::Serialize;

fn main() {
    let started = Instant::now();
    utf8_console();
    let argv: Vec<OsString> = std::env::args_os().skip(1).collect();
    let json = argv.iter().any(|arg| arg == "--json");
    if json {
        catch_panics_as_json(started);
    }
    let code = run(&argv, json, started);
    runner::cleanup();
    std::process::exit(code);
}

fn run(argv: &[OsString], json: bool, started: Instant) -> i32 {
    let version = env!("CARGO_PKG_VERSION");
    let root = args::build_command(version);
    let mut full = Vec::with_capacity(argv.len() + 1);
    full.push(OsString::from("miaocr-cli"));
    full.extend(argv.iter().cloned());
    let parsed = match args::parse(&root, full) {
        Ok(parsed) => parsed,
        Err(error) => {
            if json && error.use_stderr() {
                // 用法不对也让 stdout 上有一个 JSON
                emit_json(&CommandResult::fail(
                    ErrorCode::BadInput,
                    format!("{error}"),
                    elapsed(started),
                    Vec::new(),
                ));
            } else {
                let _ = error.print();
            }
            // --help / --version 走 stdout、退出码 0；真正的用法错误是 2
            return if error.use_stderr() { 2 } else { 0 };
        }
    };
    let global = match &parsed {
        Parsed::List(global) | Parsed::Models(_, global) | Parsed::App(_, global) => global.clone(),
    };
    let runtime = match runner::init(&global, started) {
        Ok(runtime) => runtime,
        Err(e) => return fail(json, started, format!("{e:#}")),
    };
    match parsed {
        Parsed::List(_) => {
            let catalog = args::catalog(version, runtime.data_dir.clone());
            if json {
                emit_json(&catalog);
            } else {
                print_catalog(&catalog);
            }
            0
        }
        Parsed::Models(command, global) => {
            if let ModelsCommand::List = command {
                let packs = runner::packs();
                if json {
                    emit_json(&packs);
                } else {
                    print_packs(&packs);
                }
                return 0;
            }
            match runner::models(&command, &global) {
                Ok(()) => 0,
                Err(message) => fail(json, started, message),
            }
        }
        Parsed::App(invocation, global) => {
            let result = runner::run(&runtime, &invocation, &global);
            if json {
                emit_json(&result);
            } else {
                print_result(&result);
            }
            if result.ok { 0 } else { 1 }
        }
    }
}

/// 失败：`--json` 时是 stdout 上的一个 JSON，否则是 stderr 上的一句话。退出码都是 1。
fn fail(json: bool, started: Instant, message: String) -> i32 {
    let result = CommandResult::fail(ErrorCode::Internal, message, elapsed(started), Vec::new());
    if json {
        emit_json(&result);
    } else {
        eprintln!("{}", result.error);
    }
    1
}

fn elapsed(started: Instant) -> u64 {
    started.elapsed().as_millis() as u64
}

// ── 输出 ───────────────────────────────────────────────────────────────────

/// 往 stdout 写东西。写不进去（另一头已经关了）也不 panic，命令行工具不该为这个倒下。
fn say(text: &str) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(text.as_bytes());
}

fn emit_json(value: &impl Serialize) {
    match serde_json::to_string_pretty(value) {
        Ok(text) => say(&format!("{text}\n")),
        Err(e) => eprintln!("结果转成 JSON 失败：{e}"),
    }
}

fn print_result(result: &CommandResult) {
    if !result.ok {
        eprintln!("{}", result.error);
        return;
    }
    if !result.text.trim().is_empty() {
        let mut text = result.text.clone();
        if !text.ends_with('\n') {
            text.push('\n');
        }
        say(&text);
    }
    for file in &result.files {
        if file.path == Path::new("-") {
            eprintln!("{}，已经写到 stdout", file.label);
        } else {
            eprintln!("{}", file.label);
            say(&format!("{}\n", file.path.display()));
        }
    }
}

fn print_catalog(catalog: &Catalog) {
    say(&format!(
        "miaocr-cli {}。每个能力的参数：miaocr-cli <能力> --help\n数据目录：{}\n\n",
        catalog.version,
        catalog.data_dir.display()
    ));
    for app in &catalog.apps {
        let state = if app.ready {
            "就绪".to_string()
        } else {
            let missing: Vec<&str> = app
                .packs
                .iter()
                .filter(|pack| !pack.ready)
                .map(|pack| pack.id.as_str())
                .collect();
            format!("缺模型：{}", missing.join("、"))
        };
        say(&format!(
            "{}  {}  [{}]  {} → {}\n  {}\n  {}\n\n",
            app.id,
            app.name,
            state,
            join(app.inputs.iter().map(|input| input_label(input))),
            join(app.outputs.iter().map(|output| output_label(output))),
            app.description,
            app.usage,
        ));
    }
}

fn print_packs(packs: &[PackInfo]) {
    say("模型包  名称  状态  体积  用于\n");
    for pack in packs {
        let status = match pack.status.as_str() {
            "ready" => "已就绪".to_string(),
            "missing" => "未下载".to_string(),
            "downloading" => "下载中".to_string(),
            _ => format!("下载失败：{}", pack.error.as_deref().unwrap_or("")),
        };
        say(&format!(
            "{}  {}  {}  {}  {}\n",
            pack.id,
            pack.name,
            status,
            modelhub::format_bytes(pack.bytes),
            join(pack.apps.iter().map(|app| app.as_str())),
        ));
    }
}

fn join<'a>(parts: impl Iterator<Item = &'a str>) -> String {
    parts.collect::<Vec<_>>().join(" / ")
}

fn input_label(name: &str) -> &'static str {
    match name {
        "image" => "图片",
        "screen_region" => "屏幕选区",
        "audio" => "音频",
        _ => "文字",
    }
}

fn output_label(name: &str) -> &'static str {
    match name {
        "image" => "图片",
        "audio" => "音频",
        _ => "文字",
    }
}

// ── Windows 控制台 ─────────────────────────────────────────────────────────

/// stdout 是控制台时把它的代码页设成 UTF-8，中文才不乱码（重定向到管道或文件时不动）。
#[cfg(windows)]
fn utf8_console() {
    use windows::Win32::System::Console::{
        GetConsoleMode, GetStdHandle, SetConsoleOutputCP, CONSOLE_MODE, STD_OUTPUT_HANDLE,
    };
    // SAFETY: 只改本进程标准输出所在控制台的代码页；标准输出不是控制台时什么都不做
    unsafe {
        if let Ok(handle) = GetStdHandle(STD_OUTPUT_HANDLE) {
            let mut mode = CONSOLE_MODE(0);
            if GetConsoleMode(handle, &mut mode).is_ok() {
                let _ = SetConsoleOutputCP(65001);
            }
        }
    }
}

#[cfg(not(windows))]
fn utf8_console() {}

/// `--json` 时连 panic 也包成 stdout 上的一个失败结果，调用方不用去解析 stderr。
fn catch_panics_as_json(started: Instant) {
    std::panic::set_hook(Box::new(move |info| {
        let location = info
            .location()
            .map(|location| format!("（{}:{}）", location.file(), location.line()))
            .unwrap_or_default();
        let message = info.payload_as_str().unwrap_or("未知错误");
        emit_json(&CommandResult::fail(
            ErrorCode::Internal,
            format!("命令行程序内部出错{location}：{message}"),
            elapsed(started),
            Vec::new(),
        ));
        std::process::exit(101);
    }));
}
