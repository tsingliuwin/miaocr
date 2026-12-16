//! 重采样：加窗 sinc（Blackman 窗，每边 16 阶），按有理数比值计算。
//!
//! 输出第 k 个点取在输入时间轴的 `k * m / l` 处（`l/m = to/from` 约分后），
//! 滤波器核预先按每个阶 256 个点查表，再线性插值，免得每个采样都算三角函数。

use std::f64::consts::PI;

/// 每边的阶数。
const TAPS: usize = 16;
/// 每个阶的查表点数。
const TABLE_RES: usize = 256;

fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

/// Blackman 窗，`x` 取 -1 到 1，两端为 0。
fn blackman(x: f64) -> f64 {
    0.42 + 0.5 * (PI * x).cos() + 0.08 * (2.0 * PI * x).cos()
}

/// 重采样用的滤波器核：第 k 个输出点取在输入时间轴的 `k * m / l` 处（`l/m = to/from` 约分后），
/// 滤波器核预先按每个阶 256 个点查表，再线性插值，免得每个采样都算三角函数。
struct Kernel {
    l: u64,
    m: u64,
    /// `|x| ∈ [0, TAPS]` 的核，对称，所以只存一半多一点。
    table: Vec<f32>,
}

impl Kernel {
    fn new(from: u32, to: u32) -> Self {
        let g = gcd(from, to);
        let (l, m) = (u64::from(to / g), u64::from(from / g));
        // 截止频率取奈奎斯特频率的 85%，单位是「每个输入采样的周期数」。
        let cutoff = 0.425 * f64::from(to).min(f64::from(from)) / f64::from(from);
        let gain = 2.0 * cutoff;
        let table: Vec<f32> = (0..=(TAPS * TABLE_RES + 1))
            .map(|i| {
                let x = i as f64 / TABLE_RES as f64;
                // sinc(0) 取极限值 1
                let sinc = if x == 0.0 {
                    1.0
                } else {
                    (2.0 * PI * cutoff * x).sin() / (2.0 * PI * cutoff * x)
                };
                (sinc * blackman(x / TAPS as f64) * gain) as f32
            })
            .collect();
        Self { l, m, table }
    }

    /// 输入有 `input_len` 个采样时输出点的个数。
    fn output_len(&self, input_len: usize) -> usize {
        ((input_len as u128 - 1) * u128::from(self.l) / u128::from(self.m)) as usize + 1
    }

    /// 第 k 个输出点在输入时间轴上的位置。
    fn center(&self, k: u64) -> f64 {
        k as f64 * self.m as f64 / self.l as f64
    }

    /// 第 k 个输出点。`input[0]` 是输入时间轴上的第 `base` 个采样，范围外的输入按 0 算。
    fn output(&self, input: &[f32], base: i64, k: u64) -> f32 {
        let center = self.center(k);
        let first = (center - TAPS as f64).ceil() as isize;
        let last = (center + TAPS as f64).floor() as isize;
        let mut acc = 0.0f32;
        for i in first..=last {
            let local = i as i64 - base;
            if local < 0 || local as usize >= input.len() {
                continue;
            }
            let offset = (i as f64 - center).abs() * TABLE_RES as f64;
            let pos = offset as usize;
            let h = self.table[pos]
                + (self.table[pos + 1] - self.table[pos]) * (offset - pos as f64) as f32;
            acc += input[local as usize] * h;
        }
        acc
    }
}

/// 把 `input` 从 `from` Hz 变换到 `to` Hz。输出长度约为 `input.len() * to / from`。
pub fn resample(input: &[f32], from: u32, to: u32) -> Vec<f32> {
    if input.is_empty() || from == 0 || to == 0 {
        return Vec::new();
    }
    if from == to {
        return input.to_vec();
    }
    let kernel = Kernel::new(from, to);
    (0..kernel.output_len(input.len()) as u64)
        .map(|k| kernel.output(input, 0, k))
        .collect()
}

/// 分块重采样：输入一块一块地给，块与块之间无缝，拼起来和整段一次算的一样。
/// 实时字幕用：麦克风的采样率由设备决定（常见 44.1k / 48k），识别要 16 kHz。
pub struct ChunkResampler {
    kernel: Option<Kernel>,
    /// 还留着的输入，`base` 是 `input[0]` 在整条输入里的下标。
    input: Vec<f32>,
    base: i64,
    /// 已经收到的输入采样总数。
    total: i64,
    /// 下一个要产出的输出点。
    next: u64,
}

impl ChunkResampler {
    pub fn new(from: u32, to: u32) -> Self {
        Self {
            kernel: (from != to).then(|| Kernel::new(from, to)),
            input: Vec::new(),
            base: 0,
            total: 0,
            next: 0,
        }
    }

    /// 采样率一样：原样透传。
    fn passthrough(&self) -> bool {
        self.kernel.is_none()
    }

    /// 送进一块输入，返回现在就能算出的输出。
    pub fn push(&mut self, samples: &[f32]) -> Vec<f32> {
        if self.passthrough() {
            return samples.to_vec();
        }
        self.input.extend_from_slice(samples);
        self.total += samples.len() as i64;
        self.render(false)
    }

    /// 输入结束：把剩下的输出点都算出来。
    pub fn flush(&mut self) -> Vec<f32> {
        if self.passthrough() {
            return Vec::new();
        }
        self.render(true)
    }

    fn render(&mut self, done: bool) -> Vec<f32> {
        let kernel = self.kernel.as_ref().expect("透传时不会走到这里");
        let mut out = Vec::new();
        if self.total == 0 {
            return out;
        }
        let end = kernel.output_len(self.total as usize) as u64;
        while self.next < end {
            // 这个输出点要用的输入都到了才算；收尾时不够的按 0 补
            if !done && (kernel.center(self.next) + TAPS as f64).floor() >= self.total as f64 {
                break;
            }
            out.push(kernel.output(&self.input, self.base, self.next));
            self.next += 1;
        }
        // 再早的输入以后用不到：最早的输出点也只需要 `center - TAPS` 往后的输入
        let keep_from = ((kernel.center(self.next) - TAPS as f64).ceil() as isize).max(0) as i64;
        let drop = (keep_from - self.base).max(0) as usize;
        if drop > 0 {
            let drop = drop.min(self.input.len());
            self.input.drain(..drop);
            self.base += drop as i64;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(rate: u32, freq: f64, seconds: f64) -> Vec<f32> {
        (0..(f64::from(rate) * seconds) as usize)
            .map(|n| (2.0 * PI * freq * n as f64 / f64::from(rate)).sin() as f32)
            .collect()
    }

    /// 数过零点估频率：截掉两头受边界影响的 32 个采样。
    fn estimate_freq(samples: &[f32], rate: u32) -> f64 {
        let body = &samples[32..samples.len() - 32];
        let crossings = body
            .windows(2)
            .filter(|w| w[0] <= 0.0 && w[1] > 0.0)
            .count();
        crossings as f64 / (body.len() as f64 / f64::from(rate))
    }

    #[test]
    fn common_rates_keep_frequency_and_amplitude() {
        for from in [8000u32, 22050, 24000, 32000, 44100, 48000] {
            let input = sine(from, 440.0, 1.0);
            let out = resample(&input, from, 16000);
            assert!(
                (out.len() as f64 - 16000.0).abs() <= 2.0,
                "{from}: {}",
                out.len()
            );
            let freq = estimate_freq(&out, 16000);
            assert!((freq - 440.0).abs() < 3.0, "{from}: 估得 {freq}");
            let peak = out.iter().fold(0.0f32, |m, s| m.max(s.abs()));
            assert!((peak - 1.0).abs() < 0.05, "{from}: 峰值 {peak}");
        }
    }

    #[test]
    fn upsampling_works_too() {
        let input = sine(16000, 300.0, 0.5);
        let out = resample(&input, 16000, 48000);
        assert!((out.len() as i64 - 24000).abs() <= 2, "{}", out.len());
        assert!((estimate_freq(&out, 48000) - 300.0).abs() < 3.0);
    }

    #[test]
    fn dc_and_edge_cases() {
        // 直流信号的增益应为 1
        let out = resample(&[0.5f32; 2000], 44100, 16000);
        let middle = out[out.len() / 2];
        assert!((middle - 0.5).abs() < 0.01, "{middle}");
        assert!(resample(&[], 44100, 16000).is_empty());
        assert_eq!(resample(&[0.25, 0.5], 16000, 16000), vec![0.25, 0.5]);
        assert_eq!(resample(&[0.1; 10], 0, 16000).len(), 0);
    }

    /// 分块喂进去、最后收尾，结果和整段一次算的一样。
    #[test]
    fn chunked_resampling_matches_whole_buffer() {
        for from in [44100u32, 48000] {
            let input = sine(from, 440.0, 0.5);
            let whole = resample(&input, from, 16000);
            let mut chunked = ChunkResampler::new(from, 16000);
            let mut out = Vec::new();
            // 不规则的块长，包括比滤波器核（16 阶）还短的
            let mut rest = input.as_slice();
            for size in [1000usize, 7, 2048, 1, 300, 5000] {
                let (head, tail) = rest.split_at(size.min(rest.len()));
                out.extend(chunked.push(head));
                rest = tail;
            }
            out.extend(chunked.push(rest));
            out.extend(chunked.flush());
            assert_eq!(out.len(), whole.len(), "{from}");
            for (a, b) in out.iter().zip(&whole) {
                assert!((a - b).abs() < 1e-6, "{from}: {a} 对 {b}");
            }
        }
        // 采样率一样时原样透传
        let mut same = ChunkResampler::new(16000, 16000);
        assert_eq!(same.push(&[0.1, 0.2]), vec![0.1, 0.2]);
        assert!(same.flush().is_empty());
    }
}
