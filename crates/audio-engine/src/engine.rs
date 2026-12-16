//! 模型对象的构造与推理。命令行小工具和 JSON 协议共用这一层。

use std::path::Path;

use anyhow::{bail, Context, Result};
use sherpa_onnx::{
    OfflineRecognizerConfig, OfflineSenseVoiceModelConfig, OfflineTtsConfig,
    OfflineTtsKokoroModelConfig, OnlineRecognizerConfig, OnlineTransducerModelConfig,
    VadModelConfig, VoiceActivityDetector,
};

/// 转成 sherpa-onnx 能接受的路径字符串：UTF-8 + 正斜杠。
pub fn path_string(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn existing(dir: &Path, name: &str) -> Option<String> {
    let path = dir.join(name);
    path.is_file().then(|| path_string(&path))
}

/// SenseVoice-small 离线识别器的配置。模型目录里放 `model.int8.onnx` 和 `tokens.txt`。
pub fn sense_voice_config(
    model_dir: &Path,
    language: &str,
    use_itn: bool,
    threads: i32,
) -> Result<OfflineRecognizerConfig> {
    let model = existing(model_dir, "model.int8.onnx")
        .or_else(|| existing(model_dir, "model.onnx"))
        .context("模型目录里没有 model.int8.onnx / model.onnx")?;
    let tokens = existing(model_dir, "tokens.txt").context("模型目录里没有 tokens.txt")?;
    let language = match language {
        "" | "auto" => "auto",
        "zh" | "en" | "ja" | "ko" | "yue" => language,
        other => bail!("不支持的语言：{other}"),
    };
    let mut config = OfflineRecognizerConfig::default();
    config.model_config.sense_voice = OfflineSenseVoiceModelConfig {
        model: Some(model),
        language: Some(language.to_string()),
        use_itn,
    };
    config.model_config.tokens = Some(tokens);
    config.model_config.num_threads = threads.max(1);
    config.model_config.provider = Some("cpu".to_string());
    Ok(config)
}

/// 流式识别（Zipformer transducer，中英双语）的配置。模型目录里是 encoder / decoder /
/// joiner 和 `tokens.txt`：优先用官方发布的 `*-epoch-99-avg-1`，其中量化版（int8）优先。
pub fn zipformer_config(model_dir: &Path, threads: i32) -> Result<OnlineRecognizerConfig> {
    let pick = |names: &[&str]| -> Result<String> {
        names
            .iter()
            .find_map(|name| existing(model_dir, name))
            .with_context(|| format!("模型目录里没有 {}", names[0]))
    };
    let mut config = OnlineRecognizerConfig::default();
    config.model_config.transducer = OnlineTransducerModelConfig {
        encoder: Some(pick(&[
            "encoder-epoch-99-avg-1.int8.onnx",
            "encoder-epoch-99-avg-1.onnx",
            "encoder.int8.onnx",
            "encoder.onnx",
        ])?),
        decoder: Some(pick(&["decoder-epoch-99-avg-1.onnx", "decoder.onnx"])?),
        joiner: Some(pick(&[
            "joiner-epoch-99-avg-1.int8.onnx",
            "joiner-epoch-99-avg-1.onnx",
            "joiner.int8.onnx",
            "joiner.onnx",
        ])?),
    };
    config.model_config.tokens =
        Some(existing(model_dir, "tokens.txt").context("模型目录里没有 tokens.txt")?);
    config.model_config.num_threads = threads.max(1);
    config.model_config.provider = Some("cpu".to_string());
    config.feat_config.sample_rate = 16000;
    config.feat_config.feature_dim = 80;
    config.decoding_method = Some("greedy_search".to_string());
    // 端点检测：说完一句停顿一小会儿就算一句结束，和 VAD 一起断句
    config.enable_endpoint = true;
    config.rule2_min_trailing_silence = 0.8;
    config.rule3_min_utterance_length = 20.0;
    Ok(config)
}

/// Kokoro v1.1 多语合成器的配置。目录里的词典、分词词典、espeak 数据有哪个用哪个。
pub fn kokoro_config(model_dir: &Path, threads: i32) -> Result<OfflineTtsConfig> {
    let model = existing(model_dir, "model.onnx").context("模型目录里没有 model.onnx")?;
    let tokens = existing(model_dir, "tokens.txt").context("模型目录里没有 tokens.txt")?;
    let voices = {
        let single = model_dir.join("voices.bin");
        let dir = model_dir.join("voices");
        if single.is_file() {
            Some(path_string(&single))
        } else if dir.is_dir() {
            Some(path_string(&dir))
        } else {
            bail!("模型目录里没有 voices.bin / voices")
        }
    };
    let lexicon: Vec<String> = ["lexicon-us-en.txt", "lexicon-zh.txt", "lexicon-gb-en.txt"]
        .iter()
        .filter_map(|name| existing(model_dir, name))
        .collect();
    let dict_dir = model_dir
        .join("dict")
        .is_dir()
        .then(|| path_string(&model_dir.join("dict")));
    let data_dir = model_dir
        .join("espeak-ng-data")
        .is_dir()
        .then(|| path_string(&model_dir.join("espeak-ng-data")));
    let rule_fsts: Vec<String> = ["number-zh.fst", "phone-zh.fst", "date-zh.fst"]
        .iter()
        .filter_map(|name| existing(model_dir, name))
        .collect();

    let mut config = OfflineTtsConfig::default();
    config.model.kokoro = OfflineTtsKokoroModelConfig {
        model: Some(model),
        voices,
        tokens: Some(tokens),
        data_dir,
        length_scale: 1.0,
        dict_dir,
        lexicon: (!lexicon.is_empty()).then(|| lexicon.join(",")),
        lang: None,
    };
    config.model.num_threads = threads.max(1);
    config.model.provider = Some("cpu".to_string());
    config.rule_fsts = (!rule_fsts.is_empty()).then(|| rule_fsts.join(","));
    Ok(config)
}

/// Silero VAD。所有字段都得显式给：默认值全为 0。
pub fn silero_config(model: &Path, sample_rate: i32) -> VadModelConfig {
    let mut config = VadModelConfig {
        silero_vad: Default::default(),
        ten_vad: Default::default(),
        sample_rate,
        num_threads: 1,
        provider: Some("cpu".to_string()),
        debug: false,
    };
    config.silero_vad.model = Some(path_string(model));
    config.silero_vad.threshold = 0.5;
    config.silero_vad.min_silence_duration = 0.25;
    config.silero_vad.min_speech_duration = 0.1;
    config.silero_vad.window_size = 512;
    // 超过这个长度的连续语音会被切开，SenseVoice 一次最多处理 30 秒左右。
    config.silero_vad.max_speech_duration = 20.0;
    config
}

/// 语音段：在输入里的起止样本下标 `[start, end)`。
pub type SpeechSpan = (i64, i64);

/// 每次喂给 VAD 的采样数：16 kHz 下的 0.16 秒，即 5 个 512 点窗口。
///
/// 必须小块喂：sherpa-onnx 的检测器按「这一块里有没有语音」判定，起点取块末尾往回退
/// 固定长度，块太大时起点会被算到块末尾；一块里完全没有语音才算一段结束，所以块的
/// 长度也就是结束前的等待时间。整段一次喂进去时 5 秒的音频只会检出最后 1 秒。
const VAD_CHUNK: usize = 16000 * 16 / 100;

/// 对整段音频做 VAD，返回所有语音段。`cancelled` 返回 true 时提前返回已得到的部分。
pub fn run_vad(
    vad: &VoiceActivityDetector,
    samples: &[f32],
    cancelled: &dyn Fn() -> bool,
) -> Vec<SpeechSpan> {
    let mut out = Vec::new();
    vad.reset();
    for chunk in samples.chunks(VAD_CHUNK) {
        vad.accept_waveform(chunk);
        drain(vad, &mut out);
        if cancelled() {
            return out;
        }
    }
    vad.flush();
    drain(vad, &mut out);
    out
}

fn drain(vad: &VoiceActivityDetector, out: &mut Vec<SpeechSpan>) {
    while let Some(segment) = vad.front() {
        let start = segment.start();
        out.push((start, start + i64::from(segment.n())));
        vad.pop();
    }
}

/// SenseVoice 报的语言是 `<|zh|>` 这样的标记，去掉括号只留 `zh`。
pub fn clean_lang(lang: &str) -> String {
    lang.trim_matches(|c| matches!(c, '<' | '>' | '|'))
        .to_string()
}
