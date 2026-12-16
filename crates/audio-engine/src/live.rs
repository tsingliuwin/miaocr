//! 流式识别会话：麦克风的声音一块一块送进来，边说边出字，一句话说完给最终结果。
//!
//! 断句靠两样东西一起判断：这一路自己的 VAD 报告「一段语音结束了」，或者识别器
//! 自己的端点检测认为后面是静音。两者谁先到就按谁断。JSON 协议（`protocol`）和
//! 命令行小工具（`stream` 子命令）共用这一层。

use std::path::Path;

use anyhow::{Context, Result};
use sherpa_onnx::{OnlineRecognizer, OnlineStream, VoiceActivityDetector};

/// 识别输入固定 16 kHz。
pub const SAMPLE_RATE: i32 = 16000;

/// 一直没人说话超过这么久，就把识别器里攒下的字丢掉重来：
/// 流式识别在环境噪声里会「幻听」出一些字，不清理就会串到下一句里。
pub const IDLE_RESET_SECONDS: f64 = 2.5;

/// 一次推送返回的结果。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LiveEvent {
    /// 当前这句话说到目前为止的文字；这句话里还没听到语音时为空。
    pub partial: String,
    /// 一句话刚好结束时的最终文字，否则为 `None`。
    pub final_text: Option<String>,
    /// 这句话的起止时间（秒，从会话开始算）。
    pub start: f64,
    pub end: f64,
}

/// 一路流式识别的状态：识别器的流、VAD，以及断句用的计数。
pub struct LiveSession {
    asr: OnlineStream,
    vad: VoiceActivityDetector,
    /// 本轮（上次断句以来）VAD 有没有听到语音。
    speech: bool,
    /// `start` 是不是 VAD 给出的准确起点（否则只是粗略估计）。
    start_exact: bool,
    /// 本轮的起点，采样数，从会话开始算。
    start: i64,
    /// 到目前为止收到的采样数。
    total: i64,
    /// 上次断句（或清空）时的采样数。
    last_end: i64,
    /// 上次断句时的采样数：从这之前就开始的 VAD 语音段属于上一句。
    round_start: i64,
}

impl LiveSession {
    /// 新建一路。`vad_model` 是 Silero VAD 的模型文件。
    pub fn new(recognizer: &OnlineRecognizer, vad_model: &Path) -> Result<Self> {
        let vad = VoiceActivityDetector::create(
            &crate::engine::silero_config(vad_model, SAMPLE_RATE),
            60.0,
        )
        .with_context(|| format!("加载 VAD 模型失败：{}", vad_model.display()))?;
        Ok(Self {
            asr: recognizer.create_stream(),
            vad,
            speech: false,
            start_exact: false,
            start: 0,
            total: 0,
            last_end: 0,
            round_start: 0,
        })
    }

    fn seconds(&self, samples: i64) -> f64 {
        samples as f64 / f64::from(SAMPLE_RATE)
    }

    /// VAD 报告的、已经结束的语音段：记下起点，返回有没有一段刚好结束。
    fn drain_vad(&mut self) -> bool {
        let mut ended = false;
        while let Some(segment) = self.vad.front() {
            // VAD 比识别器的端点检测慢半拍时，这段语音是从上一句里就开始的，
            // 不能拿来当现在这一句的起点（否则后一句的时间会错到前一句头上）。
            if !self.start_exact && segment.start() >= self.round_start {
                self.start = segment.start();
                self.start_exact = true;
            }
            self.speech = true;
            self.last_end = segment.start() + i64::from(segment.n());
            self.vad.pop();
            ended = true;
        }
        ended
    }

    /// 送进一块 16 kHz 的采样，返回当前这句的进度。
    pub fn push(&mut self, recognizer: &OnlineRecognizer, samples: &[f32]) -> LiveEvent {
        if samples.is_empty() {
            return self.event(String::new(), None);
        }
        self.vad.accept_waveform(samples);
        let speech_ended = self.drain_vad();
        // VAD 正在听到语音：这句话开始了。起点先按当前这一块算，
        // 等语音段结束时 `drain_vad` 会换成 VAD 给出的准确值。
        if !self.speech && self.vad.detected() {
            self.speech = true;
            self.start = self.total;
        }

        self.asr.accept_waveform(SAMPLE_RATE, samples);
        while recognizer.is_ready(&self.asr) {
            recognizer.decode(&self.asr);
        }
        self.total += samples.len() as i64;
        let decoded = recognizer
            .get_result(&self.asr)
            .map(|result| result.text)
            .unwrap_or_default();
        let decoded = decoded.trim();

        // 断句
        if speech_ended || recognizer.is_endpoint(&self.asr) {
            // 这一段里 VAD 没听到语音：识别器攒下的字多半是幻听，不要。空句子也不算一句。
            let final_text = self
                .speech
                .then(|| decoded.to_string())
                .filter(|text| !text.is_empty());
            let event = self.event(String::new(), final_text);
            self.break_utterance(recognizer);
            return event;
        }
        // 长时间没人说话却攒了字：丢掉重来
        let idle = self.seconds(self.total - self.last_end);
        if !self.speech && idle > IDLE_RESET_SECONDS && !decoded.is_empty() {
            recognizer.reset(&self.asr);
            self.last_end = self.total;
        }
        self.event(self.partial_of(decoded), None)
    }

    /// 当前这句话要不要显示中间结果：只有 VAD 听到语音了才显示，免得把幻听的字闪出来。
    fn partial_of<'a>(&self, decoded: &'a str) -> String {
        if self.speech {
            decoded.to_string()
        } else {
            String::new()
        }
    }

    /// 断句之后：识别器从头开始，等下一句。
    fn break_utterance(&mut self, recognizer: &OnlineRecognizer) {
        recognizer.reset(&self.asr);
        self.speech = false;
        self.start_exact = false;
        self.start = self.total;
        self.round_start = self.total;
        self.last_end = self.total;
    }

    fn event(&self, partial: String, final_text: Option<String>) -> LiveEvent {
        LiveEvent {
            partial,
            final_text,
            start: self.seconds(self.start),
            end: self.seconds(self.total),
        }
    }

    /// 结束这一路：把最后没断句的语音收尾。
    pub fn finish(&mut self, recognizer: &OnlineRecognizer) -> LiveEvent {
        self.vad.flush();
        self.drain_vad();
        let decoded = recognizer
            .get_result(&self.asr)
            .map(|result| result.text)
            .unwrap_or_default();
        let decoded = decoded.trim();
        let final_text = self
            .speech
            .then(|| decoded.to_string())
            .filter(|text| !text.is_empty());
        let event = self.event(String::new(), final_text);
        self.break_utterance(recognizer);
        event
    }
}
