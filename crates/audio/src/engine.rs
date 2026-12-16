//! 外置音频引擎（`miaocr-audio-engine` 子进程）的客户端。
//!
//! 协议见 `crates/audio-engine/src/protocol.rs`：stdin 一行一个 JSON 请求，
//! stdout 一行一个 JSON 响应（中间会夹进度事件），采样用 base64 的小端 f32 传。
//! 引擎进程按需启动、常驻复用，退出后下次调用自动重启；取消请求随时可以插队发过去。

use std::fmt;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use serde_json::{Map, Value};

/// 日志回调：引擎写到 stderr 的内容转交给它（主程序接到 run.log）。
pub type LogFn = Arc<dyn Fn(&str) + Send + Sync>;

/// 取消信号：置位后正在进行的引擎请求会被叫停。
/// 做成 `Arc` 是因为盯取消的线程要持有它的一份。
pub type Cancel = Arc<AtomicBool>;

/// 新建一个没有置位的取消信号。
pub fn cancel_token() -> Cancel {
    Arc::new(AtomicBool::new(false))
}

static ENGINE: Mutex<Option<Arc<EngineProcess>>> = Mutex::new(None);
static LOG: Mutex<Option<LogFn>> = Mutex::new(None);

#[cfg(windows)]
const EXE_NAME: &str = "miaocr-audio-engine.exe";
#[cfg(not(windows))]
const EXE_NAME: &str = "miaocr-audio-engine";

/// Windows 上不弹控制台窗口。
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 设置日志回调（在主程序初始化时调用一次）。
pub fn set_log(log: LogFn) {
    *LOG.lock().unwrap_or_else(|e| e.into_inner()) = Some(log);
}

fn log(message: &str) {
    if let Some(callback) = LOG.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        callback(message);
    }
}

/// crate 里的其他模块（录音、播放）也把日志交到这里。
pub(crate) fn log_line(message: &str) {
    log(message);
}

/// 用户取消了这次调用。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cancelled;

impl fmt::Display for Cancelled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("已取消")
    }
}

impl std::error::Error for Cancelled {}

pub fn cancelled() -> anyhow::Error {
    anyhow::Error::new(Cancelled)
}

pub fn is_cancelled(err: &anyhow::Error) -> bool {
    err.is::<Cancelled>()
}

/// 引擎所在的位置：优先用环境变量 `MIAOCR_AUDIO_ENGINE` 指定的（测试和自定义安装用），
/// 其次是主程序旁边的（开发目录或打包目录里的 `audio-engine/`），
/// 最后是 modelhub 下载安装的引擎包。
pub fn engine_path() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(path) = std::env::var_os("MIAOCR_AUDIO_ENGINE") {
        candidates.push(PathBuf::from(path));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join(EXE_NAME));
            candidates.push(dir.join("audio-engine").join(EXE_NAME));
        }
    }
    candidates.push(modelhub::file_path(&format!("engine/audio/{EXE_NAME}")));
    candidates.into_iter().find(|path| path.is_file())
}

/// 引擎是不是已经装好（在主程序旁边，或由模型管理下载）。
pub fn engine_available() -> bool {
    engine_path().is_some()
}

struct EngineProcess {
    /// 一次只跑一个请求：响应靠 id 对号，交错着读会把别人的响应吞掉。
    busy: Mutex<()>,
    child: Mutex<Child>,
    stdin: Mutex<ChildStdin>,
    stdout: Mutex<BufReader<ChildStdout>>,
    next_id: AtomicU64,
    alive: AtomicBool,
}

impl EngineProcess {
    fn spawn() -> Result<Self> {
        let path = engine_path().context(no_engine_message())?;
        let mut command = Command::new(&path);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = command
            .spawn()
            .with_context(|| format!("启动音频引擎失败：{}", path.display()))?;
        let stdin = child.stdin.take().context("拿不到引擎的 stdin")?;
        let stdout = child.stdout.take().context("拿不到引擎的 stdout")?;
        let stderr = child.stderr.take();
        if let Some(stderr) = stderr {
            std::thread::Builder::new()
                .name("audio-engine-log".into())
                .spawn(move || {
                    let reader = BufReader::new(stderr);
                    for line in reader.lines().map_while(Result::ok) {
                        log(&format!("[audio-engine] {line}"));
                    }
                })
                .ok();
        }
        let engine = Self {
            busy: Mutex::new(()),
            child: Mutex::new(child),
            stdin: Mutex::new(stdin),
            stdout: Mutex::new(BufReader::new(stdout)),
            next_id: AtomicU64::new(1),
            alive: AtomicBool::new(true),
        };
        // 启动握手：确认协议对得上。
        let pong = engine.call("ping", Map::new(), None)?;
        let version = pong
            .get("version")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        log(&format!("[audio] 引擎已启动：sherpa-onnx {version}"));
        Ok(engine)
    }

    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
            && self
                .child
                .lock()
                .map(|mut child| child.try_wait().map(|s| s.is_none()).unwrap_or(false))
                .unwrap_or(false)
    }

    /// 把一行请求写到引擎的 stdin。`params` 里已经带好了 id 和 method。
    fn write(&self, request: Map<String, Value>) -> Result<()> {
        let line = Value::Object(request).to_string();
        let mut stdin = self.stdin.lock().unwrap_or_else(|e| e.into_inner());
        let result = stdin
            .write_all(line.as_bytes())
            .and_then(|_| stdin.write_all(b"\n"))
            .and_then(|_| stdin.flush());
        if result.is_err() {
            self.alive.store(false, Ordering::SeqCst);
        }
        result.context("向音频引擎发送请求失败")
    }

    /// 取一个请求号，把 id 和 method 填进参数。
    fn prepare(&self, method: &str, mut params: Map<String, Value>) -> (u64, Map<String, Value>) {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        params.insert("id".into(), Value::from(id));
        params.insert("method".into(), Value::from(method));
        (id, params)
    }

    /// 只写请求，不等响应。响应会被正在等待的那个请求当成无关行跳过。
    fn send(&self, method: &str, params: Map<String, Value>) -> Result<()> {
        let (_, request) = self.prepare(method, params);
        self.write(request)
    }

    /// 发请求并等到对应的响应；途中的进度事件交给 `progress`。
    fn call(
        &self,
        method: &str,
        params: Map<String, Value>,
        progress: Option<&dyn Fn(f32)>,
    ) -> Result<Map<String, Value>> {
        let (id, request) = self.prepare(method, params);
        self.write(request)?;
        self.wait_for(id, progress)
    }

    /// 等 `id` 号请求的响应。
    fn wait_for(&self, id: u64, progress: Option<&dyn Fn(f32)>) -> Result<Map<String, Value>> {
        let mut stdout = self.stdout.lock().unwrap_or_else(|e| e.into_inner());
        let mut buffer = String::new();
        loop {
            buffer.clear();
            let read = stdout.read_line(&mut buffer);
            if !matches!(read, Ok(n) if n > 0) {
                self.alive.store(false, Ordering::SeqCst);
                let _ = self.child.lock().map(|mut child| child.kill());
                return Err(anyhow!("音频引擎意外退出，请重试"));
            }
            let value: Value = match serde_json::from_str(buffer.trim()) {
                Ok(value) => value,
                Err(_) => continue,
            };
            if let Some(fraction) = value.get("progress").and_then(Value::as_f64) {
                if let Some(callback) = progress {
                    callback(fraction as f32);
                }
                continue;
            }
            if value.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            return interpret(value);
        }
    }
}

fn interpret(value: Value) -> Result<Map<String, Value>> {
    if value
        .get("cancelled")
        .and_then(Value::as_bool)
        .is_some_and(|cancelled| cancelled)
    {
        return Err(cancelled());
    }
    if value
        .get("ok")
        .and_then(Value::as_bool)
        .is_some_and(|ok| ok)
    {
        return Ok(value.as_object().cloned().unwrap_or_default());
    }
    let message = value
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("音频引擎返回了无法识别的内容")
        .to_string();
    Err(anyhow!(message))
}

fn no_engine_message() -> String {
    "找不到音频引擎 miaocr-audio-engine。开发时先运行 scripts/build-audio.ps1；\
     正式版在「模型管理」里下载「音频引擎」"
        .to_string()
}

/// 取可用的引擎进程（没有或已退出就重新启动）。
fn process() -> Result<Arc<EngineProcess>> {
    let mut guard = ENGINE.lock().unwrap_or_else(|e| e.into_inner());
    let reusable = guard.as_ref().is_some_and(|engine| engine.is_alive());
    if !reusable {
        *guard = Some(Arc::new(EngineProcess::spawn()?));
    }
    Ok(guard.as_ref().map(Arc::clone).expect("引擎刚放进去"))
}

/// 取消引擎正在处理的那一个请求（不知道是哪个时的兜底；正常流程里取消都带着目标 id）。
pub fn cancel_current() {
    let engine = ENGINE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(Arc::clone);
    if let Some(engine) = engine {
        let _ = engine.send("cancel", Map::new());
    }
}

/// 结束引擎进程（主程序退出、删除或更新引擎包之前调用）。
pub fn shutdown_engine() {
    let engine = ENGINE.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(engine) = engine {
        engine.alive.store(false, Ordering::SeqCst);
        if let Ok(mut child) = engine.child.lock() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// 发一个请求并等响应：`cancel` 置位时让引擎停手，`progress` 收到 0 到 1 的进度。
fn request(
    method: &str,
    params: Map<String, Value>,
    progress: Option<&dyn Fn(f32)>,
    cancel: &Cancel,
) -> Result<Map<String, Value>> {
    if cancel.load(Ordering::SeqCst) {
        return Err(cancelled());
    }
    let engine = process()?;
    // 排队：前一个请求读完响应才轮到这一个。
    let _queued = engine.busy.lock().unwrap_or_else(|e| e.into_inner());
    if cancel.load(Ordering::SeqCst) {
        return Err(cancelled());
    }
    let (id, request) = engine.prepare(method, params);
    engine.write(request)?;
    // 另起一个小线程盯着取消信号：调用方阻塞在读响应上，自己看不到它。
    let done = Arc::new(AtomicBool::new(false));
    let watcher = {
        let engine = Arc::clone(&engine);
        let done = Arc::clone(&done);
        let cancel = Arc::clone(cancel);
        std::thread::Builder::new()
            .name("audio-cancel".into())
            .spawn(move || loop {
                if done.load(Ordering::SeqCst) {
                    break;
                }
                if cancel.load(Ordering::SeqCst) {
                    let _ = engine.send("cancel", map_entry("target", Value::from(id)));
                    break;
                }
                std::thread::sleep(Duration::from_millis(40));
            })
    };
    let result = engine.wait_for(id, progress);
    done.store(true, Ordering::SeqCst);
    if let Ok(watcher) = watcher {
        let _ = watcher.join();
    }
    result
}

fn map_entry(key: &str, value: Value) -> Map<String, Value> {
    let mut map = Map::new();
    map.insert(key.to_string(), value);
    map
}

/// 发一个请求并等响应，不盯取消信号：流式识别每块几十毫秒推一次，
/// 每次都起一个盯取消的线程不划算。排队规则和 [`request`] 一样。
pub(crate) fn call_direct(method: &str, params: Map<String, Value>) -> Result<Map<String, Value>> {
    let engine = process()?;
    let _queued = engine.busy.lock().unwrap_or_else(|e| e.into_inner());
    let (id, request) = engine.prepare(method, params);
    engine.write(request)?;
    engine.wait_for(id, None)
}

/// 路径转成引擎能吃的字符串：UTF-8 + 正斜杠。
fn path_string(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

pub(crate) fn encode_samples(samples: &[f32]) -> String {
    let mut bytes = Vec::with_capacity(samples.len() * 4);
    for sample in samples {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    BASE64.encode(bytes)
}

fn decode_samples(value: &Value) -> Result<Vec<f32>> {
    let text = value.as_str().context("引擎返回的 samples 不是字符串")?;
    let bytes = BASE64
        .decode(text)
        .context("引擎返回的 samples 不是合法的 base64")?;
    if bytes.len() % 4 != 0 {
        return Err(anyhow!("引擎返回的 samples 长度不对"));
    }
    Ok(bytes
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect())
}

/// 预热：把识别模型加载进引擎。失败会返回具体原因（模型缺失、引擎缺失等）。
pub fn ping() -> Result<String> {
    let response = request("ping", Map::new(), None, &cancel_token())?;
    Ok(response
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string())
}

/// 引擎缓存键的一部分：模型目录。
pub(crate) fn model_dir(rel: &str) -> String {
    path_string(&modelhub::file_path(rel))
}

pub(crate) fn transcribe_raw(
    samples: &[f32],
    params: Map<String, Value>,
    progress: &dyn Fn(f32),
    cancel: &Cancel,
) -> Result<Map<String, Value>> {
    let mut params = params;
    params.insert("sample_rate".into(), Value::from(16000));
    params.insert("samples".into(), Value::from(encode_samples(samples)));
    request("transcribe", params, Some(progress), cancel)
}

pub(crate) fn synthesize_raw(
    text: &str,
    params: Map<String, Value>,
    progress: &dyn Fn(f32),
    cancel: &Cancel,
) -> Result<(Vec<f32>, u32, f64)> {
    let mut params = params;
    params.insert("text".into(), Value::from(text));
    let response = request("synthesize", params, Some(progress), cancel)?;
    let samples = decode_samples(response.get("samples").context("引擎没有返回音频")?)?;
    let sample_rate = response
        .get("sample_rate")
        .and_then(Value::as_u64)
        .unwrap_or(24000) as u32;
    let elapsed = response
        .get("elapsed")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    Ok((samples, sample_rate, elapsed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interpret_handles_ok_error_and_cancel() {
        let mut ok = Map::new();
        ok.insert("ok".into(), Value::Bool(true));
        assert!(interpret(Value::Object(ok)).is_ok());

        let mut error = Map::new();
        error.insert("ok".into(), Value::Bool(false));
        error.insert("error".into(), Value::from("模型缺失"));
        assert_eq!(
            interpret(Value::Object(error)).unwrap_err().to_string(),
            "模型缺失"
        );

        let mut cancelled_response = Map::new();
        cancelled_response.insert("ok".into(), Value::Bool(true));
        cancelled_response.insert("cancelled".into(), Value::Bool(true));
        assert!(is_cancelled(
            &interpret(Value::Object(cancelled_response)).unwrap_err()
        ));
    }

    #[test]
    fn samples_round_trip_through_base64() {
        let samples = [0.0f32, 0.5, -1.0, 0.25];
        let encoded = encode_samples(&samples);
        assert_eq!(decode_samples(&Value::from(encoded)).unwrap(), samples);
        assert!(decode_samples(&Value::from("不是 base64")).is_err());
    }

    #[test]
    fn cancel_is_recognised_as_cancelled() {
        assert!(is_cancelled(&cancelled()));
        assert_eq!(cancelled().to_string(), "已取消");
    }
}
