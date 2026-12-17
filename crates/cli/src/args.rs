//! 参数 ↔ 一次调用。命令行程序把参数解析成 [`Invocation`]；问 AI 的工具用 [`argv_of`]
//! 把 [`Invocation`] 拼回命令行。两边用的是同一份定义（应用的元数据），不会各写一套。

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use apps::{AppMeta, InputKind, OutputKind, ParamDef, Params};
use clap::builder::{PossibleValue, TypedValueParser};
use clap::error::{ContextKind, ContextValue, ErrorKind};
use clap::{Arg, ArgAction, ArgMatches, Command};
use serde_json::Value;

use crate::protocol::{AppInfo, Catalog, OptionInfo, PackRef, ParamInfo};

/// 文字超过这个长度就不放在命令行上，改走 stdin（Windows 的命令行有长度上限）。
pub const STDIN_TEXT_CHARS: usize = 8000;

/// 推理设备。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Device {
    Cpu,
    Gpu,
}

/// 给应用的那份输入。路径写 `-` 表示从 stdin 读。
#[derive(Debug, Clone, PartialEq)]
pub enum InputArg {
    Image(PathBuf),
    Audio(PathBuf),
    Text(String),
    /// 现截一块屏幕：x, y, 宽, 高（物理像素）。
    Region { x: i32, y: i32, w: u32, h: u32 },
}

/// 一次调用：哪个应用、什么输入、哪些参数。
#[derive(Debug, Clone, PartialEq)]
pub struct Invocation {
    pub app: String,
    pub input: InputArg,
    /// 应用自己的参数（只放给了的键，其余由运行时补默认值）。
    pub params: Params,
    /// 产出文件写到这里；`None` 表示写到结果目录、自动起名；`-` 表示写到 stdout。
    pub out: Option<PathBuf>,
}

/// 每个子命令都认的选项。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Global {
    pub json: bool,
    pub quiet: bool,
    /// 在 stderr 上打印运行日志。
    pub verbose: bool,
    /// 数据目录（默认 `~/.miaocr`）。
    pub data_dir: Option<PathBuf>,
    /// 产出文件的保存目录（默认是数据目录下的 `output/<日期>`）。
    pub out_dir: Option<PathBuf>,
    /// 会话 id：有它时产出的文件名以它开头（`<会话id>-<模块>-<时分秒>`），顺着文件名能找回是哪个会话生成的。
    pub session: Option<String>,
    pub threads: Option<usize>,
    pub device: Option<Device>,
}

/// 调用时要写进子进程 stdin 的内容。
#[derive(Debug, Clone, PartialEq)]
pub enum Stdin {
    None,
    Text(String),
}

/// 解析出来的子命令，连同每个子命令都认的选项。
#[derive(Debug, Clone, PartialEq)]
pub enum Parsed {
    List(Global),
    Models(ModelsCommand, Global),
    App(Invocation, Global),
}

#[derive(Debug, Clone, PartialEq)]
pub enum ModelsCommand {
    List,
    Download(String),
    Remove(String),
    Verify(String),
}

// ── 命令定义 ───────────────────────────────────────────────────────────────

/// 整棵命令树：`list`、`models`，加上注册表里每个能一次性跑完的应用。
pub fn build_command(version: &str) -> Command {
    let mut root = Command::new("miaocr-cli")
        .version(version.to_string())
        .about("喵Agent 的命令行：本地模型能力都在这里，给人和 agent 用")
        .after_help(
            "结果：文字打到 stdout；图片、音频写成文件，路径打到 stdout（各占一行）。\n\
             加 --json 时 stdout 上只有一个 JSON 对象（成功、失败都是）；进度和报错走 stderr。\n\
             退出码：0 成功，1 失败，2 用法不对。",
        )
        .subcommand_required(true)
        .arg_required_else_help(true)
        .subcommand(Command::new("list").about("列出全部能力和各自怎么用"))
        .subcommand(models_command())
        .arg(global(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help("结果用一个 JSON 对象输出，给程序和 agent 读"),
        ))
        .arg(global(
            Arg::new("quiet")
                .short('q')
                .long("quiet")
                .action(ArgAction::SetTrue)
                .help("不显示进度"),
        ))
        .arg(global(
            Arg::new("verbose")
                .long("verbose")
                .action(ArgAction::SetTrue)
                .help("在 stderr 上打印运行日志"),
        ))
        .arg(global(
            Arg::new("data-dir")
                .long("data-dir")
                .value_name("目录")
                .value_parser(clap::value_parser!(PathBuf))
                .help("数据目录，默认 ~/.miaocr"),
        ))
        .arg(global(
            Arg::new("out-dir")
                .long("out-dir")
                .value_name("目录")
                .value_parser(clap::value_parser!(PathBuf))
                .help("产出文件的保存目录，默认是数据目录下 output 里按日期分的子目录"),
        ))
        .arg(global(
            Arg::new("session")
                .long("session")
                .value_name("ID")
                .help("会话 id：产出的文件名以它开头（<会话id>-<模块>-<时分秒>）"),
        ))
        .arg(global(
            Arg::new("threads")
                .long("threads")
                .value_name("N")
                .value_parser(clap::value_parser!(usize))
                .help("推理线程数，默认沿用喵Agent 设置里的（没设置过就按核数）"),
        ))
        .arg(global(
            Arg::new("device")
                .long("device")
                .value_name("cpu|gpu")
                .value_parser(["cpu", "gpu"])
                .help("推理设备，默认 cpu（也可以用环境变量 MIAOCR_DEVICE）"),
        ));
    for app in apps::all().iter().filter(|app| app.meta().one_shot()) {
        root = root.subcommand(app_command(app.meta()));
    }
    root
}

/// 每个子命令（含 `models` 下面的）都认的选项。
fn global(arg: Arg) -> Arg {
    arg.global(true)
}

fn models_command() -> Command {
    let id = || {
        Arg::new("id")
            .value_name("模型包")
            .help("模型包的 id，miaocr-cli models list 里看")
    };
    Command::new("models")
        .about("模型包：看状态、下载、删除、校验")
        .subcommand_required(true)
        .arg_required_else_help(true)
        .subcommand(Command::new("list").about("列出全部模型包和它们的状态"))
        .subcommand(
            Command::new("download")
                .about("下载（或续传）一个模型包，下完才返回")
                .arg(id()),
        )
        .subcommand(Command::new("remove").about("删除一个模型包").arg(id()))
        .subcommand(Command::new("verify").about("校验一个模型包的文件是否完整").arg(id()))
}

/// 一个应用就是一个子命令；参数开关由应用的元数据生成，以后加模型这里自动有。
fn app_command(meta: &AppMeta) -> Command {
    let accepts = |kind| meta.input_kinds.contains(&kind);
    let image = accepts(InputKind::Image);
    let mut cmd = Command::new(meta.id).about(format!("{}：{}", meta.name, meta.description));
    if image || accepts(InputKind::Audio) {
        cmd = cmd.arg(
            Arg::new("input")
                .index(1)
                .value_name(if image { "图片" } else { "音频" })
                .value_parser(clap::value_parser!(PathBuf))
                .help("输入文件的路径；写 - 表示从 stdin 读"),
        );
    }
    if image {
        cmd = cmd.arg(
            Arg::new("image")
                .long("image")
                .value_name("文件")
                .value_parser(clap::value_parser!(PathBuf))
                .help("图片文件的路径（也可以直接写成第一个位置参数）"),
        );
    }
    if accepts(InputKind::ScreenRegion) {
        cmd = cmd.arg(
            Arg::new("region")
                .long("region")
                .value_name("x,y,w,h")
                .help("现截一块屏幕当图片：x,y,宽,高（物理像素）"),
        );
    }
    if accepts(InputKind::Audio) {
        cmd = cmd.arg(
            Arg::new("audio")
                .long("audio")
                .value_name("文件")
                .value_parser(clap::value_parser!(PathBuf))
                .help("音频文件的路径（wav / mp3 / flac / ogg / m4a）"),
        );
    }
    if accepts(InputKind::Text) {
        cmd = cmd.arg(
            Arg::new("text")
                .long("text")
                .value_name("文字")
                .help("要处理的文字；写 - 表示从 stdin 读"),
        );
    }
    for def in &meta.params.defs {
        cmd = cmd.arg(param_arg(def));
    }
    if has_file_output(meta) {
        cmd = cmd.arg(
            Arg::new("out")
                .short('o')
                .long("out")
                .value_name("文件")
                .value_parser(clap::value_parser!(PathBuf))
                .help("产出写到这个文件（按扩展名定格式：.png / .jpg / .wav）；写 - 输出到 stdout；不给就写到结果目录"),
        );
    }
    cmd
}

fn has_file_output(meta: &AppMeta) -> bool {
    meta.output_kinds
        .iter()
        .any(|kind| matches!(kind, OutputKind::Image | OutputKind::Audio))
}

fn param_arg(def: &ParamDef) -> Arg {
    let key = def.key();
    let label = def.label();
    let arg = Arg::new(key.to_string())
        .long(key.to_string())
        .value_name(value_placeholder(def));
    match def {
        ParamDef::Select {
            options, default, ..
        } => arg
            .value_parser(SelectValues {
                options: options.clone(),
                // 取值太多时 --help 里不逐个列（音色有一百多个），让人去看 list
                list: options.len() <= 12,
            })
            .help(format!(
                "{label}。{}（默认 {default}）",
                options_text(options)
            )),
        ParamDef::Slider {
            min,
            max,
            step,
            default,
            ..
        } => arg
            .value_parser(clap::value_parser!(f32))
            .help(format!("{label}，{min} 到 {max}，步长 {step}（默认 {default}）")),
        ParamDef::Switch { default, .. } => arg
            .value_parser(clap::value_parser!(bool))
            .help(format!(
                "{label}，写 true 或 false（默认{}）",
                if *default { "开" } else { "关" }
            )),
        ParamDef::Text { placeholder, .. } => arg.help(if placeholder.is_empty() {
            label.to_string()
        } else {
            format!("{label}：{placeholder}")
        }),
    }
}

fn value_placeholder(def: &ParamDef) -> &'static str {
    match def {
        ParamDef::Select { .. } => "值",
        ParamDef::Slider { .. } => "数字",
        ParamDef::Switch { .. } => "true|false",
        ParamDef::Text { .. } => "文字",
    }
}

fn options_text(options: &[(String, String)]) -> String {
    if options.len() > 12 {
        format!("可选值共 {} 个，miaocr-cli list 里看全部", options.len())
    } else {
        let text: Vec<String> = options
            .iter()
            .map(|(value, label)| format!("{value}（{label}）"))
            .collect();
        format!("可选：{}", text.join("、"))
    }
}

/// 下拉的取值：认 `value`，也认 `--help` 和问 AI 工具说明里的写法 `value（显示名）`。
#[derive(Clone)]
struct SelectValues {
    options: Vec<(String, String)>,
    /// 要不要在 `--help` 里逐个列出取值。
    list: bool,
}

impl TypedValueParser for SelectValues {
    type Value = String;

    fn parse_ref(
        &self,
        cmd: &Command,
        arg: Option<&Arg>,
        value: &OsStr,
    ) -> Result<String, clap::Error> {
        let text = value.to_string_lossy();
        let bare = apps::clean_select(&text);
        if self.options.iter().any(|(value, _)| value == bare) {
            return Ok(bare.to_string());
        }
        let mut err = clap::Error::new(ErrorKind::InvalidValue).with_cmd(cmd);
        if let Some(arg) = arg {
            err.insert(
                ContextKind::InvalidArg,
                ContextValue::String(arg.to_string()),
            );
        }
        err.insert(
            ContextKind::InvalidValue,
            ContextValue::String(text.into_owned()),
        );
        err.insert(
            ContextKind::ValidValue,
            ContextValue::Strings(
                self.options
                    .iter()
                    .map(|(value, label)| format!("{value}（{label}）"))
                    .collect(),
            ),
        );
        Err(err)
    }

    fn possible_values(&self) -> Option<Box<dyn Iterator<Item = PossibleValue> + '_>> {
        if !self.list {
            return None;
        }
        Some(Box::new(self.options.iter().map(|(value, label)| {
            PossibleValue::new(format!("{value}（{label}）"))
        })))
    }
}

// ── 解析 ───────────────────────────────────────────────────────────────────

/// 解析命令行。用法不对时返回 clap 的错误（调用方打印它、退出码 2）。
pub fn parse(root: &Command, argv: Vec<OsString>) -> Result<Parsed, clap::Error> {
    // clap 解析时会拿走命令树，这里克隆一份
    let matches = root.clone().try_get_matches_from(argv)?;
    match matches.subcommand() {
        Some(("list", matches)) => Ok(Parsed::List(global_from(matches))),
        Some(("models", matches)) => {
            let command = models_from(matches)?;
            Ok(Parsed::Models(command, global_from(matches)))
        }
        Some((id, matches)) => match apps::get(id) {
            Some(app) if app.meta().one_shot() => {
                let invocation = invocation_from(root, app.meta(), matches)?;
                Ok(Parsed::App(invocation, global_from(matches)))
            }
            _ => Err(usage_error(root, format!("没有「{id}」这个能力，miaocr-cli list 看看有哪些"))),
        },
        None => Err(usage_error(
            root,
            "要指定一个能力，miaocr-cli list 看看有哪些".to_string(),
        )),
    }
}

fn usage_error(cmd: &Command, message: String) -> clap::Error {
    clap::Error::raw(ErrorKind::InvalidValue, message).with_cmd(cmd)
}

fn models_from(matches: &ArgMatches) -> Result<ModelsCommand, clap::Error> {
    let id = |matches: &ArgMatches| {
        matches
            .get_one::<String>("id")
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty())
            .ok_or_else(|| usage_error(&models_command(), "要指定一个模型包的 id".into()))
    };
    Ok(match matches.subcommand() {
        Some(("list", _)) => ModelsCommand::List,
        Some(("download", sub)) => ModelsCommand::Download(id(sub)?),
        Some(("remove", sub)) => ModelsCommand::Remove(id(sub)?),
        Some(("verify", sub)) => ModelsCommand::Verify(id(sub)?),
        _ => ModelsCommand::List,
    })
}

fn global_from(matches: &ArgMatches) -> Global {
    let path = |name: &str| matches.try_get_one::<PathBuf>(name).ok().flatten().cloned();
    Global {
        json: matches.get_flag("json"),
        quiet: matches.get_flag("quiet"),
        verbose: matches.get_flag("verbose"),
        data_dir: path("data-dir"),
        out_dir: path("out-dir"),
        session: matches
            .try_get_one::<String>("session")
            .ok()
            .flatten()
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty()),
        threads: matches.try_get_one::<usize>("threads").ok().flatten().copied(),
        device: matches
            .try_get_one::<String>("device")
            .ok()
            .flatten()
            .map(|device| match device.as_str() {
                "gpu" => Device::Gpu,
                _ => Device::Cpu,
            }),
    }
}

fn invocation_from(
    root: &Command,
    meta: &AppMeta,
    matches: &ArgMatches,
) -> Result<Invocation, clap::Error> {
    let accepts = |kind| meta.input_kinds.contains(&kind);
    let path = |name: &str| matches.try_get_one::<PathBuf>(name).ok().flatten().cloned();
    let string = |name: &str| matches.try_get_one::<String>(name).ok().flatten().cloned();

    let mut candidates: Vec<(&str, InputArg)> = Vec::new();
    if let Some(path) = path("input") {
        if accepts(InputKind::Image) {
            candidates.push(("输入文件", InputArg::Image(path)));
        } else if accepts(InputKind::Audio) {
            candidates.push(("输入文件", InputArg::Audio(path)));
        }
    }
    if let Some(path) = path("image") {
        candidates.push(("--image", InputArg::Image(path)));
    }
    if let Some(region) = string("region") {
        candidates.push((
            "--region",
            parse_region(&region)
                .ok_or_else(|| usage_error(root, format!("--region 要写成 x,y,宽,高：{region}")))?,
        ));
    }
    if let Some(path) = path("audio") {
        candidates.push(("--audio", InputArg::Audio(path)));
    }
    if let Some(text) = string("text") {
        candidates.push(("--text", InputArg::Text(text)));
    }
    let input = match candidates.as_slice() {
        [] => {
            return Err(usage_error(
                root,
                format!("{}：要给一个输入。{}", meta.name, how_to_give_input(meta)),
            ))
        }
        [(_, input)] => input.clone(),
        many => {
            let names: Vec<&str> = many.iter().map(|(name, _)| *name).collect();
            return Err(usage_error(
                root,
                format!("一次只能给一种输入，现在给了：{}", names.join("、")),
            ));
        }
    };

    let mut params = Params::new();
    for def in &meta.params.defs {
        let key = def.key();
        let value = match def {
            ParamDef::Select { .. } | ParamDef::Text { .. } => {
                string(key).map(Value::String)
            }
            ParamDef::Slider { .. } => matches
                .try_get_one::<f32>(key)
                .ok()
                .flatten()
                .map(|value| Value::from(tidy(*value))),
            ParamDef::Switch { .. } => matches
                .try_get_one::<bool>(key)
                .ok()
                .flatten()
                .map(|flag| Value::Bool(*flag)),
        };
        if let Some(value) = value {
            params.insert(key.to_string(), value);
        }
    }
    let out = path("out");
    if out.as_deref() == Some(Path::new("-")) && matches.get_flag("json") {
        return Err(usage_error(
            root,
            "产出不能同时给 --json 和 -o -（都要占 stdout）".into(),
        ));
    }
    Ok(Invocation {
        app: meta.id.to_string(),
        input,
        params,
        out,
    })
}

/// `x,y,w,h` → 区域；宽高必须是正数。
pub fn parse_region(text: &str) -> Option<InputArg> {
    let mut parts = text.split(',').map(|part| part.trim().parse::<i64>());
    let x = parts.next()?.ok()?;
    let y = parts.next()?.ok()?;
    let w = parts.next()?.ok()?;
    let h = parts.next()?.ok()?;
    if parts.next().is_some() || w <= 0 || h <= 0 {
        return None;
    }
    Some(InputArg::Region {
        x: x as i32,
        y: y as i32,
        w: w as u32,
        h: h as u32,
    })
}

fn how_to_give_input(meta: &AppMeta) -> String {
    let accepts = |kind| meta.input_kinds.contains(&kind);
    let mut ways = Vec::new();
    if accepts(InputKind::Image) {
        ways.push("图片路径（直接写，或 --image）".to_string());
    }
    if accepts(InputKind::ScreenRegion) {
        ways.push("--region x,y,w,h（现截屏幕）".to_string());
    }
    if accepts(InputKind::Audio) {
        ways.push("音频路径（直接写，或 --audio）".to_string());
    }
    if accepts(InputKind::Text) {
        ways.push("--text \"文字\"".to_string());
    }
    format!("可以给：{}。", ways.join("；"))
}

// ── 拼回去 ─────────────────────────────────────────────────────────────────

/// 把一次调用拼成命令行参数（不含程序名）。问 AI 的工具用它起子进程。
/// 文字太长时改走 stdin（`--text -`），由返回的 [`Stdin`] 给出要写的内容。
pub fn argv_of(invocation: &Invocation, global: &Global) -> (Vec<OsString>, Stdin) {
    let mut out: Vec<OsString> = vec![invocation.app.clone().into()];
    let mut stdin = Stdin::None;
    let push = |out: &mut Vec<OsString>, name: &str, value: Option<&OsStr>| {
        out.push(name.into());
        if let Some(value) = value {
            out.push(value.to_owned());
        }
    };
    if global.json {
        push(&mut out, "--json", None);
    }
    if global.quiet {
        push(&mut out, "--quiet", None);
    }
    if global.verbose {
        push(&mut out, "--verbose", None);
    }
    if let Some(dir) = &global.data_dir {
        push(&mut out, "--data-dir", Some(dir.as_os_str()));
    }
    if let Some(dir) = &global.out_dir {
        push(&mut out, "--out-dir", Some(dir.as_os_str()));
    }
    if let Some(id) = &global.session {
        push(&mut out, "--session", Some(OsStr::new(id)));
    }
    if let Some(threads) = global.threads {
        push(&mut out, "--threads", Some(OsStr::new(&threads.to_string())));
    }
    match global.device {
        Some(Device::Cpu) => push(&mut out, "--device", Some(OsStr::new("cpu"))),
        Some(Device::Gpu) => push(&mut out, "--device", Some(OsStr::new("gpu"))),
        None => {}
    }
    match &invocation.input {
        InputArg::Image(path) => push(&mut out, "--image", Some(path.as_os_str())),
        InputArg::Audio(path) => push(&mut out, "--audio", Some(path.as_os_str())),
        InputArg::Region { x, y, w, h } => push(
            &mut out,
            "--region",
            Some(OsStr::new(&format!("{x},{y},{w},{h}"))),
        ),
        InputArg::Text(text) => {
            if text.chars().count() > STDIN_TEXT_CHARS {
                push(&mut out, "--text", Some(OsStr::new("-")));
                stdin = Stdin::Text(text.clone());
            } else {
                push(&mut out, "--text", Some(OsStr::new(text.as_str())));
            }
        }
    }
    // `Params` 本身是排好序的，拼出来的命令行稳定，对照日志时好看
    for (key, value) in &invocation.params {
        let text = match value {
            Value::String(text) => text.clone(),
            Value::Bool(flag) => flag.to_string(),
            Value::Number(number) => number.to_string(),
            other => other.to_string(),
        };
        push(&mut out, &format!("--{key}"), Some(OsStr::new(&text)));
    }
    if let Some(path) = &invocation.out {
        push(&mut out, "-o", Some(path.as_os_str()));
    }
    (out, stdin)
}

// ── 能力清单 ───────────────────────────────────────────────────────────────

/// `list` 给出的内容：注册表里每个能一次性跑完的应用。
pub fn catalog(version: &str, data_dir: PathBuf) -> Catalog {
    Catalog {
        name: "miaocr-cli".into(),
        version: version.to_string(),
        data_dir,
        apps: apps::all()
            .iter()
            .filter(|app| app.meta().one_shot())
            .map(|app| {
                let meta = app.meta();
                app_info(app.as_ref(), meta)
            })
            .collect(),
    }
}

fn app_info(app: &dyn apps::App, meta: &AppMeta) -> AppInfo {
    AppInfo {
        id: meta.id.to_string(),
        name: meta.name.to_string(),
        description: meta.description.to_string(),
        inputs: meta
            .input_kinds
            .iter()
            .map(|kind| input_name(*kind).to_string())
            .collect(),
        outputs: meta
            .output_kinds
            .iter()
            .map(|kind| output_name(*kind).to_string())
            .collect(),
        ready: apps::missing_packs(app).is_empty(),
        packs: meta
            .packs
            .iter()
            .filter_map(|id| {
                modelhub::pack(id).map(|pack| PackRef {
                    id: (*id).to_string(),
                    name: pack.name.clone(),
                    ready: modelhub::is_ready(id),
                })
            })
            .collect(),
        params: meta.params.defs.iter().map(param_info).collect(),
        usage: usage_example(meta),
    }
}

fn param_info(def: &ParamDef) -> ParamInfo {
    ParamInfo {
        flag: format!("--{}", def.key()),
        label: def.label().to_string(),
        kind: match def {
            ParamDef::Select { .. } => "select",
            ParamDef::Slider { .. } => "number",
            ParamDef::Switch { .. } => "switch",
            ParamDef::Text { .. } => "text",
        }
        .to_string(),
        options: match def {
            ParamDef::Select { options, .. } => Some(
                options
                    .iter()
                    .map(|(value, label)| OptionInfo {
                        value: value.clone(),
                        label: label.clone(),
                    })
                    .collect(),
            ),
            _ => None,
        },
        default: def.default_value(),
        min: match def {
            ParamDef::Slider { min, .. } => Some(tidy(*min)),
            _ => None,
        },
        max: match def {
            ParamDef::Slider { max, .. } => Some(tidy(*max)),
            _ => None,
        },
        step: match def {
            ParamDef::Slider { step, .. } => Some(tidy(*step)),
            _ => None,
        },
    }
}

/// `f32` 转 `f64` 会带出一串尾数（0.1 变成 0.10000000149011612），按六位小数取整。
fn tidy(value: f32) -> f64 {
    (f64::from(value) * 1e6).round() / 1e6
}

fn input_name(kind: InputKind) -> &'static str {
    match kind {
        InputKind::Image => "image",
        InputKind::ScreenRegion => "screen_region",
        InputKind::Audio => "audio",
        InputKind::Text => "text",
        InputKind::Microphone => "microphone",
    }
}

fn output_name(kind: OutputKind) -> &'static str {
    match kind {
        OutputKind::Text => "text",
        OutputKind::Image => "image",
        OutputKind::Audio => "audio",
    }
}

/// 一个照着改就能用的例子。
pub fn usage_example(meta: &AppMeta) -> String {
    let accepts = |kind| meta.input_kinds.contains(&kind);
    let input = if accepts(InputKind::Image) {
        "<图片.png>".to_string()
    } else if accepts(InputKind::Audio) {
        "<音频.wav>".to_string()
    } else if accepts(InputKind::Text) {
        "--text \"<文字>\"".to_string()
    } else {
        "<输入>".to_string()
    };
    let mut usage = format!("miaocr-cli {} {input}", meta.id);
    if accepts(InputKind::Image) && accepts(InputKind::ScreenRegion) {
        usage.push_str("（或 --region x,y,w,h）");
    }
    for def in &meta.params.defs {
        usage.push_str(&format!(" [--{} {}]", def.key(), value_placeholder(def)));
    }
    if has_file_output(meta) {
        usage.push_str(" [-o <输出文件>]");
    }
    usage
}

#[cfg(test)]
mod tests {
    use super::*;

    fn global() -> Global {
        Global {
            json: true,
            quiet: true,
            ..Global::default()
        }
    }

    fn round_trip(invocation: &Invocation, global: &Global) -> (Invocation, Global) {
        let root = build_command("test");
        let (argv, stdin) = argv_of(invocation, global);
        assert_eq!(stdin, Stdin::None, "这一组不该走 stdin");
        let argv: Vec<OsString> = std::iter::once("miaocr-cli".into())
            .chain(argv)
            .collect();
        match parse(&root, argv).expect("应能解析") {
            Parsed::App(back, back_global) => (back, back_global),
            other => panic!("unexpected: {other:?}"),
        }
    }

    fn invocation(app: &str, input: InputArg, params: serde_json::Value) -> Invocation {
        Invocation {
            app: app.into(),
            input,
            params: serde_json::from_value(params).unwrap(),
            out: None,
        }
    }

    #[test]
    fn every_one_shot_app_is_a_subcommand() {
        let root = build_command("test");
        let names: Vec<&str> = root.get_subcommands().map(|cmd| cmd.get_name()).collect();
        for app in apps::all() {
            let meta = app.meta();
            assert_eq!(
                names.contains(&meta.id),
                meta.one_shot(),
                "{} 的子命令登记不对",
                meta.id
            );
        }
        assert!(names.contains(&"list") && names.contains(&"models"));
    }

    /// 每个子命令都认的那几个选项是「选项」不是位置参数（漏写 `.long` 时 clap 会把它们当成
    /// 位置参数，`--help` 里排在 Arguments 下面，解析时还会触发 clap 的断言）。
    #[test]
    fn global_options_are_options_on_every_command() {
        let root = build_command("test");
        let globals: Vec<String> = root
            .get_arguments()
            .filter(|arg| arg.is_global_set())
            .map(|arg| {
                arg.get_long()
                    .unwrap_or_else(|| panic!("{} 应该是选项", arg.get_id()))
                    .to_string()
            })
            .collect();
        assert_eq!(
            globals,
            ["json", "quiet", "verbose", "data-dir", "out-dir", "session", "threads", "device"]
        );
        for name in ["tts", "ocr", "asr", "matting", "list"] {
            let cmd = root
                .find_subcommand(name)
                .unwrap_or_else(|| panic!("应有 {name} 子命令"));
            // 只有收文件的能力有一个位置参数（输入文件）
            let positionals = cmd.get_positionals().count();
            let takes_file = apps::get(name).is_some_and(|app| {
                let kinds = app.meta().input_kinds;
                kinds.contains(&InputKind::Image) || kinds.contains(&InputKind::Audio)
            });
            assert_eq!(positionals, usize::from(takes_file), "{name} 的位置参数个数不对");
        }
        // 八个公共项一起给、跟在子命令后面也认：命令行工具拼出来的参数就是这个顺序
        let call = invocation("tts", InputArg::Text("你好".into()), serde_json::json!({}));
        let global = Global {
            json: true,
            quiet: true,
            verbose: true,
            data_dir: Some("data".into()),
            out_dir: Some("out dir".into()),
            session: Some("20261217-154102".into()),
            threads: Some(3),
            device: Some(Device::Gpu),
        };
        assert_eq!(round_trip(&call, &global), (call, global));
    }

    /// `--session` 给了空白等于没给。
    #[test]
    fn blank_session_means_none() {
        let root = build_command("test");
        let parsed = parse(
            &root,
            vec!["miaocr-cli".into(), "tts".into(), "--text".into(), "你好".into(), "--session".into(), "  ".into()],
        )
        .expect("应能解析");
        assert!(matches!(parsed, Parsed::App(_, Global { session: None, .. })));
    }

    /// 问 AI 的工具拼出来的命令行，命令行程序解析回去是同一次调用。
    #[test]
    fn invocations_round_trip_through_argv() {
        let global = global();
        let cases = vec![
            invocation(
                "tts",
                InputArg::Text("你好，这是喵Agent 的模拟回复。".into()),
                serde_json::json!({ "voice": "zf_001", "speed": 1.2 }),
            ),
            invocation("ocr", InputArg::Image("shot.png".into()), serde_json::json!({ "engine": "ppocrv5" })),
            invocation(
                "matting",
                InputArg::Region { x: 10, y: 20, w: 300, h: 200 },
                serde_json::json!({ "model": "isnet" }),
            ),
            invocation("asr", InputArg::Audio("a.wav".into()), serde_json::json!({ "itn": false })),
        ];
        for expected in cases {
            let (back, back_global) = round_trip(&expected, &global);
            assert_eq!(back.app, expected.app);
            assert_eq!(back.input, expected.input);
            assert_eq!(back.params, expected.params);
            assert_eq!(back.out, None);
            assert_eq!(back_global, global);
        }
    }

    #[test]
    fn global_options_travel_with_the_call() {
        let global = Global {
            json: true,
            out_dir: Some(PathBuf::from("out dir")),
            threads: Some(3),
            device: Some(Device::Gpu),
            ..Global::default()
        };
        let call = invocation("tts", InputArg::Text("hi".into()), serde_json::json!({}));
        let (_, back) = round_trip(&call, &global);
        assert_eq!(back, global);
    }

    #[test]
    fn long_text_takes_stdin() {
        let text = "字".repeat(STDIN_TEXT_CHARS + 1);
        let call = invocation("tts", InputArg::Text(text.clone()), serde_json::json!({}));
        let (argv, stdin) = argv_of(&call, &global());
        assert_eq!(stdin, Stdin::Text(text));
        assert_eq!(argv.iter().filter(|a| *a == "-").count(), 1);
    }

    #[test]
    fn out_file_round_trips() {
        let mut call = invocation("matting", InputArg::Image("in.png".into()), serde_json::json!({}));
        call.out = Some("out.png".into());
        assert_eq!(round_trip(&call, &global()).0.out, Some("out.png".into()));
    }

    #[test]
    fn select_takes_the_value_with_or_without_its_label() {
        let root = build_command("test");
        for voice in ["zf_001", "zf_001（中文 · 女（zf_001））", " zf_001 "] {
            let parsed = parse(
                &root,
                vec!["miaocr-cli".into(), "tts".into(), "--voice".into(), voice.into(), "--text".into(), "hi".into()],
            )
            .expect("应能解析");
            let Parsed::App(call, _) = parsed else { panic!() };
            assert_eq!(call.params["voice"], "zf_001");
        }
        let err = parse(
            &root,
            vec!["miaocr-cli".into(), "tts".into(), "--voice".into(), "nope".into(), "--text".into(), "hi".into()],
        )
        .err()
        .expect("不存在的音色应报错");
        assert_eq!(err.kind(), ErrorKind::InvalidValue);
    }

    #[test]
    fn switches_take_true_or_false() {
        let root = build_command("test");
        for (text, value) in [("true", true), ("false", false)] {
            let parsed = parse(
                &root,
                vec!["miaocr-cli".into(), "asr".into(), "a.wav".into(), "--itn".into(), text.into()],
            )
            .expect("应能解析");
            let Parsed::App(call, _) = parsed else { panic!() };
            assert_eq!(call.params["itn"], Value::Bool(value));
        }
    }

    #[test]
    fn missing_or_double_input_is_a_usage_error() {
        let root = build_command("test");
        let err = parse(&root, vec!["miaocr-cli".into(), "tts".into()]).err().unwrap();
        assert!(format!("{err}").contains("--text"), "{err}");
        let err = parse(
            &root,
            vec!["miaocr-cli".into(), "ocr".into(), "a.png".into(), "--region".into(), "0,0,10,10".into()],
        )
        .err()
        .unwrap();
        assert!(format!("{err}").contains("一次只能给一种输入"), "{err}");
        assert_eq!(err.kind(), ErrorKind::InvalidValue);
    }

    #[test]
    fn region_strings_are_parsed() {
        assert_eq!(
            parse_region("10,20,300,200"),
            Some(InputArg::Region { x: 10, y: 20, w: 300, h: 200 })
        );
        assert_eq!(parse_region("0,0,0,5"), None, "宽高必须大于 0");
        assert_eq!(parse_region("1,2,3"), None);
    }

    #[test]
    fn stdout_cannot_carry_both_json_and_a_file() {
        let root = build_command("test");
        let err = parse(
            &root,
            vec!["miaocr-cli".into(), "matting".into(), "--json".into(), "a.png".into(), "-o".into(), "-".into()],
        )
        .err()
        .expect("--json 和 -o - 冲突");
        assert!(format!("{err}").contains("stdout"), "{err}");
    }

    #[test]
    fn models_commands_parse() {
        let root = build_command("test");
        let parsed = parse(
            &root,
            vec!["miaocr-cli".into(), "models".into(), "download".into(), "tts-kokoro".into(), "--json".into()],
        )
        .unwrap();
        assert_eq!(
            parsed,
            Parsed::Models(
                ModelsCommand::Download("tts-kokoro".into()),
                Global {
                    json: true,
                    ..Global::default()
                }
            )
        );
        let parsed = parse(&root, vec!["miaocr-cli".into(), "list".into()]).unwrap();
        assert_eq!(parsed, Parsed::List(Global::default()));
    }

    /// 清单把每个能力的开关都写明白了，别的 agent 照着就能用。
    #[test]
    fn catalog_describes_every_app() {
        let catalog = catalog("1.0", PathBuf::from("data"));
        let tts = catalog.apps.iter().find(|app| app.id == "tts").expect("有 tts");
        assert_eq!(tts.inputs, vec!["text"]);
        assert_eq!(tts.outputs, vec!["audio"]);
        let voice = tts.params.iter().find(|param| param.flag == "--voice").unwrap();
        assert_eq!(voice.kind, "select");
        assert!(voice.options.as_ref().is_some_and(|o| !o.is_empty()));
        assert!(tts.usage.starts_with("miaocr-cli tts --text"));
        assert!(!catalog.apps.iter().any(|app| app.id == "live-caption"), "实时字幕不能一次性跑");
        assert_eq!(catalog.apps.len(), apps::all().iter().filter(|a| a.meta().one_shot()).count());
    }
}
