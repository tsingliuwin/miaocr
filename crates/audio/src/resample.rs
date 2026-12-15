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

/// 把 `input` 从 `from` Hz 变换到 `to` Hz。输出长度约为 `input.len() * to / from`。
pub fn resample(input: &[f32], from: u32, to: u32) -> Vec<f32> {
    if input.is_empty() || from == 0 || to == 0 {
        return Vec::new();
    }
    if from == to {
        return input.to_vec();
    }
    let g = gcd(from, to);
    let (l, m) = (u64::from(to / g), u64::from(from / g));
    // 截止频率取奈奎斯特频率的 85%，单位是「每个输入采样的周期数」。
    let cutoff = 0.425 * f64::from(to).min(f64::from(from)) / f64::from(from);
    let gain = 2.0 * cutoff;

    // 滤波器核 |x| ∈ [0, TAPS]，对称，所以只存一半多一点。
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

    let n_out = ((input.len() as u128 - 1) * u128::from(l) / u128::from(m)) as usize + 1;
    let mut out = Vec::with_capacity(n_out);
    for k in 0..n_out {
        let center = k as f64 * m as f64 / l as f64;
        let first = (center - TAPS as f64).ceil() as isize;
        let last = (center + TAPS as f64).floor() as isize;
        let mut acc = 0.0f32;
        for i in first..=last {
            if i < 0 || i as usize >= input.len() {
                continue;
            }
            let offset = (i as f64 - center).abs() * TABLE_RES as f64;
            let pos = offset as usize;
            let h = table[pos] + (table[pos + 1] - table[pos]) * (offset - pos as f64) as f32;
            acc += input[i as usize] * h;
        }
        out.push(acc);
    }
    out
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
}
