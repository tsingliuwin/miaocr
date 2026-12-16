//! 麦克风录音（cpal）。音频流必须留在创建它的线程上，所以录音跑在独立线程里，
//! 采样写进共享缓冲区，调用方随时可以读取电平和已录内容，停止时把线程收掉。

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{
    Device, FromSample, InputCallbackInfo, Sample, SizedSample, Stream, SupportedStreamConfig,
};

use crate::pcm::Pcm;

/// 一个录音设备。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputDevice {
    /// 传给 [`Recorder::start`] 的设备 id。
    pub id: String,
    pub name: String,
}

/// 系统里的录音设备，按系统给的顺序。
pub fn input_devices() -> Vec<InputDevice> {
    let host = cpal::default_host();
    let Ok(devices) = host.input_devices() else {
        return Vec::new();
    };
    // cpal 已经只列出支持采集的设备
    devices
        .map(|device| InputDevice {
            id: device.id().map(|id| id.to_string()).unwrap_or_default(),
            name: device
                .description()
                .map(|description| description.name().to_string())
                .unwrap_or_default(),
        })
        .collect()
}

struct Shared {
    samples: Mutex<Vec<f32>>,
    /// 最近一次回调的 RMS，按 f32 位存储。
    level: AtomicU32,
    sample_rate: AtomicU32,
}

/// 正在进行的一次录音。丢弃等同停止。
pub struct Recorder {
    shared: Arc<Shared>,
    stop: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Recorder {
    /// 开始录音。`device_id` 为 [`None`] 时用系统默认设备。
    pub fn start(device_id: Option<&str>) -> Result<Self> {
        let shared = Arc::new(Shared {
            samples: Mutex::new(Vec::new()),
            level: AtomicU32::new(0),
            sample_rate: AtomicU32::new(16000),
        });
        let (stop, stop_rx) = mpsc::channel::<()>();
        let (ready, ready_rx) = mpsc::channel::<Result<(), String>>();
        let device_id = device_id.map(str::to_string);
        let thread_shared = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("audio-capture".into())
            .spawn(move || capture_thread(thread_shared, device_id.as_deref(), stop_rx, ready))
            .context("无法启动录音线程")?;
        match ready_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(())) => {}
            Ok(Err(message)) => {
                let _ = stop.send(());
                return Err(anyhow!(message));
            }
            Err(_) => return Err(anyhow!("录音设备没有响应")),
        }
        Ok(Self {
            shared,
            stop: Some(stop),
            thread: Some(thread),
        })
    }

    /// 已录到的音频（拷贝）。
    pub fn snapshot(&self) -> Pcm {
        let samples = self
            .shared
            .samples
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Pcm {
            sample_rate: self.sample_rate(),
            samples: samples.clone(),
        }
    }

    /// 录音设备的采样率。
    pub fn sample_rate(&self) -> u32 {
        self.shared.sample_rate.load(Ordering::SeqCst)
    }

    /// 从 `cursor` 开始的新录音（拷贝），并把 `cursor` 挪到末尾。
    /// 流式识别一块一块地取新声音用。
    pub fn take_since(&self, cursor: &mut usize) -> Vec<f32> {
        let samples = self
            .shared
            .samples
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fresh = samples[(*cursor).min(samples.len())..].to_vec();
        *cursor = samples.len();
        fresh
    }

    /// 当前电平（RMS，0 到 1），给界面画音量条。
    pub fn level(&self) -> f32 {
        f32::from_bits(self.shared.level.load(Ordering::SeqCst))
    }

    /// 已录时长（秒）。
    pub fn duration(&self) -> f64 {
        let samples = self
            .shared
            .samples
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        f64::from(samples.len() as u32)
            / f64::from(self.shared.sample_rate.load(Ordering::SeqCst).max(1))
    }

    /// 停止录音并返回结果。
    pub fn stop(mut self) -> Result<Pcm> {
        self.finish()
    }

    fn finish(&mut self) -> Result<Pcm> {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            thread.join().map_err(|_| anyhow!("录音线程异常退出"))?;
        }
        Ok(self.snapshot())
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        if self.thread.is_some() {
            let _ = self.finish();
        }
    }
}

fn capture_thread(
    shared: Arc<Shared>,
    device_id: Option<&str>,
    stop: Receiver<()>,
    ready: Sender<Result<(), String>>,
) {
    let stream = match open_stream(&shared, device_id) {
        Ok(stream) => stream,
        Err(message) => {
            let _ = ready.send(Err(message));
            return;
        }
    };
    let _ = ready.send(Ok(()));
    loop {
        match stop.recv_timeout(Duration::from_millis(100)) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
    drop(stream);
}

/// 打开录音流并开始采集；失败时返回给人看的原因。
fn open_stream(shared: &Arc<Shared>, device_id: Option<&str>) -> Result<Stream, String> {
    let host = cpal::default_host();
    let device = match device_id {
        Some(id) => {
            let id = id.parse().map_err(|_| format!("录音设备编号无效：{id}"))?;
            host.device_by_id(&id)
                .ok_or_else(|| format!("找不到录音设备（可能已被拔掉）"))?
        }
        None => host
            .default_input_device()
            .ok_or_else(|| "没有可用的录音设备，请检查麦克风".to_string())?,
    };
    let config = device
        .default_input_config()
        .map_err(|err| format!("读取录音设备参数失败：{err}"))?;
    shared
        .sample_rate
        .store(config.sample_rate(), Ordering::SeqCst);
    let shared = Arc::clone(shared);
    let error = move |err: cpal::Error| log(&format!("[audio] 录音流出错：{err}"));
    match config.sample_format() {
        cpal::SampleFormat::I8 => build_input::<i8>(&device, config, shared, error),
        cpal::SampleFormat::I16 => build_input::<i16>(&device, config, shared, error),
        cpal::SampleFormat::I32 => build_input::<i32>(&device, config, shared, error),
        cpal::SampleFormat::F32 => build_input::<f32>(&device, config, shared, error),
        other => Err(format!("录音设备用了不支持的采样格式 {other}")),
    }
}

fn build_input<T>(
    device: &Device,
    config: SupportedStreamConfig,
    shared: Arc<Shared>,
    error: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<Stream, String>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let channels = usize::from(config.channels().max(1));
    let stream = device
        .build_input_stream(
            config.into(),
            move |data: &[T], _: &InputCallbackInfo| {
                // 各声道求平均下混成单声道
                let mut mono = Vec::with_capacity(data.len() / channels);
                for frame in data.chunks(channels) {
                    mono.push(
                        frame.iter().map(|s| f32::from_sample(*s)).sum::<f32>()
                            / frame.len() as f32,
                    );
                }
                let energy = mono.iter().map(|s| s * s).sum::<f32>() / mono.len().max(1) as f32;
                shared
                    .level
                    .store(energy.sqrt().to_bits(), Ordering::Relaxed);
                shared
                    .samples
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .extend_from_slice(&mono);
            },
            error,
            None,
        )
        .map_err(|err| format!("打开录音设备失败：{err}"))?;
    stream
        .play()
        .map_err(|err| format!("启动录音失败：{err}"))?;
    Ok(stream)
}

fn log(message: &str) {
    crate::engine::log_line(message);
}
