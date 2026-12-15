//! 播放（cpal）。和录音一样，音频流留在独立线程上；先把音频重采样到设备的采样率，
//! 回调里只做查表和声道复制。

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, FromSample, OutputCallbackInfo, SizedSample, Stream, SupportedStreamConfig};

use crate::pcm::Pcm;

/// 一次播放。丢弃时会立刻停止。
pub struct Playback {
    stop: Arc<AtomicBool>,
    cursor: Arc<AtomicUsize>,
    total: usize,
    sample_rate: u32,
    thread: Option<JoinHandle<()>>,
}

impl Playback {
    /// 已经播到的位置（秒）。
    pub fn position(&self) -> f64 {
        self.cursor.load(Ordering::Relaxed) as f64 / f64::from(self.sample_rate.max(1))
    }

    /// 总时长（秒）。
    pub fn duration(&self) -> f64 {
        self.total as f64 / f64::from(self.sample_rate.max(1))
    }

    /// 是否还在播（放完或被停掉之后为 false）。
    pub fn is_playing(&self) -> bool {
        self.thread
            .as_ref()
            .is_some_and(|thread| !thread.is_finished())
    }

    /// 立刻停止。
    pub fn stop(mut self) {
        self.finish();
    }

    fn finish(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        if self.thread.is_some() {
            self.finish();
        }
    }
}

/// 播放一段音频。`on_finished` 在自然播完时调用（被停掉时不调用），
/// 运行在播放线程上，不要在里面做界面操作。
pub fn play(pcm: &Pcm, on_finished: Option<Box<dyn FnOnce() + Send>>) -> Result<Playback> {
    if pcm.samples.is_empty() {
        return Err(anyhow!("没有可播放的音频"));
    }
    let stop = Arc::new(AtomicBool::new(false));
    let cursor = Arc::new(AtomicUsize::new(0));
    let (ready, ready_rx) = std::sync::mpsc::channel::<Result<(u32, usize), String>>();
    let thread_stop = Arc::clone(&stop);
    let thread_cursor = Arc::clone(&cursor);
    let pcm = pcm.clone();
    let thread = std::thread::Builder::new()
        .name("audio-playback".into())
        .spawn(move || playback_thread(pcm, thread_stop, thread_cursor, on_finished, ready))
        .context("无法启动播放线程")?;
    let (sample_rate, total) = match ready_rx.recv_timeout(Duration::from_secs(10)) {
        Ok(Ok(value)) => value,
        Ok(Err(message)) => {
            stop.store(true, Ordering::SeqCst);
            let _ = thread.join();
            return Err(anyhow!(message));
        }
        Err(_) => {
            stop.store(true, Ordering::SeqCst);
            return Err(anyhow!("播放设备没有响应"));
        }
    };
    Ok(Playback {
        stop,
        cursor,
        total,
        sample_rate,
        thread: Some(thread),
    })
}

#[allow(clippy::too_many_arguments)]
fn playback_thread(
    pcm: Pcm,
    stop: Arc<AtomicBool>,
    cursor: Arc<AtomicUsize>,
    on_finished: Option<Box<dyn FnOnce() + Send>>,
    ready: std::sync::mpsc::Sender<Result<(u32, usize), String>>,
) {
    let opened = open_stream(&pcm, &cursor);
    let (stream, sample_rate, total) = match opened {
        Ok(opened) => opened,
        Err(message) => {
            let _ = ready.send(Err(message));
            return;
        }
    };
    let _ = ready.send(Ok((sample_rate, total)));
    while cursor.load(Ordering::Relaxed) < total && !stop.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(40));
    }
    drop(stream);
    if !stop.load(Ordering::SeqCst) {
        if let Some(on_finished) = on_finished {
            on_finished();
        }
    }
}

/// 打开输出流，返回（流，设备采样率，总帧数）。
fn open_stream(pcm: &Pcm, cursor: &Arc<AtomicUsize>) -> Result<(Stream, u32, usize), String> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or_else(|| "没有可用的播放设备，请检查音箱或耳机".to_string())?;
    let config = device
        .default_output_config()
        .map_err(|err| format!("读取播放设备参数失败：{err}"))?;
    let sample_rate = config.sample_rate();
    let frames = pcm.resampled(sample_rate).samples;
    let total = frames.len();
    let error =
        move |err: cpal::Error| crate::engine::log_line(&format!("[audio] 播放流出错：{err}"));
    let stream = match config.sample_format() {
        cpal::SampleFormat::I8 => build_output::<i8>(&device, config, frames, cursor, error),
        cpal::SampleFormat::I16 => build_output::<i16>(&device, config, frames, cursor, error),
        cpal::SampleFormat::I32 => build_output::<i32>(&device, config, frames, cursor, error),
        cpal::SampleFormat::F32 => build_output::<f32>(&device, config, frames, cursor, error),
        other => return Err(format!("播放设备用了不支持的采样格式 {other}")),
    }?;
    stream
        .play()
        .map_err(|err| format!("启动播放失败：{err}"))?;
    Ok((stream, sample_rate, total))
}

fn build_output<T>(
    device: &Device,
    config: SupportedStreamConfig,
    frames: Vec<f32>,
    cursor: &Arc<AtomicUsize>,
    error: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<Stream, String>
where
    T: SizedSample,
    T: FromSample<f32>,
{
    let channels = usize::from(config.channels().max(1));
    let cursor = Arc::clone(cursor);
    let stream = device
        .build_output_stream(
            config.into(),
            move |data: &mut [T], _: &OutputCallbackInfo| {
                let start = cursor.load(Ordering::Relaxed);
                let frames_in_buffer = data.len().div_ceil(channels);
                for (offset, frame) in data.chunks_mut(channels).enumerate() {
                    // 放完以后补静音
                    let value = frames.get(start + offset).copied().unwrap_or(0.0);
                    for sample in frame.iter_mut() {
                        *sample = T::from_sample(value);
                    }
                }
                cursor.store(start + frames_in_buffer, Ordering::Relaxed);
            },
            error,
            None,
        )
        .map_err(|err| format!("打开播放设备失败：{err}"))?;
    Ok(stream)
}
