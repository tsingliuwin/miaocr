//! 应用的输入输出，以及进度与取消。

use anyhow::{anyhow, Result};
use image::DynamicImage;

/// 一张图片，附带来源说明（文件名、「剪贴板」、「屏幕选区」等），用于界面显示。
#[derive(Debug, Clone)]
pub struct ImagePayload {
    pub image: DynamicImage,
    pub source: String,
}

/// 一段单声道音频。
#[derive(Debug, Clone)]
pub struct AudioPayload {
    /// 采样值，范围大致在 `[-1, 1]`。
    pub samples: Vec<f32>,
    pub sample_rate: u32,
    pub source: String,
}

/// 交给应用的一次输入。
#[derive(Debug, Clone)]
pub enum Input {
    Image(ImagePayload),
    Audio(AudioPayload),
    Text(String),
}

/// 应用的一次产出。
#[derive(Debug, Clone)]
pub enum Output {
    Text(String),
    Image(ImagePayload),
    Audio(AudioPayload),
    /// 组合应用一次给出几样东西：一段文字，外加可选的图片和音频。
    Composite {
        text: String,
        image: Option<ImagePayload>,
        audio: Option<AudioPayload>,
    },
}

impl Output {
    /// 产出里的文字部分（图片、音频不算）。
    pub fn text(&self) -> Option<&str> {
        match self {
            Output::Text(text) => Some(text),
            Output::Composite { text, .. } => Some(text),
            Output::Image(_) | Output::Audio(_) => None,
        }
    }

    /// 产出里的图片部分。
    pub fn image(&self) -> Option<&ImagePayload> {
        match self {
            Output::Image(payload) => Some(payload),
            Output::Composite { image, .. } => image.as_ref(),
            Output::Text(_) | Output::Audio(_) => None,
        }
    }

    /// 产出里的音频部分。
    pub fn audio(&self) -> Option<&AudioPayload> {
        match self {
            Output::Audio(payload) => Some(payload),
            Output::Composite { audio, .. } => audio.as_ref(),
            Output::Text(_) | Output::Image(_) => None,
        }
    }
}

impl Input {
    pub fn from_image(image: DynamicImage, source: impl Into<String>) -> Self {
        Input::Image(ImagePayload {
            image,
            source: source.into(),
        })
    }

    /// 取出图片输入；类型不符时报错。
    pub fn into_image(self) -> Result<ImagePayload> {
        match self {
            Input::Image(img) => Ok(img),
            other => Err(anyhow!(
                "这个应用需要图片输入，收到的是 {}",
                other.kind_label()
            )),
        }
    }

    /// 取出文本输入；类型不符时报错。
    pub fn into_text(self) -> Result<String> {
        match self {
            Input::Text(text) => Ok(text),
            other => Err(anyhow!(
                "这个应用需要文本输入，收到的是 {}",
                other.kind_label()
            )),
        }
    }

    /// 取出音频输入；类型不符时报错。
    pub fn into_audio(self) -> Result<AudioPayload> {
        match self {
            Input::Audio(audio) => Ok(audio),
            other => Err(anyhow!(
                "这个应用需要音频输入，收到的是 {}",
                other.kind_label()
            )),
        }
    }

    pub fn kind_label(&self) -> &'static str {
        match self {
            Input::Image(_) => "图片",
            Input::Audio(_) => "音频",
            Input::Text(_) => "文本",
        }
    }
}

/// 进度回调。`fraction` 取 0 到 1，`message` 是给人看的一句说明。
pub trait Progress: Send + Sync {
    fn report(&self, fraction: f32, message: &str);
}

/// 什么也不做的进度回调，给不需要反馈的调用方（比如 Agent 工具）用。
pub struct NoProgress;

impl Progress for NoProgress {
    fn report(&self, _fraction: f32, _message: &str) {}
}

/// 取消信号。应用在批次之间或分块之间检查它，及时停手。
#[derive(Debug, Clone, Default)]
pub struct CancelToken(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// 底层的标志，给需要自己持有 `Arc<AtomicBool>` 的调用方（音频引擎）用。
    pub fn flag(&self) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        self.0.clone()
    }
}

/// 把一个闭包当进度回调用。
pub struct FnProgress<'a>(pub &'a (dyn Fn(f32, &str) + Sync));

impl Progress for FnProgress<'_> {
    fn report(&self, fraction: f32, message: &str) {
        (self.0)(fraction, message)
    }
}

/// 应用被取消时返回的错误。
#[derive(Debug)]
pub struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("已取消")
    }
}

impl std::error::Error for Cancelled {}

/// 应用运行中途停下的原因。
pub type AppError = anyhow::Error;

pub fn cancelled() -> AppError {
    anyhow!(Cancelled)
}

/// 判断一个错误是不是「用户取消」。
pub fn is_cancelled(err: &AppError) -> bool {
    err.is::<Cancelled>()
}
