//! 语音转文字：SenseVoice-small（经音频引擎），按 Silero VAD 切句并带时间戳。

use anyhow::Result;
use serde_json::{json, Map, Value};
use std::path::Path;

use crate::{engine, pcm::Pcm, Cancel};

/// 引擎线程数：核少给 2，核多也不超过 4（再多收益很小）。
pub fn default_threads() -> i32 {
    std::thread::available_parallelism()
        .map(|n| (n.get() as i32).clamp(2, 4))
        .unwrap_or(2)
}

#[derive(Debug, Clone)]
pub struct TranscribeOptions {
    /// `auto`、`zh`、`en`、`ja`、`ko`、`yue`。
    pub language: String,
    /// 把口语里的数字、日期规整成书面形式（「二十五」→「25」）。
    pub itn: bool,
    pub threads: i32,
    /// 先做语音活动检测切句，每句带时间戳。关掉则整段一次识别，只适合 30 秒以内的音频。
    pub vad: bool,
}

impl Default for TranscribeOptions {
    fn default() -> Self {
        Self {
            language: "auto".into(),
            itn: true,
            threads: default_threads(),
            vad: true,
        }
    }
}

/// 一句语音：起止时间（秒）和文字。
#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    pub start: f64,
    pub end: f64,
    pub text: String,
}

#[derive(Debug, Clone, Default)]
pub struct Transcript {
    /// 全部文字拼在一起。
    pub text: String,
    /// 识别出的语言（`zh`、`en`…）。
    pub lang: String,
    /// 音频总时长（秒）。
    pub duration: f64,
    /// 引擎耗时（秒）。
    pub elapsed: f64,
    /// VAD 切出来的原始句子。
    pub segments: Vec<Segment>,
    /// 没检测到语音之类的提示。
    pub message: Option<String>,
}

/// 把过碎的句子合并成适合做字幕的条目：间隔不超过 `max_gap` 秒、
/// 合并后不超过 `max_duration` 秒且不超过 `max_chars` 个字的相邻句子并成一条。
/// 没有文字的句子直接丢掉。
pub fn merge_segments(
    segments: &[Segment],
    max_gap: f64,
    max_duration: f64,
    max_chars: usize,
) -> Vec<Segment> {
    let mut merged: Vec<Segment> = Vec::new();
    for segment in segments {
        if segment.text.trim().is_empty() {
            continue;
        }
        let can_merge = merged.last_mut().is_some_and(|last| {
            segment.start - last.end <= max_gap
                && segment.end - last.start <= max_duration
                && last.text.chars().count() + segment.text.chars().count() <= max_chars
        });
        if can_merge {
            let last = merged.last_mut().expect("刚才判断过有元素");
            last.end = segment.end;
            last.text.push_str(&segment.text);
        } else {
            merged.push(segment.clone());
        }
    }
    merged
}

/// 字幕条目：合并后的句子。
pub const CUE_MAX_GAP: f64 = 1.0;
pub const CUE_MAX_DURATION: f64 = 7.0;
pub const CUE_MAX_CHARS: usize = 40;

impl Transcript {
    /// 字幕条目（合并后的句子）。
    pub fn cues(&self) -> Vec<Segment> {
        merge_segments(&self.segments, CUE_MAX_GAP, CUE_MAX_DURATION, CUE_MAX_CHARS)
    }

    /// 带时间戳的纯文本，每条一行：`[00:01] 文本`。没有时间戳时就是整段文字。
    pub fn timestamped_text(&self) -> String {
        if self.segments.is_empty() {
            return self.text.clone();
        }
        self.cues()
            .iter()
            .map(|cue| format!("[{}] {}", format_clock(cue.start), cue.text))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// SRT 字幕。
    pub fn srt(&self) -> String {
        self.cues()
            .iter()
            .enumerate()
            .map(|(index, cue)| {
                format!(
                    "{}\n{} --> {}\n{}\n",
                    index + 1,
                    format_srt_time(cue.start),
                    format_srt_time(cue.end),
                    cue.text
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// `mm:ss`。
pub fn format_clock(seconds: f64) -> String {
    let total = seconds.max(0.0).round() as u64;
    format!("{:02}:{:02}", total / 60, total % 60)
}

/// SRT 时间：`hh:mm:ss,mmm`。
pub fn format_srt_time(seconds: f64) -> String {
    let millis = (seconds.max(0.0) * 1000.0).round() as u64;
    format!(
        "{:02}:{:02}:{:02},{:03}",
        millis / 3_600_000,
        millis / 60_000 % 60,
        millis / 1000 % 60,
        millis % 1000
    )
}

/// 转写一段音频（任意采样率，内部重采样到 16 kHz）。
pub fn transcribe(
    pcm: &Pcm,
    opts: &TranscribeOptions,
    progress: &dyn Fn(f32, &str),
    cancel: &Cancel,
) -> Result<Transcript> {
    let input = pcm.for_asr();
    let mut params = Map::new();
    params.insert(
        "model_dir".into(),
        json!(engine::model_dir("asr/sensevoice")),
    );
    params.insert(
        "vad_model".into(),
        json!(engine::model_dir("vad/silero_vad.onnx")),
    );
    params.insert("language".into(), json!(opts.language));
    params.insert("itn".into(), json!(opts.itn));
    params.insert("threads".into(), json!(opts.threads));
    params.insert("vad".into(), json!(opts.vad));

    progress(0.0, "正在加载识别模型…");
    let response = engine::transcribe_raw(
        &input.samples,
        params,
        &|fraction| progress(0.05 + 0.95 * fraction, "正在识别…"),
        cancel,
    )?;

    let segments = response
        .get("segments")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    Some(Segment {
                        start: item.get("start")?.as_f64()?,
                        end: item.get("end")?.as_f64()?,
                        text: item.get("text")?.as_str()?.to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let text = string_field(&response, "text");
    let message = string_field(&response, "message");
    Ok(Transcript {
        lang: string_field(&response, "lang"),
        duration: response
            .get("duration")
            .and_then(Value::as_f64)
            .unwrap_or_else(|| input.duration()),
        elapsed: response
            .get("elapsed")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
        message: (!message.is_empty()).then_some(message),
        text,
        segments,
    })
}

fn string_field(response: &Map<String, Value>, key: &str) -> String {
    response
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// 解码音频文件并转写。支持的格式见 [`crate::decode::SUPPORTED_EXTENSIONS`]。
pub fn transcribe_file(
    path: &Path,
    opts: &TranscribeOptions,
    progress: &dyn Fn(f32, &str),
    cancel: &Cancel,
) -> Result<Transcript> {
    progress(0.0, "正在解码音频…");
    let pcm = crate::decode::decode_file(path, cancel)?;
    if pcm.samples.is_empty() {
        return Err(anyhow::anyhow!("这个文件里没有音频"));
    }
    transcribe(&pcm, opts, progress, cancel)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn segment(start: f64, end: f64, text: &str) -> Segment {
        Segment {
            start,
            end,
            text: text.to_string(),
        }
    }

    #[test]
    fn timestamps_are_formatted() {
        assert_eq!(format_clock(0.4), "00:00");
        assert_eq!(format_clock(61.6), "01:02");
        assert_eq!(format_srt_time(0.0), "00:00:00,000");
        assert_eq!(format_srt_time(3661.5), "01:01:01,500");
        assert_eq!(format_srt_time(-3.0), "00:00:00,000");
    }

    #[test]
    fn merge_joins_neighbours_within_limits() {
        let segments = vec![
            segment(0.0, 1.0, "今天天气"),
            segment(1.3, 2.0, "很好，"),
            segment(1.9, 2.1, ""),           // 没有文字，丢掉
            segment(5.0, 6.0, "适合出门。"), // 间隔太大，另起一条
        ];
        let merged = merge_segments(&segments, 1.0, 7.0, 40);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0], segment(0.0, 2.0, "今天天气很好，"));
        assert_eq!(merged[1], segment(5.0, 6.0, "适合出门。"));

        // 字数或时长超限时不再合并
        let long = (0..12)
            .map(|i| segment(i as f64, i as f64 + 0.9, "十个字十个字十"))
            .collect::<Vec<_>>();
        let merged = merge_segments(&long, 1.0, 7.0, 40);
        assert!(merged.windows(2).all(|w| w[0].end <= w[1].start));
        assert!(merged.iter().all(|s| s.end - s.start <= 7.0));
        assert!(merged.iter().all(|s| s.text.chars().count() <= 40));
        assert_eq!(
            merged.iter().map(|s| s.text.chars().count()).sum::<usize>(),
            12 * 7
        );
    }

    #[test]
    fn srt_and_timestamped_text() {
        let transcript = Transcript {
            text: "今天天气很好，适合出门。".into(),
            lang: "zh".into(),
            duration: 6.0,
            elapsed: 1.0,
            segments: vec![
                segment(0.0, 1.0, "今天天气"),
                segment(1.2, 2.0, "很好，"),
                segment(5.0, 6.0, "适合出门。"),
            ],
            message: None,
        };
        assert_eq!(
            transcript.timestamped_text(),
            "[00:00] 今天天气很好，\n[00:05] 适合出门。"
        );
        assert_eq!(
            transcript.srt(),
            "1\n00:00:00,000 --> 00:00:02,000\n今天天气很好，\n\n2\n00:00:05,000 --> 00:00:06,000\n适合出门。\n"
        );
        let plain = Transcript {
            text: "没有时间戳".into(),
            ..Transcript::default()
        };
        assert_eq!(plain.timestamped_text(), "没有时间戳");
        assert_eq!(plain.srt(), "");
    }
}
