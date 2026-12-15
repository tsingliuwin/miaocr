//! 音频文件解码：WAV 走 hound，mp3 / flac / ogg 等走 symphonia。

use anyhow::{bail, Context, Result};
use std::fs::File;
use std::path::Path;
use std::sync::atomic::Ordering;
use symphonia::core::{
    codecs::{audio::AudioDecoderOptions, CodecParameters},
    errors::Error as SymError,
    formats::{probe::Hint, FormatOptions, TrackType},
    io::{MediaSourceStream, MediaSourceStreamOptions},
    meta::MetadataOptions,
};

use crate::{pcm::Pcm, Cancel};

/// 支持的文件扩展名（小写，不带点），给界面的文件选择框用。
/// 裸的 .aac（ADTS 流）和 opus / wma 解不了，不在列表里。
pub const SUPPORTED_EXTENSIONS: &[&str] = &["wav", "mp3", "flac", "ogg", "oga", "m4a"];

/// 把音频文件解码成单声道 PCM，采样率保持原样（转写前再重采样到 16 kHz）。
pub fn decode_file(path: &Path, cancel: &Cancel) -> Result<Pcm> {
    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    if extension == "wav" {
        return crate::wav::read(path);
    }
    if !SUPPORTED_EXTENSIONS.contains(&extension.as_str()) {
        bail!(
            "不支持的音频格式 .{extension}（支持 {}）",
            SUPPORTED_EXTENSIONS.join(" / ")
        );
    }
    decode_symphonia(path, &extension, cancel)
}

fn decode_symphonia(path: &Path, extension: &str, cancel: &Cancel) -> Result<Pcm> {
    let file = File::open(path).with_context(|| format!("打不开 {}", path.display()))?;
    let stream = MediaSourceStream::new(Box::new(file), MediaSourceStreamOptions::default());
    let mut hint = Hint::new();
    hint.with_extension(extension);
    let mut format = symphonia::default::get_probe()
        .probe(
            &hint,
            stream,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .with_context(|| format!("认不出 {} 的音频格式", path.display()))?;
    let track = format
        .default_track(TrackType::Audio)
        .or_else(|| format.tracks().first())
        .context("文件里没有音频轨")?;
    let params = match &track.codec_params {
        Some(CodecParameters::Audio(p)) => p.clone(),
        _ => bail!("读不出音频轨的编码参数"),
    };
    let track_id = track.id;
    let factory = symphonia::default::get_codecs()
        .get_audio_decoder(params.codec)
        .context("没有这种编码的解码器")?
        .factory;
    let mut decoder =
        factory(&params, &AudioDecoderOptions::default()).context("创建解码器失败")?;

    let channels = params.channels.map(|c| c.count()).unwrap_or(1).max(1);
    let sample_rate = params.sample_rate.context("读不出采样率")?;
    let mut interleaved: Vec<f32> = Vec::new();
    let mut decoded_any = false;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(crate::engine::cancelled());
        }
        let packet = match format.next_packet() {
            Ok(Some(packet)) => packet,
            Ok(None) => break,
            // 文件尾部不完整时直接结束，已经解出来的部分照常返回
            Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(anyhow::anyhow!("解码失败：{e}")),
        };
        if packet.track_id != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(decoded) => decoded,
            // 单个坏包跳过
            Err(SymError::DecodeError(_)) => continue,
            Err(e) => return Err(anyhow::anyhow!("解码失败：{e}")),
        };
        // 这个调用是把目标向量「重设成这一包的大小再拷贝」，不会追加，所以要先用临时向量
        let mut chunk: Vec<f32> = Vec::new();
        decoded.copy_to_vec_interleaved(&mut chunk);
        interleaved.extend_from_slice(&chunk);
        decoded_any = true;
    }
    if !decoded_any {
        bail!("没有解码出任何音频");
    }
    Ok(Pcm::from_interleaved(sample_rate, &interleaved, channels))
}
