//! 文字转语音：Kokoro v1.1 多语（经音频引擎）。

use anyhow::{bail, Result};
use serde_json::{json, Map};

use crate::{engine, pcm::Pcm, Cancel};

/// 一个音色。`sid` 是模型里的说话人编号，和模型元数据里的 `id2speaker` 一一对应。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Voice {
    pub sid: i32,
    pub name: &'static str,
    /// 「英语」「中文」这样的语言名。
    pub language: &'static str,
    /// 「女」或「男」。
    pub gender: &'static str,
}

impl Voice {
    /// 界面上显示的名字，例如「中文 · 女（zf_001）」。
    pub fn label(&self) -> String {
        format!("{} · {}（{}）", self.language, self.gender, self.name)
    }
}

/// 界面上可选的音色。Kokoro v1.1 一共 103 个（3 个英语女声、55 个中文女声、45 个中文男声），
/// 下拉框里放不下，这里从每种里挑了排在前面的一部分；编号和模型元数据核对过。
pub fn voices() -> &'static [Voice] {
    const ENGLISH: &[(&str, i32)] = &[("af_maple", 0), ("af_sol", 1), ("bf_vale", 2)];
    const CHINESE_FEMALE: &[(&str, i32)] = &[
        ("zf_001", 3),
        ("zf_002", 4),
        ("zf_003", 5),
        ("zf_004", 6),
        ("zf_005", 7),
        ("zf_006", 8),
        ("zf_007", 9),
        ("zf_008", 10),
        ("zf_017", 11),
        ("zf_018", 12),
        ("zf_019", 13),
        ("zf_021", 14),
    ];
    const CHINESE_MALE: &[(&str, i32)] = &[
        ("zm_009", 58),
        ("zm_010", 59),
        ("zm_011", 60),
        ("zm_012", 61),
        ("zm_013", 62),
        ("zm_014", 63),
        ("zm_015", 64),
        ("zm_016", 65),
    ];

    static VOICES: std::sync::OnceLock<Vec<Voice>> = std::sync::OnceLock::new();
    VOICES.get_or_init(|| {
        let mut voices = Vec::new();
        for (name, sid) in ENGLISH {
            voices.push(Voice {
                sid: *sid,
                name,
                language: "英语",
                gender: "女",
            });
        }
        for (name, sid) in CHINESE_FEMALE {
            voices.push(Voice {
                sid: *sid,
                name,
                language: "中文",
                gender: "女",
            });
        }
        for (name, sid) in CHINESE_MALE {
            voices.push(Voice {
                sid: *sid,
                name,
                language: "中文",
                gender: "男",
            });
        }
        voices
    })
}

/// 默认音色：第一个中文女声。
pub const DEFAULT_VOICE: i32 = 3;

#[derive(Debug, Clone)]
pub struct SynthesizeOptions {
    /// 说话人编号，见 [`voices`]。
    pub sid: i32,
    /// 语速，1.0 为正常，范围 0.5 到 2.0。
    pub speed: f32,
    pub threads: i32,
}

impl Default for SynthesizeOptions {
    fn default() -> Self {
        Self {
            sid: DEFAULT_VOICE,
            speed: 1.0,
            threads: crate::asr::default_threads(),
        }
    }
}

/// 把文字合成为 24 kHz 单声道音频。
pub fn synthesize(
    text: &str,
    opts: &SynthesizeOptions,
    progress: &dyn Fn(f32, &str),
    cancel: &Cancel,
) -> Result<Pcm> {
    let text = text.trim();
    if text.is_empty() {
        bail!("请输入要朗读的文字");
    }
    let mut params = Map::new();
    params.insert("model_dir".into(), json!(engine::model_dir("tts/kokoro")));
    params.insert("sid".into(), json!(opts.sid));
    params.insert("speed".into(), json!(opts.speed.clamp(0.5, 2.0)));
    params.insert("threads".into(), json!(opts.threads));

    progress(0.0, "正在加载合成模型…");
    let (samples, sample_rate, _elapsed) = engine::synthesize_raw(
        text,
        params,
        &|fraction| progress(0.05 + 0.95 * fraction, "正在合成…"),
        cancel,
    )?;
    Ok(Pcm {
        sample_rate,
        samples,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voices_have_unique_ids_and_known_range() {
        let voices = voices();
        assert_eq!(voices.len(), 23);
        let mut ids: Vec<i32> = voices.iter().map(|v| v.sid).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), voices.len(), "音色编号重复");
        assert!(ids.iter().all(|sid| (0..103).contains(sid)));
        assert!(voices.iter().any(|v| v.sid == DEFAULT_VOICE));
        assert_eq!(voices[0].label(), "英语 · 女（af_maple）");
    }

    #[test]
    fn empty_text_is_rejected() {
        let err = synthesize(
            "   ",
            &SynthesizeOptions::default(),
            &|_, _| {},
            &crate::engine::cancel_token(),
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "请输入要朗读的文字");
    }
}
