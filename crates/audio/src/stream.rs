//! 流式识别：把麦克风的声音一块一块送给音频引擎，边说边出字，一句话说完给最终结果。
//! 断句在引擎里做（语音活动检测加识别器自己的端点检测），这里只管传数据、收结果。
//! 只支持中文和英文（流式模型是中英双语的）。

use anyhow::Result;
use serde_json::{json, Map, Value};

use crate::engine;

/// 流式识别的模型包。
pub const STREAM_PACK: &str = "asr-zipformer";
/// 流式识别的采样率，麦克风的声音要先重采样到这个频率。
pub const STREAM_SAMPLE_RATE: u32 = 16000;

/// 一次推送返回的结果。`start` / `end` 是从打开这一路算起的秒数。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LiveEvent {
    /// 当前这句话说到目前为止的文字；这句话里还没听到语音时为空。
    pub partial: String,
    /// 一句话刚好结束时的最终文字。
    pub final_text: Option<String>,
    /// 这句话的起点。
    pub start: f64,
    /// 到目前为止收到的时间。
    pub end: f64,
}

/// 一路打开的流式识别。引擎里同一时间只保留一个流，所以同一时间只能开一路；
/// 直接丢掉也会自动关掉。
pub struct LiveRecognizer {
    closed: bool,
}

impl LiveRecognizer {
    /// 打开一路：加载流式模型，第一次要一两秒。
    pub fn open(threads: i32) -> Result<Self> {
        let mut params = Map::new();
        params.insert("model_dir".into(), json!(engine::model_dir("asr/zipformer")));
        params.insert(
            "vad_model".into(),
            json!(engine::model_dir("vad/silero_vad.onnx")),
        );
        params.insert("threads".into(), json!(threads.max(1)));
        engine::call_direct("stream_open", params)?;
        Ok(Self { closed: false })
    }

    /// 送一块 16 kHz 单声道采样，返回当前这句的进度。
    pub fn push(&self, samples: &[f32]) -> Result<LiveEvent> {
        if samples.is_empty() {
            return Ok(LiveEvent::default());
        }
        let mut params = Map::new();
        params.insert(
            "samples".into(),
            Value::from(engine::encode_samples(samples)),
        );
        let response = engine::call_direct("stream_push", params)?;
        Ok(parse(&response))
    }

    /// 结束这一路，返回最后一句（停止时还在说的那句）。
    pub fn close(mut self) -> Result<LiveEvent> {
        self.closed = true;
        let response = engine::call_direct("stream_close", Map::new())?;
        Ok(parse(&response))
    }
}

impl Drop for LiveRecognizer {
    fn drop(&mut self) {
        if !self.closed {
            let _ = engine::call_direct("stream_close", Map::new());
        }
    }
}

fn parse(response: &Map<String, Value>) -> LiveEvent {
    let text = |key: &str| {
        response
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let number = |key: &str| response.get(key).and_then(Value::as_f64).unwrap_or(0.0);
    LiveEvent {
        partial: text("partial"),
        final_text: response
            .get("final")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_string),
        start: number("start"),
        end: number("end"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_are_parsed() {
        let response: Value = serde_json::from_value(json!({
            "id": 3, "ok": true, "partial": "今天", "final": null, "start": 0.5, "end": 1.25
        }))
        .unwrap();
        let event = parse(response.as_object().unwrap());
        assert_eq!(event.partial, "今天");
        assert_eq!(event.final_text, None);
        assert_eq!((event.start, event.end), (0.5, 1.25));

        let response: Value = serde_json::from_value(json!({
            "id": 4, "ok": true, "partial": "", "final": "今天天气很好", "start": 0.5, "end": 2.0
        }))
        .unwrap();
        let event = parse(response.as_object().unwrap());
        assert_eq!(event.final_text.as_deref(), Some("今天天气很好"));
        assert_eq!(event.partial, "");
    }

    /// 引擎把空句子报成 `final: ""`，这里不当成一句。
    #[test]
    fn empty_final_is_not_a_line() {
        let response: Value = serde_json::from_value(json!({ "final": "", "start": 0.0, "end": 0.0 }))
            .unwrap();
        assert_eq!(parse(response.as_object().unwrap()).final_text, None);
    }
}
