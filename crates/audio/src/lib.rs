//! 「耳朵和嘴」：单声道 PCM 的表示、解码、重采样，麦克风录音与播放，
//! 以及对外置音频引擎（`miaocr-audio-engine`，封装 sherpa-onnx）的封装。
//!
//! 对界面框架零依赖。语音识别和合成都通过 [`engine`] 交给引擎子进程完成，
//! 主程序里没有 sherpa-onnx，也不会和它自带的 ONNX Runtime 冲突。

pub mod asr;
pub mod capture;
pub mod decode;
pub mod engine;
pub mod pcm;
pub mod playback;
pub mod resample;
pub mod stream;
pub mod tts;
pub mod wav;

pub use asr::{transcribe, transcribe_file, Segment, TranscribeOptions, Transcript};
pub use capture::{input_devices, Recorder};
pub use engine::{
    cancel_token, engine_available, engine_path, is_cancelled, set_log, shutdown_engine, Cancel,
    Cancelled,
};
pub use pcm::{Pcm, ASR_SAMPLE_RATE};
pub use playback::{play, Playback};
pub use resample::ChunkResampler;
pub use stream::{LiveEvent, LiveRecognizer, STREAM_PACK, STREAM_SAMPLE_RATE};
pub use tts::{synthesize, voices, SynthesizeOptions, Voice};
