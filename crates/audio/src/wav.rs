//! WAV 文件的读写（hound）。写出的固定是 16 位 PCM 单声道。

use std::path::Path;

use anyhow::{bail, Context, Result};
use hound::{SampleFormat, WavReader, WavSpec, WavWriter};

use crate::pcm::Pcm;

/// 读 WAV：PCM 8/16/24/32 位或 32 位浮点，多声道下混成单声道。
pub fn read(path: &Path) -> Result<Pcm> {
    let mut reader =
        WavReader::open(path).with_context(|| format!("打不开 WAV 文件 {}", path.display()))?;
    let spec = reader.spec();
    let channels = usize::from(spec.channels.max(1));
    let samples: Vec<f32> = match (spec.sample_format, spec.bits_per_sample) {
        (SampleFormat::Int, 8) => reader
            .samples::<i8>()
            .map(|s| s.map(f32::from))
            .collect::<Result<Vec<f32>, _>>()
            .context("读 WAV 采样失败")?,
        (SampleFormat::Int, 16) => reader
            .samples::<i16>()
            .map(|s| s.map(|v| f32::from(v) / 32768.0))
            .collect::<Result<Vec<f32>, _>>()
            .context("读 WAV 采样失败")?,
        (SampleFormat::Int, 24) => reader
            .samples::<i32>()
            .map(|s| s.map(|v| v as f32 / 8_388_608.0))
            .collect::<Result<Vec<f32>, _>>()
            .context("读 WAV 采样失败")?,
        (SampleFormat::Int, 32) => reader
            .samples::<i32>()
            .map(|s| s.map(|v| v as f32 / 2_147_483_648.0))
            .collect::<Result<Vec<f32>, _>>()
            .context("读 WAV 采样失败")?,
        (SampleFormat::Float, 32) => reader
            .samples::<f32>()
            .collect::<Result<Vec<f32>, _>>()
            .context("读 WAV 采样失败")?,
        _ => bail!(
            "不支持的 WAV 格式（{:?} {} 位）",
            spec.sample_format,
            spec.bits_per_sample
        ),
    };
    Ok(Pcm::from_interleaved(spec.sample_rate, &samples, channels))
}

/// 写 16 位 PCM 单声道 WAV。
pub fn write(path: &Path, pcm: &Pcm) -> Result<()> {
    let spec = WavSpec {
        channels: 1,
        sample_rate: pcm.sample_rate,
        bits_per_sample: 16,
        sample_format: SampleFormat::Int,
    };
    let mut writer =
        WavWriter::create(path, spec).with_context(|| format!("写不了 {}", path.display()))?;
    for sample in pcm.to_i16() {
        writer.write_sample(sample).context("写 WAV 采样失败")?;
    }
    writer.finalize().context("写 WAV 收尾失败")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_then_read_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.wav");
        let pcm = Pcm::new(24000, vec![0.0, 0.5, -0.5, 1.0, -1.0, 0.25]);
        write(&path, &pcm).unwrap();
        let back = read(&path).unwrap();
        assert_eq!(back.sample_rate, 24000);
        assert_eq!(back.samples.len(), 6);
        for (a, b) in pcm.samples.iter().zip(&back.samples) {
            assert!((a - b).abs() < 1.0 / 32767.0 + 1e-6, "{a} vs {b}");
        }
    }

    #[test]
    fn stereo_is_downmixed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stereo.wav");
        let spec = WavSpec {
            channels: 2,
            sample_rate: 16000,
            bits_per_sample: 16,
            sample_format: SampleFormat::Int,
        };
        let mut writer = WavWriter::create(&path, spec).unwrap();
        for sample in [16384i16, -16384, 0, 16384] {
            writer.write_sample(sample).unwrap();
        }
        writer.finalize().unwrap();
        let back = read(&path).unwrap();
        assert_eq!(back.samples, vec![0.0, 8192.0 / 32768.0]);
    }
}
