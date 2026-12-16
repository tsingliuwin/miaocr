//! 各工具页面。文字识别、语音识别、语音合成各有自己的页面；组合应用里的
//! 截图翻译朗读是流水线页面（`compose`）；「问 AI」是对话页（`chat`）；
//! 其余应用共用 `tool` 里的通用工作台。

pub mod asr;
pub mod chat;
pub mod compose;
pub mod ocr;
pub mod tool;
pub mod tts;
