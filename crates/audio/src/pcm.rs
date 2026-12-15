//! 单声道 PCM 音频：所有解码、录音、合成的结果都是它。

use anyhow::{bail, Result};

use crate::resample::resample;

/// 语音识别引擎要求的采样率（Hz）。
pub const ASR_SAMPLE_RATE: u32 = 16000;

/// 一段单声道音频，采样值大致在 `[-1, 1]`。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Pcm {
    pub sample_rate: u32,
    pub samples: Vec<f32>,
}

impl Pcm {
    pub fn new(sample_rate: u32, samples: Vec<f32>) -> Self {
        Self {
            sample_rate,
            samples,
        }
    }

    pub fn silence(sample_rate: u32, samples: usize) -> Self {
        Self {
            sample_rate,
            samples: vec![0.0; samples],
        }
    }

    pub fn from_i16(sample_rate: u32, samples: &[i16]) -> Self {
        Self {
            sample_rate,
            samples: samples.iter().map(|s| f32::from(*s) / 32768.0).collect(),
        }
    }

    /// 交错存储的多声道采样下混成单声道（各声道求平均）。
    pub fn from_interleaved(sample_rate: u32, interleaved: &[f32], channels: usize) -> Self {
        let channels = channels.max(1);
        let mut samples = Vec::with_capacity(interleaved.len() / channels);
        for frame in interleaved.chunks(channels) {
            samples.push(frame.iter().sum::<f32>() / frame.len() as f32);
        }
        Self {
            sample_rate,
            samples,
        }
    }

    /// 时长（秒）。
    pub fn duration(&self) -> f64 {
        if self.sample_rate == 0 {
            return 0.0;
        }
        self.samples.len() as f64 / f64::from(self.sample_rate)
    }

    /// 绝对值最大的采样。
    pub fn peak(&self) -> f32 {
        self.samples.iter().fold(0.0f32, |m, s| m.max(s.abs()))
    }

    pub fn to_i16(&self) -> Vec<i16> {
        self.samples
            .iter()
            .map(|s| {
                (s.clamp(-1.0, 1.0) * 32768.0)
                    .round()
                    .clamp(-32768.0, 32767.0) as i16
            })
            .collect()
    }

    /// 变换采样率。相同采样率时原样返回。
    pub fn resampled(&self, sample_rate: u32) -> Self {
        if sample_rate == self.sample_rate {
            return self.clone();
        }
        Self {
            sample_rate,
            samples: resample(&self.samples, self.sample_rate, sample_rate),
        }
    }

    /// 语音识别用的 16 kHz 版本。
    pub fn for_asr(&self) -> Self {
        self.resampled(ASR_SAMPLE_RATE)
    }

    /// 把另一段采样率相同的音频接在后面。
    pub fn append(&mut self, other: &Pcm) -> Result<()> {
        if self.sample_rate == 0 {
            self.sample_rate = other.sample_rate;
        }
        if self.sample_rate != other.sample_rate {
            bail!(
                "采样率不同（{} 和 {}），先重采样再拼接",
                self.sample_rate,
                other.sample_rate
            );
        }
        self.samples.extend_from_slice(&other.samples);
        Ok(())
    }

    /// 给界面画波形：把整段音频分成 `buckets` 个区间，返回每个区间的峰值（0 到 1）。
    pub fn waveform(&self, buckets: usize) -> Vec<f32> {
        let buckets = buckets.max(1);
        let len = self.samples.len();
        if len == 0 {
            return Vec::new();
        }
        let mut out = vec![0.0f32; buckets.min(len)];
        for (index, sample) in self.samples.iter().enumerate() {
            let bucket = index * out.len() / len;
            out[bucket] = out[bucket].max(sample.abs());
        }
        out
    }

    /// 截取 `[start, end)` 秒。
    pub fn slice_seconds(&self, start: f64, end: f64) -> Self {
        let rate = f64::from(self.sample_rate.max(1));
        let first = ((start.max(0.0) * rate) as usize).min(self.samples.len());
        let last = ((end.max(0.0) * rate) as usize).min(self.samples.len());
        Self {
            sample_rate: self.sample_rate,
            samples: self.samples[first.min(last)..first.max(last)].to_vec(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downmix_averages_channels() {
        let pcm = Pcm::from_interleaved(16000, &[0.2, 0.4, 1.0, -1.0], 2);
        assert_eq!(pcm.samples, vec![0.3, 0.0]);
        assert_eq!(pcm.duration(), 0.000125);
    }

    #[test]
    fn resampling_changes_length_and_keeps_sample_rate() {
        let pcm = Pcm::silence(48000, 4800);
        let out = pcm.for_asr();
        assert_eq!(out.sample_rate, 16000);
        assert!((out.duration() - 0.1).abs() < 0.001, "{}", out.duration());
        assert_eq!(pcm.resampled(48000), pcm);
    }

    #[test]
    fn append_rejects_mismatched_rates() {
        let mut a = Pcm::silence(16000, 10);
        assert!(a.append(&Pcm::silence(16000, 5)).is_ok());
        assert_eq!(a.samples.len(), 15);
        assert!(a.append(&Pcm::silence(8000, 5)).is_err());
    }

    #[test]
    fn waveform_reports_peak_per_bucket() {
        let pcm = Pcm::new(16000, vec![0.0, 0.5, -1.0, 0.25, 0.0, 0.0]);
        assert_eq!(pcm.waveform(3), vec![0.5, 1.0, 0.0]);
        assert_eq!(Pcm::default().waveform(8), Vec::<f32>::new());
        // 区间比采样还多时每个采样一个区间
        assert_eq!(pcm.waveform(100).len(), 6);
    }

    #[test]
    fn slice_clamps_to_bounds() {
        let pcm = Pcm::new(16000, vec![1.0; 32000]);
        assert_eq!(pcm.slice_seconds(0.25, 0.75).samples.len(), 8000);
        assert_eq!(pcm.slice_seconds(5.0, 9.0).samples.len(), 0);
        assert_eq!(pcm.slice_seconds(-1.0, 0.5).samples.len(), 8000);
    }

    #[test]
    fn i16_round_trip_keeps_values() {
        let pcm = Pcm::from_i16(16000, &[0, i16::MAX, i16::MIN]);
        assert_eq!(pcm.to_i16(), vec![0, i16::MAX, i16::MIN]);
        assert_eq!(pcm.peak(), 1.0);
    }
}
