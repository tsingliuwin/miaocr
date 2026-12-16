//! 行式 JSON 协议：stdin 每行一个请求，stdout 每行一个响应或事件。
//!
//! ```text
//! 请求  {"id": 1, "method": "ping"}
//! 响应  {"id": 1, "ok": true, ...}  /  {"id": 1, "ok": false, "error": "..."}
//!        {"id": 1, "ok": true, "cancelled": true}   这个请求被取消了
//! 事件  {"event": "progress", "id": 1, "progress": 0.4}
//! 取消  {"id": 9, "method": "cancel", "target": 1}  让 1 号请求停手
//! ```
//!
//! 流式识别是一个有状态的会话，同一时间只有一路：
//!
//! ```text
//! {"method": "stream_open", "model_dir": "...", "vad_model": "..."}           新建一路
//! {"method": "stream_push", "samples": "<base64 f32>"}   喂一块 16 kHz 采样，返回 partial / final
//! {"method": "stream_close"}                                                   收尾并结束
//! ```
//!
//! 采样一律用 base64 编码的小端 f32，不在进程之间传文件路径。
//! 请求在工作线程里顺序执行，读 stdin 的线程不会被阻塞，所以合成途中还能收到取消。
//! 取消带着目标请求的 id：它可能比目标请求本身更早被工作线程看到，
//! 所以任务开始时只清掉「针对别人」的取消，不能一刀切。
//! 已加载的模型留在进程里复用（换目录或线程数才重新加载），主程序退出关闭 stdin 后引擎自然结束。

use std::io::{self, BufRead, Write};
use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use serde_json::{json, Map, Value};
use sherpa_onnx::{GenerationConfig, OfflineRecognizer, OfflineTts, OnlineRecognizer, VoiceActivityDetector};

use crate::engine;
use crate::live::{LiveEvent, LiveSession};

/// 识别输入固定 16 kHz：VAD 的窗口按 16 kHz 配置，主程序负责重采样。
const ASR_SAMPLE_RATE: i32 = 16000;
/// 取消哨兵：出错信息等于它时按「已取消」回应。
const CANCELLED: &str = "__cancelled__";
/// 没有待处理的取消。
const CANCEL_NONE: i64 = -1;
/// 取消当前正在跑的那个请求（`target` 省略或为 null 时）。
const CANCEL_ANY: i64 = 0;

struct Output(Arc<Mutex<io::Stdout>>);

impl Clone for Output {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl Output {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(io::stdout())))
    }

    fn send(&self, value: &Value) {
        let line = value.to_string();
        if let Ok(mut out) = self.0.lock() {
            let _ = writeln!(out, "{line}");
            let _ = out.flush();
        }
    }

    fn ok(&self, id: &Value, mut payload: Map<String, Value>) {
        payload.insert("id".into(), id.clone());
        payload.insert("ok".into(), Value::Bool(true));
        self.send(&Value::Object(payload));
    }

    fn error(&self, id: &Value, message: impl std::fmt::Display) {
        self.send(&json!({ "id": id, "ok": false, "error": message.to_string() }));
    }

    fn progress(&self, id: &Value, progress: f32) {
        self.send(&json!({ "event": "progress", "id": id, "progress": progress }));
    }
}

struct Job {
    id: Value,
    method: String,
    params: Map<String, Value>,
}

/// 工作线程独占的状态，不需要加锁；只有取消标志会跨线程读写。
struct Worker {
    out: Output,
    /// 待处理的取消：`CANCEL_NONE`、`CANCEL_ANY`，或目标请求的 id。
    cancel: Arc<AtomicI64>,
    asr: Option<(String, OfflineRecognizer)>,
    tts: Option<(String, OfflineTts)>,
    vad: Option<(String, VoiceActivityDetector)>,
    /// 流式识别器，按目录和线程数缓存。
    online: Option<(String, OnlineRecognizer)>,
    /// 正在进行的那一路流式识别。
    stream: Option<LiveSession>,
}

fn map<const N: usize>(entries: [(&str, Value); N]) -> Map<String, Value> {
    entries
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect()
}

fn cancelled() -> anyhow::Error {
    anyhow!("{CANCELLED}")
}

/// 解析一行请求；失败时带上能拿到的 id（拿不到就是 null）。
fn parse_request(line: &str) -> std::result::Result<Job, (Value, String)> {
    let value: Value =
        serde_json::from_str(line).map_err(|e| (Value::Null, format!("请求不是合法 JSON：{e}")))?;
    let mut object = value
        .as_object()
        .cloned()
        .ok_or((Value::Null, "请求必须是 JSON 对象".to_string()))?;
    let method = object
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let id = object.remove("id").unwrap_or(Value::Null);
    if method.is_empty() {
        return Err((id, "请求缺少 method".to_string()));
    }
    object.remove("method");
    Ok(Job {
        id,
        method,
        params: object,
    })
}

/// base64 的小端 f32 → 采样。
fn decode_samples(value: &Value) -> Result<Vec<f32>> {
    let text = value.as_str().context("samples 必须是 base64 字符串")?;
    let bytes = BASE64.decode(text).context("samples 不是合法的 base64")?;
    if bytes.len() % 4 != 0 {
        bail!("samples 长度不是 4 的倍数");
    }
    let samples: Vec<f32> = bytes
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    if samples.iter().any(|s| !s.is_finite()) {
        bail!("samples 里有非有限值");
    }
    Ok(samples)
}

/// 一次流式推送的结果：当前这句的中间文字、断句时的最终文字、起止时间（秒）。
fn live_payload(event: LiveEvent) -> Map<String, Value> {
    map([
        ("partial", json!(event.partial)),
        (
            "final",
            event.final_text.map(Value::String).unwrap_or(Value::Null),
        ),
        ("start", json!(event.start)),
        ("end", json!(event.end)),
    ])
}

pub fn run() -> Result<()> {
    let out = Output::new();
    let cancel = Arc::new(AtomicI64::new(CANCEL_NONE));
    let (tx, rx) = mpsc::channel::<Job>();
    {
        let out = out.clone();
        let cancel = cancel.clone();
        std::thread::Builder::new()
            .name("audio-engine".into())
            .spawn(move || {
                let mut worker = Worker {
                    out,
                    cancel,
                    asr: None,
                    tts: None,
                    vad: None,
                    online: None,
                    stream: None,
                };
                for job in rx {
                    worker.execute(job);
                }
            })
            .context("无法启动工作线程")?;
    }

    let stdin = io::stdin();
    let mut lines = stdin.lock();
    let mut line = String::new();
    loop {
        line.clear();
        let n = lines.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match parse_request(trimmed) {
            Ok(job) => {
                if job.method == "cancel" {
                    let target = job
                        .params
                        .get("target")
                        .and_then(Value::as_i64)
                        .unwrap_or(CANCEL_ANY);
                    cancel.store(target, Ordering::SeqCst);
                    out.ok(&job.id, map([("cancelled", json!(target))]));
                } else if tx.send(job).is_err() {
                    break;
                }
            }
            Err((id, message)) => out.error(&id, message),
        }
    }
    Ok(())
}

impl Worker {
    fn param<'a>(params: &'a Map<String, Value>, key: &str) -> Result<&'a Value> {
        params.get(key).with_context(|| format!("缺少参数：{key}"))
    }

    fn threads(params: &Map<String, Value>) -> i32 {
        params
            .get("threads")
            .and_then(Value::as_i64)
            .map_or(2, |n| n.clamp(1, 32) as i32)
    }

    /// 这个请求是否已被取消。
    fn is_cancelled(&self, id: &Value) -> bool {
        match self.cancel.load(Ordering::SeqCst) {
            CANCEL_NONE => false,
            CANCEL_ANY => true,
            target => id.as_i64() == Some(target),
        }
    }

    fn execute(&mut self, job: Job) {
        // 取消可能比请求本身先到：只丢掉针对别人的，针对自己的要留着。
        let pending = self.cancel.load(Ordering::SeqCst);
        if pending > CANCEL_ANY && job.id.as_i64() != Some(pending) {
            self.cancel.store(CANCEL_NONE, Ordering::SeqCst);
        }
        let Job { id, method, params } = job;
        let result = match method.as_str() {
            "ping" => self.ping(),
            "load_asr" => self
                .load_asr(&params)
                .map(|key| map([("loaded", json!(key))])),
            "transcribe" => self.transcribe(&id, &params),
            "load_tts" => self.load_tts(&params).map(|(key, sample_rate)| {
                map([("loaded", json!(key)), ("sample_rate", json!(sample_rate))])
            }),
            "synthesize" => self.synthesize(&id, &params),
            "unload" => {
                self.asr = None;
                self.tts = None;
                self.vad = None;
                self.online = None;
                self.stream = None;
                Ok(map([]))
            }
            "stream_open" => self.stream_open(&params),
            "stream_push" => self.stream_push(&params),
            "stream_close" => self.stream_close(),
            other => Err(anyhow!("未知方法：{other}")),
        };
        // 这次请求的取消到这里用完了，别留给下一个。
        if self.is_cancelled(&id) {
            self.cancel.store(CANCEL_NONE, Ordering::SeqCst);
        }
        match result {
            Ok(payload) => self.out.ok(&id, payload),
            Err(err) if err.to_string() == CANCELLED => {
                self.out.ok(&id, map([("cancelled", Value::Bool(true))]))
            }
            Err(err) => self.out.error(&id, format!("{err:#}")),
        }
    }

    fn ping(&mut self) -> Result<Map<String, Value>> {
        Ok(map([
            ("version", json!(sherpa_onnx::version())),
            ("onnxruntime", json!(sherpa_onnx::onnxruntime_version())),
            ("sample_rate", json!(ASR_SAMPLE_RATE)),
        ]))
    }

    /// 保证识别器已加载；返回缓存键。
    fn load_asr(&mut self, params: &Map<String, Value>) -> Result<String> {
        let dir = Self::param(params, "model_dir")?
            .as_str()
            .context("model_dir 必须是字符串")?;
        let language = params
            .get("language")
            .and_then(Value::as_str)
            .unwrap_or("auto");
        let itn = params.get("itn").and_then(Value::as_bool).unwrap_or(true);
        let threads = Self::threads(params);
        let key = format!("{dir}|{language}|{itn}|{threads}");
        if self.asr.as_ref().is_none_or(|(k, _)| k != &key) {
            let config = engine::sense_voice_config(Path::new(dir), language, itn, threads)?;
            let recognizer = OfflineRecognizer::create(&config)
                .with_context(|| format!("加载识别模型失败：{dir}"))?;
            self.asr = Some((key.clone(), recognizer));
        }
        Ok(key)
    }

    fn ensure_vad(&mut self, model: &str) -> Result<()> {
        if self.vad.as_ref().is_none_or(|(k, _)| k != model) {
            let config = engine::silero_config(Path::new(model), ASR_SAMPLE_RATE);
            let vad = VoiceActivityDetector::create(&config, 60.0)
                .with_context(|| format!("加载 VAD 模型失败：{model}"))?;
            self.vad = Some((model.to_string(), vad));
        }
        Ok(())
    }

    /// 保证合成器已加载；返回缓存键和输出采样率。
    fn load_tts(&mut self, params: &Map<String, Value>) -> Result<(String, i32)> {
        let dir = Self::param(params, "model_dir")?
            .as_str()
            .context("model_dir 必须是字符串")?;
        let threads = Self::threads(params);
        let key = format!("{dir}|{threads}");
        if self.tts.as_ref().is_none_or(|(k, _)| k != &key) {
            let config = engine::kokoro_config(Path::new(dir), threads)?;
            let tts =
                OfflineTts::create(&config).with_context(|| format!("加载合成模型失败：{dir}"))?;
            self.tts = Some((key.clone(), tts));
        }
        Ok((key, self.tts.as_ref().map_or(0, |(_, t)| t.sample_rate())))
    }

    /// 开始一路流式识别：加载流式模型（按目录和线程数缓存），新建识别流和 VAD。
    /// 同一时间只有一路，再调一次就换掉前一路。
    fn stream_open(&mut self, params: &Map<String, Value>) -> Result<Map<String, Value>> {
        let dir = Self::param(params, "model_dir")?
            .as_str()
            .context("model_dir 必须是字符串")?;
        let vad_model = Self::param(params, "vad_model")?
            .as_str()
            .context("vad_model 必须是字符串")?;
        let threads = Self::threads(params);
        let key = format!("{dir}|{threads}");
        if self.online.as_ref().is_none_or(|(k, _)| k != &key) {
            let config = engine::zipformer_config(Path::new(dir), threads)?;
            let recognizer = OnlineRecognizer::create(&config)
                .with_context(|| format!("加载流式识别模型失败：{dir}"))?;
            self.online = Some((key, recognizer));
        }
        let recognizer = &self.online.as_ref().context("识别器未加载")?.1;
        self.stream = Some(LiveSession::new(recognizer, Path::new(vad_model))?);
        Ok(map([("sample_rate", json!(crate::live::SAMPLE_RATE))]))
    }

    /// 喂一块 16 kHz 采样。
    fn stream_push(&mut self, params: &Map<String, Value>) -> Result<Map<String, Value>> {
        let samples = decode_samples(Self::param(params, "samples")?)?;
        let stream = self
            .stream
            .as_mut()
            .context("没有打开的流，先发 stream_open")?;
        let recognizer = &self.online.as_ref().context("识别器未加载")?.1;
        Ok(live_payload(stream.push(recognizer, &samples)))
    }

    /// 结束这一路，把最后没断句的语音收尾。
    fn stream_close(&mut self) -> Result<Map<String, Value>> {
        let Some(mut stream) = self.stream.take() else {
            return Ok(map([]));
        };
        let recognizer = &self.online.as_ref().context("识别器未加载")?.1;
        Ok(live_payload(stream.finish(recognizer)))
    }

    fn transcribe(
        &mut self,
        id: &Value,
        params: &Map<String, Value>,
    ) -> Result<Map<String, Value>> {
        let samples = decode_samples(Self::param(params, "samples")?)?;
        let sample_rate = Self::param(params, "sample_rate")?
            .as_i64()
            .unwrap_or(i64::from(ASR_SAMPLE_RATE)) as i32;
        if sample_rate != ASR_SAMPLE_RATE {
            bail!("采样率必须是 {ASR_SAMPLE_RATE}，收到 {sample_rate}");
        }
        if samples.is_empty() {
            bail!("没有收到采样");
        }
        let use_vad = params.get("vad").and_then(Value::as_bool).unwrap_or(true);
        let started = Instant::now();
        self.load_asr(params)?;
        if self.is_cancelled(id) {
            return Err(cancelled());
        }
        let rate = f64::from(ASR_SAMPLE_RATE);
        let duration = samples.len() as f64 / rate;
        // 每句的起止样本下标 `[start, end)`。
        let spans: Vec<(i64, i64)> = if use_vad {
            let vad_model = Self::param(params, "vad_model")?
                .as_str()
                .context("vad_model 必须是字符串")?;
            self.ensure_vad(vad_model)?;
            let vad = &self.vad.as_ref().context("VAD 未加载")?.1;
            // VAD 的起点偏晚（要连续听到一小段语音才触发），识别和显示时往前多留一点，
            // 免得第一个字被切掉一半；尾部也补一点，收音更完整。
            let pad_front = i64::from(ASR_SAMPLE_RATE) * 2 / 10;
            let pad_back = i64::from(ASR_SAMPLE_RATE) * 15 / 100;
            let detected = engine::run_vad(vad, &samples, &|| self.is_cancelled(id));
            detected
                .iter()
                .enumerate()
                .map(|(index, (start, end))| {
                    let previous_end = if index == 0 { 0 } else { detected[index - 1].1 };
                    let next_start = detected.get(index + 1).map_or(i64::MAX, |s| s.0);
                    (
                        (start - pad_front).max(previous_end).max(0),
                        (end + pad_back).min(next_start).min(samples.len() as i64),
                    )
                })
                .collect()
        } else {
            vec![(0, samples.len() as i64)]
        };
        if spans.is_empty() {
            return Ok(map([
                ("text", json!("")),
                ("lang", json!("")),
                ("duration", json!(duration)),
                ("elapsed", json!(started.elapsed().as_secs_f64())),
                ("segments", json!([])),
                ("message", json!("没有检测到语音")),
            ]));
        }
        let total = spans.len();
        let mut segments = Vec::with_capacity(total);
        let mut text = String::new();
        let mut lang = String::new();
        // 每句前后补一点静音再识别：实测 VAD 切出来的句子紧贴着开头送进去时，
        // 首字容易被听错（「开饭时间」→「开放时间」），前面补 60 毫秒以上就稳定了。
        // 补静音只影响识别，返回的时间戳还是 VAD 的起止。
        let silence = vec![0.0f32; i64::from(ASR_SAMPLE_RATE) as usize * 12 / 100];
        for (index, (start, end)) in spans.into_iter().enumerate() {
            let recognizer = &self.asr.as_ref().context("识别器未加载")?.1;
            let mut chunk = Vec::with_capacity(silence.len() * 2 + (end - start) as usize);
            chunk.extend_from_slice(&silence);
            chunk.extend_from_slice(&samples[start as usize..end as usize]);
            chunk.extend_from_slice(&silence);
            let stream = recognizer.create_stream();
            stream.accept_waveform(ASR_SAMPLE_RATE, &chunk);
            recognizer.decode(&stream);
            if let Some(result) = stream.get_result() {
                if !result.text.is_empty() {
                    text.push_str(&result.text);
                    lang = engine::clean_lang(&result.lang);
                }
                segments.push(json!({
                    "start": start as f64 / rate,
                    "end": end as f64 / rate,
                    "text": result.text,
                }));
            }
            self.out.progress(id, (index + 1) as f32 / total as f32);
            if self.is_cancelled(id) {
                return Err(cancelled());
            }
        }
        Ok(map([
            ("text", json!(text)),
            ("lang", json!(lang)),
            ("duration", json!(duration)),
            ("elapsed", json!(started.elapsed().as_secs_f64())),
            ("segments", Value::Array(segments)),
        ]))
    }

    fn synthesize(
        &mut self,
        id: &Value,
        params: &Map<String, Value>,
    ) -> Result<Map<String, Value>> {
        let text = Self::param(params, "text")?
            .as_str()
            .context("text 必须是字符串")?
            .to_string();
        if text.trim().is_empty() {
            bail!("文本为空");
        }
        let sid = params.get("sid").and_then(Value::as_i64).unwrap_or(0) as i32;
        let speed = params.get("speed").and_then(Value::as_f64).unwrap_or(1.0) as f32;
        if !(0.5..=2.0).contains(&speed) {
            bail!("speed 需要在 0.5 到 2.0 之间");
        }
        self.load_tts(params)?;
        // 冷启动加载模型要好几百毫秒，加载完先看一眼有没有被取消，别白合成一遍。
        if self.is_cancelled(id) {
            return Err(cancelled());
        }
        let tts = &self.tts.as_ref().context("合成器未加载")?.1;
        if sid < 0 || sid >= tts.num_speakers() {
            bail!("音色编号 {sid} 超出范围（共 {} 个）", tts.num_speakers());
        }
        let out = self.out.clone();
        let cancel = Arc::clone(&self.cancel);
        let target = id.as_i64().unwrap_or(i64::MAX);
        let progress_id = id.clone();
        let started = Instant::now();
        let audio = tts
            .generate_with_config(
                &text,
                &GenerationConfig {
                    sid,
                    speed,
                    ..Default::default()
                },
                Some(move |_samples: &[f32], progress: f32| -> bool {
                    if progress > 0.0 {
                        out.progress(&progress_id, progress.min(0.99));
                    }
                    // 注意不能写成 matches!(.., CANCEL_ANY | target)：模式里的 target 会变成新的绑定
                    !matches!(cancel.load(Ordering::SeqCst), t if t == CANCEL_ANY || t == target)
                }),
            )
            .context("合成失败")?;
        if self.is_cancelled(id) {
            return Err(cancelled());
        }
        let samples = audio.samples();
        if samples.is_empty() {
            bail!("没有生成任何音频");
        }
        let sample_rate = audio.sample_rate();
        let duration = samples.len() as f64 / f64::from(sample_rate);
        let mut bytes = Vec::with_capacity(samples.len() * 4);
        for sample in samples {
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        Ok(map([
            ("sample_rate", json!(sample_rate)),
            ("samples", json!(BASE64.encode(bytes))),
            ("duration", json!(duration)),
            ("elapsed", json!(started.elapsed().as_secs_f64())),
        ]))
    }
}
