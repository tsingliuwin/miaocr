//! 命令行程序的执行部分：初始化运行时、跑一次调用、把产出写成文件。
//! 问 AI 的工具不走这里：它把这个程序当子进程起（见 `client`），和别的 agent 一样。

use std::borrow::Cow;
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{bail, Context as _, Result};
use apps::{AppMeta, AudioPayload, CancelToken, Input, Output, ParamDef, Progress};
use modelhub::PackStatus;
use serde::Deserialize;

use crate::args::{Device, Global, InputArg, Invocation, ModelsCommand};
use crate::paths;
use crate::protocol::{CommandResult, ErrorCode, FileKind, FileInfo, PackInfo};

/// 初始化好的运行时。
pub struct Runtime {
    pub data_dir: PathBuf,
    /// 程序启动的时刻，用来算 `elapsed_ms`。
    pub started: Instant,
}

/// 要不要在 stderr 上打印各处的运行日志（`--verbose`）。
static VERBOSE: AtomicBool = AtomicBool::new(false);

/// 从 stdin 读进来的输入落成的临时文件，退出时删掉。
static TEMP_FILE: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
/// 这次运行用的数据目录（`--data-dir` 可能改掉它），临时文件跟着它走。
static DATA_DIR: OnceLock<PathBuf> = OnceLock::new();

fn log(message: &str) {
    if VERBOSE.load(Ordering::Relaxed) {
        eprintln!("{message}");
    }
}

/// 临时文件目录：数据目录下的 `tmp`（界面启动时会把它清空）。
fn tmp_dir() -> PathBuf {
    let dir = DATA_DIR.get().map(|dir| dir.join("tmp")).unwrap_or_else(paths::tmp_dir);
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// 初始化各个运行时：数据目录、模型中心、ONNX Runtime、音频引擎的日志、翻译用的大模型接口。
pub fn init(global: &Global, started: Instant) -> Result<Runtime> {
    VERBOSE.store(global.verbose, Ordering::Relaxed);
    let data_dir = global.data_dir.clone().unwrap_or_else(paths::data_dir);
    std::fs::create_dir_all(&data_dir)
        .with_context(|| format!("建不了数据目录 {}", data_dir.display()))?;
    let _ = DATA_DIR.set(data_dir.clone());
    let log: modelhub::LogFn = Arc::new(|message: &str| log(message));
    vision::init(data_dir.clone(), Arc::clone(&log), Arc::new(|| {}));
    modelhub::init(data_dir.join("models"), Arc::clone(&log));
    let audio_log = Arc::clone(&log);
    audio::set_log(Arc::new(move |message: &str| {
        // 引擎自己打出来的行已经带 `[audio] `，界面要用它区分来源；这里只要一份。
        let message = message.strip_prefix("[audio] ").unwrap_or(message);
        audio_log(&format!("[audio] {message}"));
    }));
    let settings = read_settings(&data_dir);
    infer::init(global.threads.unwrap_or_else(|| threads_or_default(settings.threads)));
    match global.device {
        Some(Device::Cpu) => infer::set_device(infer::Device::Cpu),
        Some(Device::Gpu) => infer::set_device(infer::Device::Gpu),
        None => {
            infer::apply_env_device();
        }
    }
    let llm = llm_config(&settings, &data_dir);
    apps::set_llm_config(apps::LlmConfig {
        base_url: llm.base_url,
        api_key: llm.api_key,
        model: llm.model,
    });
    log(&format!(
        "[cli] 初始化完成，用时 {} 毫秒",
        started.elapsed().as_millis()
    ));
    Ok(Runtime { data_dir, started })
}

/// 喵Agent 的设置文件（`settings.json`）里命令行用得着的两项。
#[derive(Deserialize, Default)]
#[serde(default)]
struct SettingsFile {
    /// 推理线程数，0 表示按核数。
    threads: usize,
    /// 大模型接口。旧版本的设置里没有这一项——那时它单独放在 `agent_config.json` 里，
    /// 界面启动时才会并进来，所以这里要会回落。
    agent: Option<LlmConfigFile>,
}

fn read_settings(data_dir: &Path) -> SettingsFile {
    std::fs::read(data_dir.join("settings.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn threads_or_default(threads: usize) -> usize {
    if threads == 0 {
        infer::default_threads()
    } else {
        threads
    }
}

/// 「截图翻译朗读」要的大模型接口：和喵Agent 用同一份设置，默认值也相同。
/// 不派生 `Debug`，免得哪天被整个打印出来。
#[derive(Clone, Deserialize)]
#[serde(default)]
struct LlmConfigFile {
    base_url: String,
    api_key: String,
    model: String,
}

impl Default for LlmConfigFile {
    fn default() -> Self {
        Self {
            base_url: "https://api.deepseek.com".into(),
            api_key: String::new(),
            model: "deepseek-chat".into(),
        }
    }
}

fn llm_config(settings: &SettingsFile, data_dir: &Path) -> LlmConfigFile {
    if std::env::var_os("MIAOCR_LLM_MOCK").is_some_and(|value| !value.is_empty()) {
        return LlmConfigFile {
            base_url: "mock://env".into(),
            ..LlmConfigFile::default()
        };
    }
    settings.agent.clone().unwrap_or_else(|| {
        std::fs::read(data_dir.join("agent_config.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    })
}

/// 跑一次调用。出错不返回 `Err`，而是包成失败的 [`CommandResult`]（调用方照样按 JSON 输出）。
pub fn run(runtime: &Runtime, invocation: &Invocation, global: &Global) -> CommandResult {
    let started = runtime.started;
    let Some(app) = apps::get(&invocation.app) else {
        return failure(
            started,
            "",
            ErrorCode::Internal,
            format!("没有「{}」这个能力，miaocr-cli list 看看有哪些", invocation.app),
        );
    };
    let input = match build_input(&invocation.input) {
        Ok(input) => input,
        Err(e) => return failure(started, app.meta().id, ErrorCode::BadInput, format!("{e:#}")),
    };
    let params = match normalize(app.meta(), &invocation.params) {
        Ok(params) => params,
        Err(e) => return failure(started, app.meta().id, ErrorCode::BadInput, format!("{e:#}")),
    };
    let missing = apps::missing_packs_for(app, &params);
    if !missing.is_empty() {
        let how: Vec<String> = missing
            .iter()
            .map(|id| format!("miaocr-cli models download {id}"))
            .collect();
        let mut result = CommandResult::fail(
            ErrorCode::MissingPacks,
            format!("模型包还没下载：{}。先运行 {}", missing.join("、"), how.join("，再 ")),
            elapsed_ms(started),
            missing.iter().map(|id| id.to_string()).collect(),
        );
        result.app = app.meta().id.to_string();
        return result;
    }
    let progress = CliProgress::new(global, started);
    let output = infer::guarded(|| app.run(input, &params, &progress, &CancelToken::new()));
    progress.finish();
    let output = match output {
        Ok(Ok(output)) => output,
        Ok(Err(e)) => return failure(started, app.meta().id, ErrorCode::ModelError, format!("{e:#}")),
        Err(e) => return failure(started, app.meta().id, ErrorCode::ModelError, format!("{e:#}")),
    };
    let saver = Saver {
        app: app.meta().id,
        out: invocation.out.clone(),
        out_dir: global.out_dir.as_deref(),
        data_dir: &runtime.data_dir,
        session: global.session.as_deref(),
    };
    match saver.save(output) {
        Ok((text, files)) => CommandResult::ok(app.meta().id, text, files, elapsed_ms(started)),
        Err(e) => failure(started, app.meta().id, ErrorCode::Internal, format!("{e:#}")),
    }
}

/// 失败的结果。`app` 是空串只在「没有这个能力」的时候。
fn failure(started: Instant, app: &str, code: ErrorCode, error: String) -> CommandResult {
    let mut result = CommandResult::fail(code, error, elapsed_ms(started), Vec::new());
    result.app = app.to_string();
    result
}

fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis() as u64
}

/// 补齐默认值、丢掉没定义的键，再查一下滑杆的取值范围。
fn normalize(meta: &AppMeta, params: &apps::Params) -> Result<apps::Params> {
    for (key, value) in params {
        let Some(def) = meta.params.defs.iter().find(|def| def.key() == key) else {
            continue;
        };
        if let ParamDef::Slider { min, max, .. } = def {
            if let Some(number) = value.as_f64() {
                if number < f64::from(*min) - 1e-6 || number > f64::from(*max) + 1e-6 {
                    bail!("--{key} 要在 {min} 到 {max} 之间，给的是 {number}");
                }
            }
        }
    }
    Ok(meta.params.normalize(params))
}

fn build_input(arg: &InputArg) -> Result<Input> {
    match arg {
        InputArg::Text(text) => {
            let text = if text == "-" {
                let mut text = String::new();
                std::io::stdin()
                    .read_to_string(&mut text)
                    .context("读 stdin 失败")?;
                text
            } else {
                text.clone()
            };
            if text.trim().is_empty() {
                bail!("要处理的文字是空的");
            }
            Ok(Input::Text(text))
        }
        InputArg::Image(path) => {
            let path = materialize(path, "png", false)?;
            let image = image::ImageReader::open(&*path)
                .with_context(|| format!("打不开图片 {}", path.display()))?
                .with_guessed_format()
                .with_context(|| format!("认不出 {} 的图片格式", path.display()))?
                .decode()
                .with_context(|| format!("解不了图片 {}", path.display()))?;
            Ok(Input::from_image(image, path.display().to_string()))
        }
        InputArg::Audio(path) => {
            let path = materialize(path, "wav", true)?;
            let pcm = audio::decode::decode_file(&path, &audio::cancel_token())
                .with_context(|| format!("读不了音频 {}", path.display()))?;
            Ok(Input::Audio(AudioPayload {
                samples: pcm.samples,
                sample_rate: pcm.sample_rate,
                source: path.display().to_string(),
            }))
        }
        InputArg::Region { x, y, w, h } => {
            let image =
                vision::capture_region(*x, *y, *w, *h).context("截屏失败，这块区域可能不在屏幕上")?;
            Ok(Input::from_image(image, format!("屏幕选区 {x},{y} {w}×{h}")))
        }
    }
}

/// 输入路径是 `-` 时把 stdin 的内容落成一个临时文件（解码器只认文件路径）。
fn materialize<'a>(
    path: &'a Path,
    extension: &str,
    sniff_audio: bool,
) -> Result<Cow<'a, Path>> {
    if path != Path::new("-") {
        return Ok(Cow::Borrowed(path));
    }
    let mut bytes = Vec::new();
    std::io::stdin()
        .read_to_end(&mut bytes)
        .context("读 stdin 失败")?;
    if bytes.is_empty() {
        bail!("stdin 上没有内容");
    }
    // 音频解码器按扩展名分流，所以要看一眼内容猜格式
    let extension = if sniff_audio {
        sniff_audio_extension(&bytes)
            .context("认不出 stdin 上的音频格式（支持 wav / mp3 / flac / ogg / m4a）")?
    } else {
        extension
    };
    let temp = tmp_dir().join(format!("miaocr-cli-{}-stdin.{extension}", std::process::id()));
    std::fs::write(&temp, &bytes).with_context(|| format!("写不了临时文件 {}", temp.display()))?;
    let slot = TEMP_FILE.get_or_init(|| Mutex::new(None));
    if let Ok(mut slot) = slot.lock() {
        *slot = Some(temp.clone());
    }
    Ok(Cow::Owned(temp))
}

/// 看文件头猜音频格式。
fn sniff_audio_extension(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() < 12 {
        return None;
    }
    if &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        return Some("wav");
    }
    if &bytes[0..4] == b"fLaC" {
        return Some("flac");
    }
    if &bytes[0..4] == b"OggS" {
        return Some("ogg");
    }
    if &bytes[0..3] == b"ID3" || (bytes[0] == 0xFF && bytes[1] & 0xE0 == 0xE0) {
        return Some("mp3");
    }
    if &bytes[4..8] == b"ftyp" {
        return Some("m4a");
    }
    None
}

/// 退出前清掉 stdin 落下来的临时文件。
pub fn cleanup() {
    if let Some(slot) = TEMP_FILE.get() {
        if let Ok(mut slot) = slot.lock() {
            if let Some(path) = slot.take() {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

/// 进度：stderr 是终端且没要安静时，在同一行上刷新「百分比  说明」；
/// 开了 `--verbose` 就每条都带时间另起一行，用来看时间花在哪。
struct CliProgress {
    show: bool,
    started: Instant,
    dirty: AtomicBool,
}

impl CliProgress {
    fn new(global: &Global, started: Instant) -> Self {
        Self {
            show: !global.quiet && std::io::stderr().is_terminal(),
            started,
            dirty: AtomicBool::new(false),
        }
    }

    fn finish(&self) {
        if self.dirty.load(Ordering::Relaxed) {
            let _ = write!(std::io::stderr(), "\r{}\r", " ".repeat(72));
        }
    }
}

impl Progress for CliProgress {
    fn report(&self, fraction: f32, message: &str) {
        let percent = (fraction.clamp(0.0, 1.0) * 100.0).round() as u32;
        if VERBOSE.load(Ordering::Relaxed) {
            log(&format!(
                "[cli] {:.2} 秒  {percent:>3}%  {message}",
                self.started.elapsed().as_secs_f64()
            ));
        }
        if !self.show {
            return;
        }
        let _ = write!(std::io::stderr(), "\r{percent:>3}%  {message}   ");
        self.dirty.store(true, Ordering::Relaxed);
    }
}

// ── 产出落盘 ───────────────────────────────────────────────────────────────

struct Saver<'a> {
    app: &'static str,
    out: Option<PathBuf>,
    /// `--out-dir` 指定的目录；没给就落到数据目录下 `output/<日期>` 里。
    out_dir: Option<&'a Path>,
    data_dir: &'a Path,
    /// 会话 id，进了产出文件名（见 `paths`）。
    session: Option<&'a str>,
}

enum Target {
    Stdout,
    File(PathBuf),
}

impl Saver<'_> {
    /// 把产出落盘：文字原样给，图片、音频写文件。返回给调用方的文字和产出清单。
    fn save(&self, output: Output) -> Result<(String, Vec<FileInfo>)> {
        match output {
            Output::Text(text) => Ok((text, Vec::new())),
            Output::Image(payload) => {
                let file = self.save_image(&payload.image)?;
                Ok((String::new(), vec![file]))
            }
            Output::Audio(payload) => {
                let file = self.save_audio(&payload)?;
                Ok((String::new(), vec![file]))
            }
            Output::Composite { text, image, audio } => {
                if image.is_some() && audio.is_some() && self.out.is_some() {
                    bail!("这个能力会产出图片和音频两个文件，-o 指定不过来；用 --out-dir 指定目录");
                }
                let mut files = Vec::new();
                if let Some(payload) = image {
                    files.push(self.save_image(&payload.image)?);
                }
                if let Some(payload) = audio {
                    files.push(self.save_audio(&payload)?);
                }
                Ok((text, files))
            }
        }
    }

    fn save_image(&self, image: &image::DynamicImage) -> Result<FileInfo> {
        let (width, height) = (image.width(), image.height());
        let (path, format) = match self.target("png")? {
            Target::Stdout => (PathBuf::from("-"), image::ImageFormat::Png),
            Target::File(path) => {
                // 按扩展名定格式；没写扩展名就补上 .png，写成了不认识的扩展名也按 PNG 存
                let mut format = path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .and_then(image::ImageFormat::from_extension);
                let mut path = path;
                if path.extension().is_none() {
                    path.set_extension("png");
                    format = Some(image::ImageFormat::Png);
                }
                (path, format.unwrap_or(image::ImageFormat::Png))
            }
        };
        // JPEG 不带透明通道
        let image = if format == image::ImageFormat::Jpeg {
            std::borrow::Cow::Owned(image::DynamicImage::ImageRgb8(image.to_rgb8()))
        } else {
            std::borrow::Cow::Borrowed(image)
        };
        let mut bytes = Vec::new();
        image
            .write_to(&mut std::io::Cursor::new(&mut bytes), format)
            .with_context(|| format!("编码图片失败（{}）", format_name(format)))?;
        self.write(&path, &bytes)?;
        Ok(FileInfo {
            kind: FileKind::Image,
            path,
            label: format!("图片 · {width}×{height}"),
            seconds: None,
            width: Some(width),
            height: Some(height),
        })
    }

    fn save_audio(&self, audio: &AudioPayload) -> Result<FileInfo> {
        let pcm = audio::Pcm {
            sample_rate: audio.sample_rate,
            samples: audio.samples.clone(),
        };
        let seconds = (pcm.samples.len() as f64 / f64::from(pcm.sample_rate.max(1))).max(0.0);
        let file = |path: PathBuf| FileInfo {
            kind: FileKind::Audio,
            path,
            label: format!("音频 · {seconds:.1} 秒"),
            seconds: Some(seconds),
            width: None,
            height: None,
        };
        match self.target("wav")? {
            Target::Stdout => {
                // WAV 的写入函数只认路径：先落到临时文件，再原样抄到 stdout
                let temp = tmp_dir().join(format!("miaocr-cli-{}-out.wav", std::process::id()));
                audio::wav::write(&temp, &pcm).context("写不出音频")?;
                let bytes = std::fs::read(&temp).with_context(|| format!("读不了 {}", temp.display()))?;
                let _ = std::fs::remove_file(&temp);
                self.write(Path::new("-"), &bytes)?;
                Ok(file(PathBuf::from("-")))
            }
            Target::File(mut path) => {
                // 现在只会写 WAV：没写扩展名就补上，写了别的扩展名直接报错，免得存出名不副实的文件
                match path.extension().and_then(|ext| ext.to_str()).map(str::to_ascii_lowercase) {
                    None => {
                        path.set_extension("wav");
                    }
                    Some(ext) if ext == "wav" => {}
                    Some(ext) => bail!("音频只能存成 .wav，-o 给的是 .{ext}"),
                }
                audio::wav::write(&path, &pcm)
                    .with_context(|| format!("写不了 {}", path.display()))?;
                Ok(file(path))
            }
        }
    }

    /// 产出写到哪：`-o` 给了就用它（`-` 是 stdout），`--out-dir` 给了就放进那个目录，
    /// 否则落到数据目录下当天的 `output/<日期>` 里。文件名见 [`paths::output_file_name`]。
    fn target(&self, extension: &str) -> Result<Target> {
        match &self.out {
            Some(path) if path == Path::new("-") => Ok(Target::Stdout),
            Some(path) => {
                create_parent(path)?;
                Ok(Target::File(path.clone()))
            }
            None => {
                let at = SystemTime::now();
                let name = paths::output_file_name(self.session, self.app, at);
                let path = match self.out_dir {
                    Some(dir) => paths::unused_path_in(dir, &name, extension),
                    None => paths::next_output_path(self.data_dir, self.session, self.app, extension, at),
                }
                .with_context(|| format!("定不了 {} 的产出位置", self.app))?;
                Ok(Target::File(path))
            }
        }
    }

    fn write(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        if path == Path::new("-") {
            std::io::stdout()
                .write_all(bytes)
                .context("往 stdout 写产出失败")?;
        } else {
            std::fs::write(path, bytes).with_context(|| format!("写不了 {}", path.display()))?;
        }
        Ok(())
    }
}

fn create_parent(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("建不了目录 {}", parent.display()))?;
    }
    Ok(())
}

fn format_name(format: image::ImageFormat) -> &'static str {
    match format {
        image::ImageFormat::Png => "png",
        image::ImageFormat::Jpeg => "jpg",
        image::ImageFormat::WebP => "webp",
        image::ImageFormat::Bmp => "bmp",
        image::ImageFormat::Tiff => "tiff",
        _ => "图片",
    }
}

// ── 模型包 ─────────────────────────────────────────────────────────────────

/// `models list` 的内容。
pub fn packs() -> Vec<PackInfo> {
    modelhub::snapshots()
        .into_iter()
        .map(|snapshot| {
            let pack = snapshot.pack;
            let (status, error) = match &snapshot.status {
                PackStatus::Ready => ("ready", None),
                PackStatus::Missing { .. } | PackStatus::Unknown => ("missing", None),
                PackStatus::Downloading { .. } => ("downloading", None),
                PackStatus::Failed(message) => ("failed", Some(message.clone())),
            };
            PackInfo {
                id: pack.id.to_string(),
                name: pack.name.clone(),
                category: pack.category.label().to_string(),
                description: pack.description.clone(),
                license: pack.license.clone(),
                bytes: pack.total_bytes,
                status: status.into(),
                used_bytes: snapshot.used_bytes,
                error,
                apps: apps::all()
                    .iter()
                    .filter(|app| app.meta().packs.contains(&pack.id))
                    .map(|app| app.meta().id.to_string())
                    .collect(),
            }
        })
        .collect()
}

/// `models` 下面的几个命令。进度打在 stderr 上；出错时返回的文字直接可以给用户看。
pub fn models(command: &ModelsCommand, global: &Global) -> Result<(), String> {
    match command {
        ModelsCommand::List => Ok(()),
        ModelsCommand::Verify(id) => modelhub::verify(id),
        ModelsCommand::Remove(id) => {
            modelhub::remove(id)?;
            // 删除在后台线程上做，等它做完
            for _ in 0..150 {
                match modelhub::status(id) {
                    PackStatus::Ready | PackStatus::Downloading { .. } => {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    _ => return Ok(()),
                }
            }
            Ok(())
        }
        ModelsCommand::Download(id) => download(id, global),
    }
}

/// 下载（或续传）一个模型包，一直等到下完、失败或者被暂停。
fn download(id: &str, global: &Global) -> Result<(), String> {
    modelhub::install(id)?;
    let show = !global.quiet && std::io::stderr().is_terminal();
    let mut idle_rounds = 0;
    loop {
        match modelhub::status(id) {
            PackStatus::Ready => {
                if show {
                    let _ = write!(std::io::stderr(), "\r{}\r", " ".repeat(72));
                }
                return Ok(());
            }
            PackStatus::Failed(message) => return Err(format!("下载失败：{message}")),
            PackStatus::Downloading { done, total, speed_bps, .. } => {
                idle_rounds = 0;
                if show && total > 0 {
                    let _ = write!(
                        std::io::stderr(),
                        "\r下载中 {:>3}%  {} / {}  {}   ",
                        (done as f64 / total as f64 * 100.0).round() as u32,
                        modelhub::format_bytes(done),
                        modelhub::format_bytes(total),
                        modelhub::format_speed(speed_bps),
                    );
                }
            }
            // `install` 返回之前状态已经是「下载中」，这里看到「未下载」说明安装线程停了
            //（暂停，或者一眨眼就下完了）。给它一点时间，别急着判失败
            PackStatus::Missing { .. } | PackStatus::Unknown => {
                idle_rounds += 1;
                if idle_rounds > 10 {
                    return Err("下载没有开始（可能被暂停了），再运行一次可以续传".into());
                }
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_formats_are_sniffed_from_the_header() {
        assert_eq!(sniff_audio_extension(b"RIFF\0\0\0\0WAVEfmt "), Some("wav"));
        assert_eq!(sniff_audio_extension(b"fLaC\0\0\0\0\0\0\0\0"), Some("flac"));
        assert_eq!(sniff_audio_extension(b"OggS\0\0\0\0\0\0\0\0"), Some("ogg"));
        assert_eq!(sniff_audio_extension(b"ID3\0\0\0\0\0\0\0\0\0"), Some("mp3"));
        assert_eq!(sniff_audio_extension(b"\xFF\xFB\x90\x64\0\0\0\0\0\0\0\0"), Some("mp3"));
        assert_eq!(sniff_audio_extension(b"\0\0\0\x18ftypisom\0\0"), Some("m4a"));
        assert_eq!(sniff_audio_extension(b"\x89PNG\r\n\x1a\n\0\0\0"), None);
        assert_eq!(sniff_audio_extension(b"RIFF"), None, "太短的不猜");
    }

    #[test]
    fn slider_values_outside_their_range_are_rejected() {
        let tts = apps::get("tts").expect("应登记语音合成").meta();
        let too_fast = normalize(tts, &serde_json::from_value(serde_json::json!({ "speed": 9.0 })).unwrap());
        assert!(too_fast.unwrap_err().to_string().contains("--speed 要在 0.5 到 2"));
        let params = normalize(tts, &serde_json::from_value(serde_json::json!({ "speed": 1.5 })).unwrap()).unwrap();
        assert_eq!(params["speed"], serde_json::json!(1.5));
        assert_eq!(params["voice"], serde_json::json!("zf_001"), "没给的键补默认值");
    }

    #[test]
    fn the_llm_config_file_tolerates_missing_fields() {
        let parsed: LlmConfigFile = serde_json::from_str(r#"{"model":"x"}"#).unwrap();
        assert_eq!(parsed.model, "x");
        assert_eq!(parsed.base_url, "https://api.deepseek.com");
        assert_eq!(parsed.api_key, "");
    }

    fn tone() -> Output {
        Output::Audio(AudioPayload {
            samples: vec![0.0; 2400],
            sample_rate: 2400,
            source: "测试".into(),
        })
    }

    /// 不指定位置时，产出落到数据目录下当天的 `output/<日期>` 里，文件名带着会话 id、能力和时分秒；
    /// `--out-dir` 指定了就放进那个目录；文字原样返回。
    #[test]
    fn text_outputs_come_back_as_is_and_files_land_in_the_output_dir() {
        let dir = std::env::temp_dir().join(format!("miaocr-cli-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("out")).unwrap();
        let saver = Saver {
            app: "tts-test",
            out: None,
            out_dir: None,
            data_dir: &dir,
            session: Some("20261217-154102"),
        };
        let (text, files) = saver.save(tone()).unwrap();
        assert_eq!(text, "");
        assert_eq!(files.len(), 1);
        let file = &files[0];
        assert_eq!(file.kind, FileKind::Audio);
        assert_eq!(file.seconds, Some(1.0));
        let path = &file.path;
        assert!(path.starts_with(dir.join("output")), "{}", path.display());
        assert_eq!(path.parent().unwrap().parent(), Some(dir.join("output").as_path()));
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        assert!(
            name.starts_with("20261217-154102-tts-test-") && name.ends_with(".wav"),
            "{name}"
        );
        let pcm = audio::wav::read(path).unwrap();
        assert_eq!(pcm.samples.len(), 2400);

        let (text, files) = saver.save(Output::Text("你好".into())).unwrap();
        assert_eq!(text, "你好");
        assert!(files.is_empty());

        // 没有会话 id 时文件名只有能力和时分秒
        let anonymous = Saver {
            app: "tts-test",
            out: None,
            out_dir: None,
            data_dir: &dir,
            session: None,
        };
        let (_, files) = anonymous.save(tone()).unwrap();
        let name = files[0].path.file_name().unwrap().to_string_lossy().to_string();
        assert!(name.starts_with("tts-test-") && !name.starts_with("2026"), "{name}");

        // `--out-dir`：直接放进指定的目录
        let out_dir = dir.join("out");
        let into_dir = Saver {
            app: "tts-test",
            out: None,
            out_dir: Some(&out_dir),
            data_dir: &dir,
            session: Some("20261217-154102"),
        };
        let (_, files) = into_dir.save(tone()).unwrap();
        assert_eq!(files[0].path.parent(), Some(out_dir.as_path()));

        // `-o` 不带扩展名时补上；带了别的扩展名就报错（现在只会写 WAV）
        let plain = Saver {
            app: "tts-test",
            out: Some(out_dir.join("plain")),
            out_dir: Some(&out_dir),
            data_dir: &dir,
            session: None,
        };
        let (_, files) = plain.save(tone()).unwrap();
        assert!(files[0].path.to_string_lossy().ends_with("plain.wav"));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn audio_refuses_other_extensions() {
        let dir = std::env::temp_dir().join(format!("miaocr-cli-test-{}", std::process::id()));
        let saver = Saver {
            app: "tts-test",
            out: Some(dir.join("x.mp3")),
            out_dir: None,
            data_dir: &dir,
            session: None,
        };
        let err = saver.save(tone()).unwrap_err();
        assert!(err.to_string().contains("只能存成 .wav"), "{err}");
    }

    /// 大模型接口以设置文件为准；设置里没有（旧版本单独放的 `agent_config.json`）就回落到旧文件。
    #[test]
    fn llm_config_comes_from_settings_and_falls_back_to_the_old_file() {
        let dir = std::env::temp_dir().join(format!("miaocr-cli-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let settings: SettingsFile = serde_json::from_str(r#"{"threads":3,"agent":{"model":"a","api_key":"k1"}}"#).unwrap();
        let llm = llm_config(&settings, &dir);
        assert_eq!(llm.model, "a");
        assert_eq!(llm.api_key, "k1");
        assert_eq!(llm.base_url, "https://api.deepseek.com");
        assert_eq!(settings.threads, 3);

        let without_agent: SettingsFile = serde_json::from_str(r#"{"threads":0}"#).unwrap();
        assert!(without_agent.agent.is_none());
        assert_eq!(llm_config(&without_agent, &dir).api_key, "", "没有旧文件就是默认值");

        std::fs::write(dir.join("agent_config.json"), r#"{"api_key":"old"}"#).unwrap();
        assert_eq!(llm_config(&without_agent, &dir).api_key, "old");

        let _ = std::fs::remove_dir_all(dir);
    }
}
