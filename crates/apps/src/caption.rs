//! 实时字幕应用：麦克风的声音边说边识别，滚动显示，可以导出字幕。
//!
//! 它要持续听麦克风，不是「给一个输入、出一个结果」的一次性工具，所以 [`App::run`]
//! 只给出提示；真正的工作在界面的实时字幕页里做（[`audio::LiveRecognizer`]）。
//! 这里登记元信息，并给出把一句句的结果整理成字幕的函数。只支持中文和英文。

use std::sync::OnceLock;

use anyhow::{bail, Result};

use crate::io::{CancelToken, Input, Output, Progress};
use crate::{App, AppMeta, Category, Executor, InputKind, OutputKind, ParamSchema};

pub const CAPTION_PACKS: &[&str] = &[audio::STREAM_PACK, "vad-silero"];

/// 一句话的识别结果：起止时间（秒）和文字。
#[derive(Debug, Clone, PartialEq)]
pub struct CaptionLine {
    pub start: f64,
    pub end: f64,
    pub text: String,
}

/// 两句拼在一起时要不要加空格：英文单词之间要，中文不用。
fn glue(prev: &str, next: &str) -> &'static str {
    let latin = |c: char| c.is_ascii_alphanumeric();
    match (prev.chars().last(), next.chars().next()) {
        (Some(a), Some(b)) if latin(a) && latin(b) => " ",
        _ => "",
    }
}

/// 字幕条目：把过碎的句子按语音识别页同样的规则并成一条（间隔、时长、字数都有上限）。
pub fn cues(lines: &[CaptionLine]) -> Vec<CaptionLine> {
    let mut merged: Vec<CaptionLine> = Vec::new();
    for line in lines {
        if line.text.trim().is_empty() {
            continue;
        }
        let can_merge = merged.last_mut().is_some_and(|last| {
            line.start - last.end <= audio::asr::CUE_MAX_GAP
                && line.end - last.start <= audio::asr::CUE_MAX_DURATION
                && last.text.chars().count() + line.text.chars().count() <= audio::asr::CUE_MAX_CHARS
        });
        if can_merge {
            let last = merged.last_mut().expect("刚才判断过有元素");
            last.text.push_str(glue(&last.text, &line.text));
            last.text.push_str(&line.text);
            last.end = line.end;
        } else {
            merged.push(line.clone());
        }
    }
    merged
}

/// 全部文字，每句一行，前面带 `[mm:ss]`。
pub fn timestamped_text(lines: &[CaptionLine]) -> String {
    lines
        .iter()
        .filter(|line| !line.text.trim().is_empty())
        .map(|line| format!("[{}] {}", audio::asr::format_clock(line.start), line.text))
        .collect::<Vec<_>>()
        .join("\n")
}

/// SRT 字幕。
pub fn srt(lines: &[CaptionLine]) -> String {
    cues(lines)
        .iter()
        .enumerate()
        .map(|(index, cue)| {
            format!(
                "{}\n{} --> {}\n{}\n",
                index + 1,
                audio::asr::format_srt_time(cue.start),
                audio::asr::format_srt_time(cue.end),
                cue.text
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub struct CaptionApp;

impl App for CaptionApp {
    fn meta(&self) -> &AppMeta {
        static META: OnceLock<AppMeta> = OnceLock::new();
        META.get_or_init(|| AppMeta {
            id: "live-caption",
            name: "实时字幕",
            category: Category::Composite,
            icon: "captions",
            description: "对着麦克风说话，中英文实时转成滚动字幕，停顿自动断句，可导出 SRT",
            input_kinds: &[InputKind::Microphone],
            output_kinds: &[OutputKind::Text],
            packs: CAPTION_PACKS,
            params: ParamSchema { defs: Vec::new() },
            executor: Executor::Pool,
        })
    }

    fn run(
        &self,
        _input: Input,
        _params: &crate::Params,
        _progress: &dyn Progress,
        _cancel: &CancelToken,
    ) -> Result<Output> {
        bail!("实时字幕要持续听麦克风，请在实时字幕页里点「开始」")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(start: f64, end: f64, text: &str) -> CaptionLine {
        CaptionLine {
            start,
            end,
            text: text.to_string(),
        }
    }

    #[test]
    fn short_lines_are_merged_into_cues() {
        let lines = vec![
            line(0.5, 2.0, "今天天气"),
            line(2.3, 3.0, "很好"),
            line(3.0, 3.2, ""),            // 空句子，丢掉
            line(10.0, 12.0, "适合出门"), // 间隔太大，另起一条
        ];
        let merged = cues(&lines);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0], line(0.5, 3.0, "今天天气很好"));
        assert_eq!(merged[1], line(10.0, 12.0, "适合出门"));
    }

    /// 英文句子拼在一起时中间要有空格，否则单词会粘住。
    #[test]
    fn english_lines_are_joined_with_a_space() {
        let lines = vec![
            line(0.0, 1.0, "THE DRY ETHAN"),
            line(1.2, 2.0, "CALLED FOR"),
            line(2.0, 3.0, "今天天气"),
        ];
        // 英文句子之间有空格；中英文之间不加
        assert_eq!(cues(&lines)[0].text, "THE DRY ETHAN CALLED FOR今天天气");
    }

    #[test]
    fn exports_are_formatted() {
        let lines = vec![line(0.0, 1.5, "第一句"), line(5.0, 61.25, "第二句")];
        assert_eq!(
            timestamped_text(&lines),
            "[00:00] 第一句\n[00:05] 第二句"
        );
        assert_eq!(
            srt(&lines),
            "1\n00:00:00,000 --> 00:00:01,500\n第一句\n\n2\n00:00:05,000 --> 00:01:01,250\n第二句\n"
        );
        assert_eq!(srt(&[]), "");
    }

    #[test]
    fn meta_declares_the_microphone() {
        let app = CaptionApp;
        let meta = app.meta();
        assert_eq!(meta.id, "live-caption");
        assert_eq!(meta.input_kinds, &[InputKind::Microphone]);
        assert!(app.run(Input::Text("x".into()), &crate::Params::new(), &crate::NoProgress, &CancelToken::new())
            .unwrap_err()
            .to_string()
            .contains("实时字幕页"));
    }
}
