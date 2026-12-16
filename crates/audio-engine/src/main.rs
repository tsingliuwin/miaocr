//! 喵Agent 音频引擎：独立子进程，封装官方 sherpa-onnx。
//!
//! 它和主程序之间用 stdin / stdout 的行式 JSON 协议通信（见 `protocol` 模块）；
//! 带命令行参数时是独立的小工具，用于验证和排查：
//!
//! ```text
//! miaocr-audio-engine version
//! miaocr-audio-engine asr <模型目录> <音频.wav> [--lang auto] [--threads N] [--no-itn]
//! miaocr-audio-engine vad <silero_vad.onnx> <音频.wav>
//! miaocr-audio-engine tts <模型目录> <输出.wav> <文本> [--sid N] [--speed F]
//! miaocr-audio-engine stream <模型目录> <silero_vad.onnx> <音频.wav> [--threads N]
//! ```
//!
//! `stream` 把一段 16 kHz 的波形按 0.16 秒一块喂给流式识别，边喂边打印，
//! 用来在没有麦克风的时候验证实时字幕那条链路。

mod engine;
mod live;
mod protocol;

use std::path::Path;
use std::time::Instant;

use anyhow::{bail, Context, Result};
use sherpa_onnx::{
    GenerationConfig, OfflineRecognizer, OfflineTts, OnlineRecognizer, VoiceActivityDetector, Wave,
};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = if args.is_empty() {
        protocol::run()
    } else {
        match args[0].as_str() {
            "version" => cmd_version(),
            "asr" => cmd_asr(&args[1..]),
            "vad" => cmd_vad(&args[1..]),
            "tts" => cmd_tts(&args[1..]),
            "stream" => cmd_stream(&args[1..]),
            other => Err(anyhow::anyhow!("未知命令：{other}")),
        }
    };
    if let Err(err) = result {
        eprintln!("error: {err:#}");
        std::process::exit(1);
    }
}

fn cmd_version() -> Result<()> {
    println!("sherpa-onnx {}", sherpa_onnx::version());
    println!("onnxruntime {}", sherpa_onnx::onnxruntime_version());
    Ok(())
}

/// 拆出 `--flag value` 形式的参数，返回（位置参数, 具名参数）。
fn split_args(args: &[String]) -> (Vec<String>, Vec<(String, String)>) {
    let mut pos = Vec::new();
    let mut flags = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i].starts_with("--") {
            let value = args.get(i + 1).cloned().unwrap_or_default();
            flags.push((args[i].trim_start_matches('-').to_string(), value));
            i += 2;
        } else {
            pos.push(args[i].clone());
            i += 1;
        }
    }
    (pos, flags)
}

fn flag<'a>(flags: &'a [(String, String)], name: &str) -> Option<&'a str> {
    flags
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
}

fn flag_parse<T: std::str::FromStr>(
    flags: &[(String, String)],
    name: &str,
    default: T,
) -> Result<T> {
    match flag(flags, name) {
        Some(value) => value
            .parse()
            .map_err(|_| anyhow::anyhow!("参数 --{name} 不合法：{value}")),
        None => Ok(default),
    }
}

fn seconds(wave: &Wave) -> f64 {
    f64::from(wave.num_samples()) / f64::from(wave.sample_rate())
}

fn cmd_asr(args: &[String]) -> Result<()> {
    let (pos, flags) = split_args(args);
    if pos.len() < 2 {
        bail!("用法：asr <模型目录> <音频.wav> [--lang auto] [--threads N] [--no-itn]");
    }
    let lang = flag(&flags, "lang").unwrap_or("auto").to_string();
    let threads: i32 = flag_parse(&flags, "threads", 2)?;
    let itn = flag(&flags, "no-itn").is_none();
    let wave = Wave::read(&pos[1]).context("读取 wav 失败（需要单声道 PCM 波形）")?;

    let config = engine::sense_voice_config(Path::new(&pos[0]), &lang, itn, threads)?;
    let t0 = Instant::now();
    let recognizer = OfflineRecognizer::create(&config).context("创建识别器失败")?;
    let load = t0.elapsed();
    let stream = recognizer.create_stream();
    stream.accept_waveform(wave.sample_rate(), wave.samples());
    let t1 = Instant::now();
    recognizer.decode(&stream);
    let decode = t1.elapsed();
    let result = stream.get_result().context("识别没有返回结果")?;
    println!("文本: {}", result.text);
    println!(
        "语言: {}  音频: {:.2}s  加载: {:.2}s  解码: {:.2}s",
        engine::clean_lang(&result.lang),
        seconds(&wave),
        load.as_secs_f64(),
        decode.as_secs_f64()
    );
    Ok(())
}

fn cmd_vad(args: &[String]) -> Result<()> {
    let (pos, _) = split_args(args);
    if pos.len() < 2 {
        bail!("用法：vad <silero_vad.onnx> <音频.wav>");
    }
    let wave = Wave::read(&pos[1]).context("读取 wav 失败")?;
    if wave.sample_rate() != 16000 {
        bail!("VAD 需要 16 kHz 的音频，收到 {} Hz", wave.sample_rate());
    }
    let config = engine::silero_config(Path::new(&pos[0]), 16000);
    let vad = VoiceActivityDetector::create(&config, 60.0).context("创建 VAD 失败")?;
    let t = Instant::now();
    let spans = engine::run_vad(&vad, wave.samples(), &|| false);
    let elapsed = t.elapsed();
    println!(
        "时长 {:.2}s，{} 段语音，耗时 {:.3}s",
        seconds(&wave),
        spans.len(),
        elapsed.as_secs_f64()
    );
    for (start, end) in &spans {
        println!(
            "  {:.2}s - {:.2}s",
            *start as f64 / 16000.0,
            *end as f64 / 16000.0
        );
    }
    Ok(())
}

fn cmd_tts(args: &[String]) -> Result<()> {
    let (pos, flags) = split_args(args);
    if pos.len() < 3 {
        bail!("用法：tts <模型目录> <输出.wav> <文本> [--sid N] [--speed F]");
    }
    let sid: i32 = flag_parse(&flags, "sid", 0)?;
    let speed: f32 = flag_parse(&flags, "speed", 1.0)?;
    let threads: i32 = flag_parse(&flags, "threads", 2)?;
    let text = pos[2..].join(" ");

    let t0 = Instant::now();
    let tts = OfflineTts::create(&engine::kokoro_config(Path::new(&pos[0]), threads)?)
        .context("创建合成器失败")?;
    let load = t0.elapsed();
    let gen = GenerationConfig {
        sid,
        speed,
        ..Default::default()
    };
    let t1 = Instant::now();
    let audio = tts
        .generate_with_config(&text, &gen, None::<fn(&[f32], f32) -> bool>)
        .context("合成失败")?;
    let generate = t1.elapsed();
    let samples = audio.samples();
    let duration = f64::from(samples.len() as u32) / f64::from(audio.sample_rate() as u32);
    if !audio.save(&pos[1]) {
        bail!("写不了 {}", pos[1]);
    }
    let peak = samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    println!(
        "采样率 {}  时长 {:.2}s  峰值 {:.3}  加载 {:.2}s  合成 {:.2}s（实时率 {:.2}）",
        audio.sample_rate(),
        duration,
        peak,
        load.as_secs_f64(),
        generate.as_secs_f64(),
        generate.as_secs_f64() / duration.max(0.01)
    );
    Ok(())
}

fn cmd_stream(args: &[String]) -> Result<()> {
    let (pos, flags) = split_args(args);
    if pos.len() < 3 {
        bail!("用法：stream <模型目录> <silero_vad.onnx> <音频.wav> [--threads N]");
    }
    let threads: i32 = flag_parse(&flags, "threads", 2)?;
    let wave = Wave::read(&pos[2]).context("读取 wav 失败（需要单声道 PCM 波形）")?;
    if wave.sample_rate() != 16000 {
        bail!("流式识别需要 16 kHz 的音频，收到 {} Hz", wave.sample_rate());
    }

    let t0 = Instant::now();
    let recognizer = OnlineRecognizer::create(&engine::zipformer_config(Path::new(&pos[0]), threads)?)
        .context("创建流式识别器失败")?;
    let mut session = live::LiveSession::new(&recognizer, Path::new(&pos[1]))?;
    let load = t0.elapsed();

    // 和实时字幕一样，按 0.16 秒一块喂
    let chunk = (wave.sample_rate() as usize) * 16 / 100;
    let t1 = Instant::now();
    let mut lines = 0;
    for block in wave.samples().chunks(chunk) {
        let event = session.push(&recognizer, block);
        if let Some(text) = &event.final_text {
            println!("[{:>6.2}s - {:>6.2}s] {}", event.start, event.end, text);
            lines += 1;
        }
    }
    let last = session.finish(&recognizer);
    if let Some(text) = &last.final_text {
        println!("[{:>6.2}s - {:>6.2}s] {}", last.start, last.end, text);
        lines += 1;
    }
    let decode = t1.elapsed();
    println!(
        "音频 {:.2}s，{} 句，加载 {:.2}s，识别 {:.2}s（实时率 {:.2}）",
        seconds(&wave),
        lines,
        load.as_secs_f64(),
        decode.as_secs_f64(),
        decode.as_secs_f64() / seconds(&wave).max(0.01)
    );
    Ok(())
}
