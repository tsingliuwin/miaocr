//! 需要真实引擎和模型的集成测试。默认跳过，设置 `MIAOCR_TEST_AUDIO=1` 才跑；
//! 引擎用 `MIAOCR_AUDIO_ENGINE` 指定，可选 `MIAOCR_TEST_AUDIO_WAV=<wav>`（配合
//! `MIAOCR_TEST_AUDIO_EXPECT=<应包含的文字>`）转写一段指定音频。

use std::sync::atomic::Ordering;
use std::sync::Arc;

use audio::{cancel_token, synthesize, transcribe, Cancel, SynthesizeOptions, TranscribeOptions};

fn enabled() -> bool {
    std::env::var("MIAOCR_TEST_AUDIO").is_ok()
}

/// 引擎一次只处理一个请求，取消测试又会打断当前请求，所以几个测试排队跑。
static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn take_turn() -> std::sync::MutexGuard<'static, ()> {
    TURN.lock().unwrap_or_else(|e| e.into_inner())
}

#[test]
fn synthesize_then_transcribe_round_trip() {
    if !enabled() {
        return;
    }
    let _turn = take_turn();
    let pcm = synthesize(
        "这是一个本地语音合成的测试，今天是星期三。",
        &SynthesizeOptions {
            sid: 3,
            speed: 1.0,
            threads: 2,
        },
        &|_, _| {},
        &cancel_token(),
    )
    .expect("合成失败");
    assert_eq!(pcm.sample_rate, 24000);
    assert!(pcm.duration() > 1.5, "时长 {}", pcm.duration());
    assert!(pcm.peak() > 0.05, "几乎没有声音");

    let transcript = transcribe(
        &pcm.for_asr(),
        &TranscribeOptions::default(),
        &|_, _| {},
        &cancel_token(),
    )
    .expect("转写失败");
    println!(
        "合成后转写：{}（{} 条句子）",
        transcript.text,
        transcript.segments.len()
    );
    assert!(transcript.text.contains("语音合成"), "{}", transcript.text);
    assert!(transcript.text.contains("星期三"), "{}", transcript.text);
    assert!(!transcript.segments.is_empty(), "应有带时间戳的句子");
    let last = transcript.segments.last().unwrap();
    assert!(last.end > last.start && last.end <= pcm.duration() + 0.1);
}

#[test]
fn cancel_stops_a_request() {
    if !enabled() {
        return;
    }
    let _turn = take_turn();
    let cancel: Cancel = cancel_token();
    let flag = Arc::clone(&cancel);
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(150));
        flag.store(true, Ordering::SeqCst);
    });
    let text = "这是一段用来测试取消功能的比较长的文字。".repeat(12);
    let result = synthesize(&text, &SynthesizeOptions::default(), &|_, _| {}, &cancel);
    let err = result.expect_err("应该被取消");
    assert!(audio::engine::is_cancelled(&err), "{err}");
}

#[test]
fn transcribes_a_given_wav() {
    if !enabled() {
        return;
    }
    let Ok(wav) = std::env::var("MIAOCR_TEST_AUDIO_WAV") else {
        return;
    };
    let _turn = take_turn();
    let expect = std::env::var("MIAOCR_TEST_AUDIO_EXPECT").unwrap_or_default();
    let transcript = audio::transcribe_file(
        std::path::Path::new(&wav),
        &TranscribeOptions::default(),
        &|_, _| {},
        &cancel_token(),
    )
    .expect("转写失败");
    println!(
        "{}：{}（{}，{:.2}s 音频 / {:.2}s）",
        wav, transcript.text, transcript.lang, transcript.duration, transcript.elapsed
    );
    for segment in &transcript.segments {
        println!(
            "  [{:.2} - {:.2}] {}",
            segment.start, segment.end, segment.text
        );
    }
    if !expect.is_empty() {
        assert!(
            transcript.text.contains(&expect),
            "{} 不包含 {expect}",
            transcript.text
        );
    }
}

/// 流式识别：把一段音频按 0.2 秒一块推给引擎，和实时字幕一样的喂法。
/// `MIAOCR_TEST_LIVE_EXPECT` 是结果里应包含的文字（流式模型比离线模型弱一点，期望值分开给）。
#[test]
fn live_stream_transcribes_in_chunks() {
    if !enabled() {
        return;
    }
    let Ok(wav) = std::env::var("MIAOCR_TEST_AUDIO_WAV") else {
        return;
    };
    let _turn = take_turn();
    let expect = std::env::var("MIAOCR_TEST_LIVE_EXPECT").unwrap_or_default();
    let pcm = audio::decode::decode_file(std::path::Path::new(&wav), &cancel_token())
        .expect("解码失败")
        .for_asr();
    assert_eq!(pcm.sample_rate, audio::STREAM_SAMPLE_RATE);

    let started = std::time::Instant::now();
    let live = audio::LiveRecognizer::open(2).expect("打开流式识别失败");
    println!("流式模型加载 {:.2}s", started.elapsed().as_secs_f64());
    let mut lines = 0;
    let mut text = String::new();
    let mut partial = String::new();
    for chunk in pcm.samples.chunks(audio::STREAM_SAMPLE_RATE as usize / 5) {
        let event = live.push(chunk).expect("推送失败");
        if let Some(line) = event.final_text {
            println!("  [{:.2} - {:.2}] {line}", event.start, event.end);
            text.push_str(&line);
            lines += 1;
            assert!(event.end >= event.start);
        } else if !event.partial.is_empty() {
            partial = event.partial;
        }
    }
    let last = live.close().expect("关闭失败");
    if let Some(line) = last.final_text {
        text.push_str(&line);
        lines += 1;
    }
    println!("流式识别 {lines} 句，中间结果示例：{partial}；全文：{text}");
    assert!(lines > 0, "没有断出任何句子");
    assert!(!partial.is_empty(), "没有收到中间结果");
    if !expect.is_empty() {
        assert!(text.contains(&expect), "{text} 不包含 {expect}");
    }
}

/// 解码各种常见格式：`MIAOCR_TEST_AUDIO_DIR` 指定的目录里放 `zh.<ext>`，
/// 时长和采样率应与 `zh.wav` 一致。没有设这个变量就跳过。
#[test]
fn decodes_common_formats() {
    let Ok(dir) = std::env::var("MIAOCR_TEST_AUDIO_DIR") else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    let cancel = cancel_token();
    let reference = audio::decode::decode_file(&dir.join("zh.wav"), &cancel).expect("解码 zh.wav");
    let mut checked = 0;
    for ext in ["mp3", "flac", "ogg", "m4a"] {
        let path = dir.join(format!("zh.{ext}"));
        if !path.is_file() {
            continue;
        }
        let pcm = audio::decode::decode_file(&path, &cancel)
            .unwrap_or_else(|e| panic!("解码 {} 失败：{e}", path.display()));
        assert_eq!(pcm.sample_rate, reference.sample_rate, "{ext}");
        assert!(
            (pcm.duration() - reference.duration()).abs() < 0.25,
            "{ext}: 时长 {} vs {}",
            pcm.duration(),
            reference.duration()
        );
        assert!(pcm.peak() > 0.05, "{ext}: 几乎没有声音");
        checked += 1;
    }
    assert!(checked > 0, "目录里除了 wav 没有别的测试文件");
}
