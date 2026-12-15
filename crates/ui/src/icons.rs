//! 应用元数据里的图标名到图标资源的映射。
//!
//! 图标名只是字符串，是为了让 `apps` crate 不依赖界面库；
//! 这里集中把名字换成 gpui-kit 自带的图标。

use gpui_kit::assets::IconName;

pub fn icon_for(key: &str) -> IconName {
    match key {
        "scan-text" => IconName::ScanText,
        "eraser" => IconName::Eraser,
        "scissors" => IconName::Scissors,
        "expand" => IconName::Expand,
        "tags" => IconName::Tags,
        "sigma" => IconName::Sigma,
        "table" => IconName::Table,
        "image" => IconName::Image,
        "mic" => IconName::Mic,
        "audio-lines" => IconName::AudioLines,
        "languages" => IconName::Languages,
        "captions" => IconName::Captions,
        "id-card" => IconName::IdCard,
        "sparkles" => IconName::Sparkles,
        _ => IconName::Sparkles,
    }
}
