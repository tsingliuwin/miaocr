//! 模型包清单：所有可下载的模型都在这里登记，是模型管理页与应用注册表的共同数据源。

use std::sync::OnceLock;

/// 模型包类别，决定它在模型管理页里归到哪一组。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PackCategory {
    Ocr,
    Matting,
    SuperRes,
    Tagging,
    Formula,
    Table,
    Caption,
    Asr,
    Tts,
    Vad,
    Engine,
}

impl PackCategory {
    /// 模型管理页里的分组顺序。
    pub const ALL: &'static [PackCategory] = &[
        PackCategory::Ocr,
        PackCategory::Matting,
        PackCategory::SuperRes,
        PackCategory::Tagging,
        PackCategory::Formula,
        PackCategory::Table,
        PackCategory::Caption,
        PackCategory::Asr,
        PackCategory::Tts,
        PackCategory::Vad,
        PackCategory::Engine,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Ocr => "文字识别",
            Self::Matting => "图片去背景",
            Self::SuperRes => "图像超分",
            Self::Tagging => "图片打标",
            Self::Formula => "公式识别",
            Self::Table => "表格识别",
            Self::Caption => "图片描述",
            Self::Asr => "语音识别",
            Self::Tts => "语音合成",
            Self::Vad => "语音活动检测",
            Self::Engine => "引擎",
        }
    }
}

/// 压缩包形式的文件：下载并校验后解压到 `dir`（相对模型目录），压缩包本身不保留。
/// 就绪判定、占用统计、删除都针对解压出来的 `members`（相对 `dir` 的路径）。
#[derive(Debug, Clone)]
pub struct Archive {
    pub dir: String,
    pub members: Vec<String>,
}

/// 模型包里的一个文件。路径相对于模型目录（`~/.miaocr/models`）。
#[derive(Debug, Clone)]
pub struct ModelFile {
    pub path: String,
    /// 依次尝试的下载地址（国内镜像在前）。
    pub urls: Vec<String>,
    /// SHA-256（小写十六进制）；为空表示只做体积校验。
    pub sha256: String,
    /// 落盘后的最小体积，用来拦住「HTTP 200 + 错误页」这类假成功。
    pub min_bytes: u64,
    /// 完整文件体积，只用于显示下载进度。
    pub bytes: u64,
    /// 压缩包（zip）：`path` 是下载时的落盘位置，解压后删除。
    pub archive: Option<Archive>,
}

#[derive(Debug, Clone)]
pub struct ModelPack {
    pub id: &'static str,
    pub name: String,
    pub category: PackCategory,
    pub version: &'static str,
    pub description: String,
    pub license: String,
    /// 许可证需要额外提醒时写在这里，例如「仅限非商用」。
    pub license_note: String,
    /// 体积或算力较大、CPU 上体验差的模型标为 true，界面会提示建议使用 GPU。
    pub gpu_recommended: bool,
    pub files: Vec<ModelFile>,
    pub total_bytes: u64,
}

/// GitHub 地址的镜像列表：国内代理在前，官方源兜底。
/// 第一个代理是实测可用的；后面的都是候选，某个代理失效（或返回了错误页）时
/// 会因为体积或哈希校验不过而自动换下一个。
pub fn github_mirrors(url: &str) -> Vec<String> {
    vec![
        format!("https://gh-proxy.com/{url}"),
        format!("https://ghproxy.net/{url}"),
        format!("https://mirror.ghproxy.com/{url}"),
        url.to_string(),
    ]
}

/// ModelScope 国内镜像的文件地址。`repo` 形如 `user/model`，`file` 是仓库内相对路径。
pub fn modelscope(repo: &str, file: &str) -> String {
    format!("https://www.modelscope.cn/models/{repo}/resolve/master/{file}")
}

/// HuggingFace 文件地址：国内镜像 hf-mirror.com 在前，官方源兜底。
///
/// `repo` 形如 `user/model`，`file` 是仓库内相对路径。
pub fn hf_mirrors(repo: &str, file: &str) -> Vec<String> {
    vec![
        format!("https://hf-mirror.com/{repo}/resolve/main/{file}"),
        format!("https://huggingface.co/{repo}/resolve/main/{file}"),
    ]
}

/// 声明模型包用的链式构造器。
pub struct PackBuilder(ModelPack);

impl PackBuilder {
    pub fn new(
        id: &'static str,
        name: &str,
        category: PackCategory,
        version: &'static str,
    ) -> Self {
        Self(ModelPack {
            id,
            name: name.to_string(),
            category,
            version,
            description: String::new(),
            license: String::new(),
            license_note: String::new(),
            gpu_recommended: false,
            files: Vec::new(),
            total_bytes: 0,
        })
    }

    pub fn description(mut self, s: &str) -> Self {
        self.0.description = s.to_string();
        self
    }

    pub fn license(mut self, name: &str) -> Self {
        self.0.license = name.to_string();
        self
    }

    /// 许可证需要额外提醒时写在这里（例如「仅限非商用」）。
    pub fn license_note(mut self, s: &str) -> Self {
        self.0.license_note = s.to_string();
        self
    }

    /// 体积或算力较大、CPU 上体验差的模型。
    #[allow(dead_code)] // 目前登记的模型在 CPU 上都可用
    pub fn gpu_recommended(mut self) -> Self {
        self.0.gpu_recommended = true;
        self
    }

    pub fn file(
        mut self,
        path: &str,
        bytes: u64,
        min_bytes: u64,
        sha256: &str,
        urls: Vec<String>,
    ) -> Self {
        self.0.total_bytes += bytes;
        self.0.files.push(ModelFile {
            path: path.to_string(),
            urls,
            sha256: sha256.to_ascii_lowercase(),
            min_bytes,
            bytes,
            archive: None,
        });
        self
    }

    /// 登记一个 zip 压缩包：`dir` 是解压目标（相对模型目录），`members` 是解压后
    /// 应当出现的文件（相对 `dir`），体积统计按压缩包算。
    pub fn archive(
        mut self,
        path: &str,
        bytes: u64,
        min_bytes: u64,
        sha256: &str,
        urls: Vec<String>,
        dir: &str,
        members: &[&str],
    ) -> Self {
        self.0.total_bytes += bytes;
        self.0.files.push(ModelFile {
            path: path.to_string(),
            urls,
            sha256: sha256.to_ascii_lowercase(),
            min_bytes,
            bytes,
            archive: Some(Archive {
                dir: dir.to_string(),
                members: members.iter().map(|m| m.to_string()).collect(),
            }),
        });
        self
    }

    pub fn build(self) -> ModelPack {
        self.0
    }
}

static CATALOG: OnceLock<Vec<ModelPack>> = OnceLock::new();

/// 全部模型包。
pub fn catalog() -> &'static [ModelPack] {
    CATALOG.get_or_init(build_catalog).as_slice()
}

pub fn pack(id: &str) -> Option<&'static ModelPack> {
    catalog().iter().find(|p| p.id == id)
}

/// 清单里实际出现过的类别，按 [`PackCategory::ALL`] 的顺序。
pub fn categories() -> Vec<PackCategory> {
    PackCategory::ALL
        .iter()
        .copied()
        .filter(|c| catalog().iter().any(|p| p.category == *c))
        .collect()
}

fn build_catalog() -> Vec<ModelPack> {
    use PackCategory::*;

    vec![
        // ── 文字识别 ──────────────────────────────────────────────
        // PP-OCRv6（oar-ocr，ONNX）。ModelScope 必须钉住 commit：master 分支的
        // LFS 引用会返回 HTTP 200 + JSON 错误，所以除了体积还要校验 SHA-256。
        PackBuilder::new("ocr-ppocrv6", "PP-OCRv6 small", Ocr, "2026-06")
            .description("中英文场景文字识别（检测 + 识别），内置 ONNX 引擎，高精度")
            .license("Apache-2.0")
            .file(
                "ppocrv6_small_det.onnx",
                9_880_512,
                5 * 1024 * 1024,
                "d73e0058b7a8086bbd57f3d10b8bcd4ff95363f67e06e2762b5e814fe9c9410e",
                vec!["https://www.modelscope.cn/models/greatv/oar-ocr/resolve/3f286c18c934050784bdf25dae4ccf55d197208d/pp-ocrv6_small_det.onnx".into()],
            )
            .file(
                "ppocrv6_small_rec.onnx",
                21_159_378,
                15 * 1024 * 1024,
                "5435fd747c9e0efe15a96d0b378d5bd157e9492ed8fd80edf08f30d02fa24634",
                vec!["https://www.modelscope.cn/models/greatv/oar-ocr/resolve/1684bdef2329ac08227939501a49d91c9cc0d24a/pp-ocrv6_small_rec.onnx".into()],
            )
            .file(
                "ppocrv6_dict.txt",
                74_947,
                50 * 1024,
                "b5f2bfe2bdd9448429e3e82b51c789775d9b42f2403d082b00662eb77e401c5d",
                vec!["https://www.modelscope.cn/models/greatv/oar-ocr/resolve/f5adaf9b173ce1ac489cdf07fc9f001082f4371b/ppocrv6_dict.txt".into()],
            )
            .build(),
        // PP-OCRv5 mobile（ocr-rs，MNN）。
        PackBuilder::new("ocr-ppocrv5-mnn", "PP-OCRv5 mobile (MNN)", Ocr, "2025-05")
            .description("轻量中英文文字识别，内置 MNN 引擎，速度快")
            .license("Apache-2.0")
            .file(
                "PP-OCRv5_mobile_det.mnn",
                4_760_244,
                1024 * 1024,
                "326f846bb5c903282e116ea089e8796b67921586726cca9457730436a79684c3",
                github_mirrors("https://github.com/zibo-chen/rust-paddle-ocr/raw/main/models/PP-OCRv5_mobile_det.mnn"),
            )
            .file(
                "PP-OCRv5_mobile_rec.mnn",
                16_531_596,
                5 * 1024 * 1024,
                "c809800b09263a8d18c678c211e470ffc464cbb33db2e6bde0244766f3feb0db",
                github_mirrors("https://github.com/zibo-chen/rust-paddle-ocr/raw/main/models/PP-OCRv5_mobile_rec.mnn"),
            )
            .file(
                "ppocr_keys_v5.txt",
                74_008,
                10 * 1024,
                "f2ed6bb20a850ce4767fa9b4622d9b282985ab7f0ea8f8c11abd790ca6d2ff94",
                github_mirrors("https://github.com/zibo-chen/rust-paddle-ocr/raw/main/models/ppocr_keys_v5.txt"),
            )
            .build(),
        // ── 图片去背景 ────────────────────────────────────────────
        // U²-Net 一族（rembg 打包的 ONNX 版）。原作者只给代码标了 Apache-2.0，
        // 没有单独说明模型权重的许可，所以这里不替作者下结论，提醒用户自行确认。
        PackBuilder::new("matting-isnet", "IS-Net 通用版", Matting, "2022-04")
            .description("通用主体抠图（人像、商品、动物），边缘细致；CPU 上每张约需数秒")
            .license("Apache-2.0（代码）")
            .license_note("作者未单独说明模型权重的许可证，商用前请自行确认")
            .file(
                "matting/isnet-general-use.onnx",
                178648008_,
                169210824,
                "60920e99c45464f2ba57bee2ad08c919a52bbf852739e96947fbb4358c0d964a",
                vec![
                    modelscope("shiertier/rembg", "isnet-general-use.onnx"),
                    "https://gh-proxy.com/https://github.com/danielgatis/rembg/releases/download/v0.0.0/isnet-general-use.onnx".into(),
                    "https://github.com/danielgatis/rembg/releases/download/v0.0.0/isnet-general-use.onnx".into(),
],
            )
            .build(),
        PackBuilder::new("matting-u2netp", "U²-Netp 轻量版", Matting, "2020-11")
            .description("轻量抠图模型，只有 4.5MB，速度快，边缘较粗糙")
            .license("Apache-2.0（代码）")
            .license_note("作者未单独说明模型权重的许可证，商用前请自行确认")
            .file(
                "matting/u2netp.onnx",
                4574861_,
                4194304,
                "309c8469258dda742793dce0ebea8e6dd393174f89934733ecc8b14c76f4ddd8",
                vec![
                    modelscope("shiertier/rembg", "u2netp.onnx"),
                    "https://gh-proxy.com/https://github.com/danielgatis/rembg/releases/download/v0.0.0/u2netp.onnx".into(),
                    "https://github.com/danielgatis/rembg/releases/download/v0.0.0/u2netp.onnx".into(),
],
            )
            .build(),
        // ── 图像超分 ──────────────────────────────────────────────
        // ONNX 导出版来自社区仓库（BSD-3-Clause，与原项目一致）。
        PackBuilder::new("superres-realesr", "Real-ESRGAN 通用 x4", SuperRes, "2022-04")
            .description("通用 4 倍放大，照片与插画都适用；模型不到 5MB，大图自动分块处理")
            .license("BSD-3-Clause")
            .file(
                "superres/realesr-general-x4v3.onnx",
                4866417_,
                4194304,
                "1940a93ee08283a0a7286183186357b1688fe9fa8ede74604b424586aaddf112",
                hf_mirrors("CoderViking/realesr-general-x4v3-onnx", "realesr-general-x4v3.onnx"),
            )
            .build(),
        // ── 图片打标 ──────────────────────────────────────────────
        // WD14 Tagger v3（ConvNeXt）。官方仓库在 HuggingFace，ModelScope 上有同一份
        // 文件的镜像（体积与 SHA-256 一致）。
        PackBuilder::new("tagging-wd14", "WD14 Tagger v3 (ConvNeXt)", Tagging, "2024-04")
            .description("给动漫插画打标签（人物、服饰、场景、风格），结果可直接用作绘图提示词")
            .license("Apache-2.0")
            .file(
                "tagging/wd14_convnext_v3.onnx",
                394_990_732,
                394_990_732 - 20 * 1024 * 1024,
                "1b8a7abf13d9b8368267df47501d523789c4aeae66b2296ad98483239dfa32eb",
                vec![
                    modelscope("fireicewolf/wd-convnext-tagger-v3", "model.onnx"),
                    "https://hf-mirror.com/SmilingWolf/wd-convnext-tagger-v3/resolve/main/model.onnx".into(),
                    "https://huggingface.co/SmilingWolf/wd-convnext-tagger-v3/resolve/main/model.onnx".into(),
                ],
            )
            .file(
                "tagging/selected_tags.csv",
                308_468,
                300 * 1024,
                "298633d94d0031d2081c0893f29c82eab7f0df00b08483ba8f29d1e979441217",
                vec![
                    modelscope("fireicewolf/wd-convnext-tagger-v3", "selected_tags.csv"),
                    "https://hf-mirror.com/SmilingWolf/wd-convnext-tagger-v3/resolve/main/selected_tags.csv".into(),
                ],
            )
            .build(),
        // ── 图片分类 ──────────────────────────────────────────────
        // 中文 CLIP（ViT-B/16）的 ONNX 量化版：中文、英文名称都能直接和图片比对。
        PackBuilder::new("clip-zh", "中文 CLIP (ViT-B/16)", Tagging, "2022-11")
            .description("判断图片与哪些名称最匹配（零样本分类），中英文名称都可以")
            .license("MIT")
            .file(
                "clip/model_quantized.onnx",
                190_842_404,
                190_842_404 - 10 * 1024 * 1024,
                "a2c2849329eafb24100acec5a9421a39f8cb445296444c5c98855b69e5e7a751",
                vec![
                    modelscope("Xenova/chinese-clip-vit-base-patch16", "onnx/model_quantized.onnx"),
                    "https://hf-mirror.com/Xenova/chinese-clip-vit-base-patch16/resolve/main/onnx/model_quantized.onnx".into(),
                    "https://huggingface.co/Xenova/chinese-clip-vit-base-patch16/resolve/main/onnx/model_quantized.onnx".into(),
                ],
            )
            .file(
                "clip/vocab.txt",
                109_540,
                100 * 1024,
                "45bbac6b341c319adc98a532532882e91a9cefc0329aa57bac9ae761c27b291c",
                vec![
                    modelscope("Xenova/chinese-clip-vit-base-patch16", "onnx/vocab.txt"),
                    "https://hf-mirror.com/Xenova/chinese-clip-vit-base-patch16/resolve/main/onnx/vocab.txt".into(),
                    "https://huggingface.co/Xenova/chinese-clip-vit-base-patch16/resolve/main/onnx/vocab.txt".into(),
                ],
            )
            .build(),
        // ── 公式识别 ──────────────────────────────────────────────
        // TexTeller：ViT 编码器 + Transformer 解码器，把公式图片转成 LaTeX。
        // 用完整精度版：实测 int8 解码器会漏掉整个项（如 e^{-x²}），编码器量化影响较小。
        PackBuilder::new("formula-texteller", "TexTeller 公式识别", Formula, "2024-01")
            .description("把公式图片转成 LaTeX，印刷与手写公式都可以")
            .license("Apache-2.0")
            .file(
                "formula/encoder.onnx",
                343_492_711,
                343_492_711 - 20 * 1024 * 1024,
                "4fa7ca2b89c657ce0505bc5ed764830ff2c056775a388f45aacdd3b390159b2f",
                vec![
                    modelscope("onnx-community/TexTeller-ONNX", "onnx/encoder_model.onnx"),
                    "https://hf-mirror.com/onnx-community/TexTeller-ONNX/resolve/main/onnx/encoder_model.onnx".into(),
                    "https://huggingface.co/onnx-community/TexTeller-ONNX/resolve/main/onnx/encoder_model.onnx".into(),
                ],
            )
            .file(
                "formula/decoder.onnx",
                908_685_018,
                908_685_018 - 40 * 1024 * 1024,
                "c18e352ba151bc44f380e5aa292ddb87c6e8ba5fd19292cea40a59dda3853929",
                vec![
                    modelscope("onnx-community/TexTeller-ONNX", "onnx/decoder_model.onnx"),
                    "https://hf-mirror.com/onnx-community/TexTeller-ONNX/resolve/main/onnx/decoder_model.onnx".into(),
                    "https://huggingface.co/onnx-community/TexTeller-ONNX/resolve/main/onnx/decoder_model.onnx".into(),
                ],
            )
            .file(
                "formula/tokenizer.json",
                1_370_259,
                1_000_000,
                "ec4ca954798a092faf6fefcfa47fb5f85d76cdf6ab170b624ae1a683d53dae14",
                vec![
                    modelscope("onnx-community/TexTeller-ONNX", "tokenizer.json"),
                    "https://hf-mirror.com/onnx-community/TexTeller-ONNX/resolve/main/tokenizer.json".into(),
                    "https://huggingface.co/onnx-community/TexTeller-ONNX/resolve/main/tokenizer.json".into(),
                ],
            )
            .build(),
        // ── 表格识别 ──────────────────────────────────────────────
        // SLANet-plus：找出表格的结构（行、列、合并）和每个单元格的位置，
        // 单元格里的文字由文字识别模型（PP-OCR）读取。
        PackBuilder::new("table-slanet", "SLANet-plus 表格识别", Table, "2022-09")
            .description("分析图片里表格的行列与合并方式，配合文字识别模型还原成可编辑的表格")
            .license("Apache-2.0")
            .file(
                "table/slanet_plus.onnx",
                7_782_138,
                1_000_000,
                "7790c0c13ce064782c9d22ebeb16b4da8216f83d3ba576da962c106ef58386da",
                vec![
                    modelscope("PaddlePaddle/SLANet_plus_onnx", "inference.onnx"),
                    "https://hf-mirror.com/PaddlePaddle/SLANet_plus_onnx/resolve/main/inference.onnx".into(),
                    "https://huggingface.co/PaddlePaddle/SLANet_plus_onnx/resolve/main/inference.onnx".into(),
                ],
            )
            .build(),
        // ── 音频引擎 ──────────────────────────────────────────────
        // 官方 sherpa-onnx（含 ONNX Runtime）封成独立进程 miaocr-audio-engine，
        // 由发版工作流打成 zip 上传。压缩包每次构建字节都会变，所以这里不钉哈希：
        // 下载后只校验体积，引擎是否可用由主程序启动时的 ping 来验证。
        // 文件名由 scripts/package.ps1 生成，下面的地址里的 tag 要跟着主程序版本走
        // （crates/ui/Cargo.toml）；换版本发版时记得一起改。
        PackBuilder::new("engine-audio", "音频引擎 (sherpa-onnx)", Engine, "2.0.4")
            .description("语音识别、语音合成、语音活动检测共用的推理引擎，独立进程运行，自带 ONNX Runtime")
            .license("Apache-2.0")
            .archive(
                "engine/audio/miaocr-audio-engine-2.0.4-win-x64.zip",
                9_120_000,
                6 * 1024 * 1024,
                "",
                github_mirrors("https://github.com/tsingliuwin/miaocr/releases/download/v1.2.0/miaocr-audio-engine-2.0.4-win-x64.zip"),
                "engine/audio",
                &[
                    "miaocr-audio-engine.exe",
                    "sherpa-onnx-c-api.dll",
                    "onnxruntime.dll",
                    "onnxruntime_providers_shared.dll",
                ],
            )
            .build(),
        // ── 语音识别 ──────────────────────────────────────────────
        // sherpa-onnx 导出的 SenseVoice-small 量化版，中英日韩粤五种语言自动识别。
        // 官方仓库在 HuggingFace（csukuangfj）；ModelScope 上有第三方转载，
        // 登记前核对过体积和 SHA-256 与官方一致。
        PackBuilder::new("asr-sensevoice", "SenseVoice-small", Asr, "2024-07")
            .description("中英日韩粤语音转文字，自动判断语言，带标点和数字规整")
            .license("Apache-2.0")
            .file(
                "asr/sensevoice/model.int8.onnx",
                239_233_841,
                239_233_841 - 20 * 1024 * 1024,
                "c71f0ce00bec95b07744e116345e33d8cbbe08cef896382cf907bf4b51a2cd51",
                vec![
                    modelscope("mariolux/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17", "model.int8.onnx"),
                    modelscope("WEAAEW/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17", "model.int8.onnx"),
                    "https://hf-mirror.com/csukuangfj/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17/resolve/main/model.int8.onnx".into(),
                    "https://huggingface.co/csukuangfj/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17/resolve/main/model.int8.onnx".into(),
                ],
            )
            .file(
                "asr/sensevoice/tokens.txt",
                315_894,
                300 * 1024,
                "f449eb28dc567533d7fa59be34e2abca8784f771850c78a47fb731a31429a1dc",
                vec![
                    modelscope("mariolux/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17", "tokens.txt"),
                    "https://hf-mirror.com/csukuangfj/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17/resolve/main/tokens.txt".into(),
                ],
            )
            .build(),
        // ── 语音合成 ──────────────────────────────────────────────
        // Kokoro v1.1 多语版：中英日等语言，上百个音色。英文单词靠词典（lexicon）
        // 发音，中文靠 jieba 分词词典（dict/），三个 fst 负责把数字、日期、电话号码
        // 规整成读音。espeak-ng-data 在 sherpa-onnx 2.x 里已经用不到，不下。
        PackBuilder::new("tts-kokoro", "Kokoro v1.1 多语", Tts, "2024-10")
            .description("中英日等多语种语音合成，音色自然，支持语速调节")
            .license("Apache-2.0")
            .file(
                "tts/kokoro/model.onnx",
                325_561_476,
                325_561_476 - 20 * 1024 * 1024,
                "99db0bc8fd0c5033d249fe922db16768b71b4a6b26cfd93d206fbf66c76efb5f",
                kokoro_urls("model.onnx"),
            )
            .file(
                "tts/kokoro/voices.bin",
                53_790_720,
                50 * 1024 * 1024,
                "e64a5a581d8c2a350d848f51c3121657cd83aa07ed6109172177345874a7244c",
                kokoro_urls("voices.bin"),
            )
            .file(
                "tts/kokoro/tokens.txt",
                1_111,
                1_000,
                "931ab2df2400cd65d580a22402024c2347ced8ae9ea300e545144b1aacc48e14",
                kokoro_urls("tokens.txt"),
            )
            .file(
                "tts/kokoro/lexicon-us-en.txt",
                5_956_885,
                5 * 1024 * 1024,
                "7daaab53a181be9885b853a8582bf1838186317e5dadacbcef9c426d6fa0da14",
                kokoro_urls("lexicon-us-en.txt"),
            )
            .file(
                "tts/kokoro/lexicon-gb-en.txt",
                6_366_635,
                5 * 1024 * 1024,
                "c4cbb37316f62210dff52718a7afcaae24f50c032cc75ab47ae67b831d1049e7",
                kokoro_urls("lexicon-gb-en.txt"),
            )
            .file(
                "tts/kokoro/lexicon-zh.txt",
                2_120_131,
                2 * 1024 * 1024,
                "fea060803db3e59193987f1a3436f56917bda09f3b3595b6588e46ae60cebf93",
                kokoro_urls("lexicon-zh.txt"),
            )
            .file(
                "tts/kokoro/number-zh.fst",
                64_482,
                60 * 1024,
                "743f402181fcfebf76cc2f0546b71fa26476e626fbe4e460fb7b4c3a7a8bd5bd",
                kokoro_urls("number-zh.fst"),
            )
            .file(
                "tts/kokoro/phone-zh.fst",
                88_630,
                80 * 1024,
                "1ac2b6fa56b1442320c4de7db08353bab8963a2b57f365eebcdd3a2d3562f8d7",
                kokoro_urls("phone-zh.fst"),
            )
            .file(
                "tts/kokoro/date-zh.fst",
                59_154,
                50 * 1024,
                "eb8aa079ae3cb81d8f4404992f39d61a0cb990947512b5b8d1e54d1f6980e718",
                kokoro_urls("date-zh.fst"),
            )
            .file(
                "tts/kokoro/dict/jieba.dict.utf8",
                5_071_204,
                4 * 1024 * 1024,
                "3043b77068e09c9904f27cad82f12b6ebe9dbdb5aeff3b25e45ab7f9c1122b55",
                kokoro_urls("dict/jieba.dict.utf8"),
            )
            .file(
                "tts/kokoro/dict/hmm_model.utf8",
                519_739,
                500 * 1024,
                "f17790586ac86dd048c8adffed052c4bd2b28ed0682972c1275e59040c0589a7",
                kokoro_urls("dict/hmm_model.utf8"),
            )
            .file(
                "tts/kokoro/dict/user.dict.utf8",
                829_194,
                800 * 1024,
                "5faabcd0c52adf512de77fd7eee3d556da8c98b50f493b47c66a981b3a24959c",
                kokoro_urls("dict/user.dict.utf8"),
            )
            .file(
                "tts/kokoro/dict/idf.utf8",
                5_998_717,
                5 * 1024 * 1024,
                "dbd1e03d72b2263cc8d84a4304ed77677eed9e7deaf43a1a5133bbba9733b535",
                kokoro_urls("dict/idf.utf8"),
            )
            .file(
                "tts/kokoro/dict/stop_words.utf8",
                8_974,
                8 * 1024,
                "b788b8a939d2e2fe079abd579ea98f12f9fb84370bfd0dddd81bb9381f7ab42c",
                kokoro_urls("dict/stop_words.utf8"),
            )
            .file(
                "tts/kokoro/dict/pos_dict/char_state_tab.utf8",
                327_139,
                300 * 1024,
                "28b7be1dd6369766a51445af4d42e9a2ba4bf374c13be5bc1ca7721e27271dbb",
                kokoro_urls("dict/pos_dict/char_state_tab.utf8"),
            )
            .file(
                "tts/kokoro/dict/pos_dict/prob_emit.utf8",
                1_687_686,
                1 * 1024 * 1024,
                "c33c4cb7edf3b3a5947df7209b6e9f267eae1f21335d9e2bd2521ea07105457a",
                kokoro_urls("dict/pos_dict/prob_emit.utf8"),
            )
            .file(
                "tts/kokoro/dict/pos_dict/prob_start.utf8",
                4_347,
                4 * 1024,
                "13623ea0e9300bdb597cb2da28770b7b385d6c0098d66e516083fb01b6bd5d96",
                kokoro_urls("dict/pos_dict/prob_start.utf8"),
            )
            .file(
                "tts/kokoro/dict/pos_dict/prob_trans.utf8",
                124_159,
                120 * 1024,
                "f22363e2307408293d180c6f9f6b5cb75879d52f722f7764fa2d3d0ae2400236",
                kokoro_urls("dict/pos_dict/prob_trans.utf8"),
            )
            .build(),
        // ── 流式识别 ──────────────────────────────────────────────
        // 中英双语流式 Zipformer：边说边出字，给实时字幕用。
        // 编码器和连接器用官方量化版（int8，CPU 上快一倍多），解码器只有十几兆，用浮点版。
        PackBuilder::new("asr-zipformer", "流式中英识别 (Zipformer)", Asr, "2023-02")
            .description("中英双语流式语音识别，边说边出字，用于实时字幕")
            .license("Apache-2.0")
            .file(
                "asr/zipformer/encoder-epoch-99-avg-1.int8.onnx",
                181_895_032,
                170 * 1024 * 1024,
                "8fa764187a261844f859d7143ebaa563af5d10adfece4c18a8f414c88cba2a9b",
                zipformer_urls("encoder-epoch-99-avg-1.int8.onnx"),
            )
            .file(
                "asr/zipformer/decoder-epoch-99-avg-1.onnx",
                13_876_452,
                13 * 1024 * 1024,
                "2e3b5ec371f8899ee6acd829fd753ba45772df57a91bdf37cde3136354e7db7d",
                zipformer_urls("decoder-epoch-99-avg-1.onnx"),
            )
            .file(
                "asr/zipformer/joiner-epoch-99-avg-1.int8.onnx",
                3_228_404,
                3 * 1024 * 1024,
                "1ed689c5ed19dbaa725d9d191bb4822b5f4855a39e1ffd28cbc1f340d25b2ee0",
                zipformer_urls("joiner-epoch-99-avg-1.int8.onnx"),
            )
            .file(
                "asr/zipformer/tokens.txt",
                56_317,
                50 * 1024,
                "a8e0e4ec53810e433789b54a5c0134a7eaa2ffca595a6334d54c00da858841d3",
                zipformer_urls("tokens.txt"),
            )
            .build(),
        // ── 语音活动检测 ──────────────────────────────────────────
        // Silero VAD：给整段音频找语音起止点，转写时按它切句并生成时间戳。
        // 官方发布件在 GitHub（asr-models），ModelScope 上有哈希一致的转载。
        PackBuilder::new("vad-silero", "Silero VAD", Vad, "2023-09")
            .description("检测语音的起止点，用于给转写结果切句和加时间戳")
            .license("MIT")
            .file(
                "vad/silero_vad.onnx",
                643_854,
                600 * 1024,
                "9e2449e1087496d8d4caba907f23e0bd3f78d91fa552479bb9c23ac09cbb1fd6",
                vec![
                    modelscope("xnnehang/k2-fsa-silero-vad", "silero_vad.onnx"),
                    modelscope("liaowenbin/silero_vad", "silero_vad.onnx"),
                    "https://gh-proxy.com/https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/silero_vad.onnx".into(),
                    "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/silero_vad.onnx".into(),
                ],
            )
            .build(),
    ]
}

/// 流式 Zipformer 中英模型的下载地址：ModelScope 转载（与官方哈希一致）在前，
/// 官方 HuggingFace 仓库的镜像在后。
fn zipformer_urls(file: &str) -> Vec<String> {
    let mut urls = vec![modelscope(
        "pkufool/sherpa-onnx-streaming-zipformer-bilingual-zh-en-2023-02-20",
        file,
    )];
    urls.extend(hf_mirrors(
        "csukuangfj/sherpa-onnx-streaming-zipformer-bilingual-zh-en-2023-02-20",
        file,
    ));
    urls
}

/// Kokoro v1.1 多语模型的下载地址：ModelScope 转载（与官方哈希一致）在前，
/// 官方 HuggingFace 仓库的镜像在后。
fn kokoro_urls(file: &str) -> Vec<String> {
    let mut urls = vec![modelscope("Lorqa/kokoro-multi-lang-v1_1", file)];
    urls.extend(hf_mirrors("csukuangfj/kokoro-multi-lang-v1_1", file));
    urls
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::path::Path;

    #[test]
    fn ids_are_unique_and_files_are_safe() {
        let mut ids = HashSet::new();
        for p in catalog() {
            assert!(ids.insert(p.id), "模型包 id 重复: {}", p.id);
            assert!(!p.name.is_empty());
            assert!(!p.files.is_empty(), "{} 没有文件", p.id);
            let mut total = 0u64;
            let mut paths = HashSet::new();
            for f in &p.files {
                let path = Path::new(&f.path);
                assert!(
                    path.is_relative(),
                    "{} 的路径不是相对路径: {}",
                    p.id,
                    f.path
                );
                assert!(
                    !path
                        .components()
                        .any(|c| matches!(c, std::path::Component::ParentDir)),
                    "{} 的路径含 ..: {}",
                    p.id,
                    f.path
                );
                assert!(paths.insert(&f.path), "{} 的文件路径重复: {}", p.id, f.path);
                assert!(!f.urls.is_empty(), "{} 没有下载地址", f.path);
                assert!(f.min_bytes <= f.bytes, "{} 的最小体积大于总体积", f.path);
                if !f.sha256.is_empty() {
                    assert_eq!(f.sha256.len(), 64, "{} 的 SHA-256 长度不对", f.path);
                }
                if let Some(archive) = &f.archive {
                    assert!(f.path.ends_with(".zip"), "{} 不是 zip: {}", p.id, f.path);
                    assert!(!archive.members.is_empty(), "{} 没有声明解压成员", f.path);
                    assert!(Path::new(&archive.dir).is_relative(), "{}: {}", p.id, archive.dir);
                    for member in &archive.members {
                        let member_path = Path::new(member);
                        assert!(member_path.is_relative(), "{}: {member}", p.id);
                        assert!(
                            member_path.components().count() == 1,
                            "{} 的解压成员应在压缩包顶层: {member}",
                            p.id
                        );
                    }
                }
                total += f.bytes;
            }
            assert_eq!(total, p.total_bytes, "{} 的总体积与各文件之和不一致", p.id);
        }
    }

    #[test]
    fn mirrors_put_china_first_and_keep_official_last() {
        let urls = github_mirrors("https://github.com/a/b/raw/main/x.bin");
        assert!(urls.len() >= 3);
        assert!(urls[0].starts_with("https://gh-proxy.com/"));
        assert!(urls[1].starts_with("https://ghproxy.net/"));
        // 官方源永远排在最后兜底。
        assert_eq!(
            urls[urls.len() - 1],
            "https://github.com/a/b/raw/main/x.bin"
        );

        let urls = hf_mirrors("user/model", "onnx/model.onnx");
        assert_eq!(
            urls[0],
            "https://hf-mirror.com/user/model/resolve/main/onnx/model.onnx"
        );
        assert_eq!(
            urls[1],
            "https://huggingface.co/user/model/resolve/main/onnx/model.onnx"
        );

        assert_eq!(
            modelscope("user/model", "onnx/a.onnx"),
            "https://www.modelscope.cn/models/user/model/resolve/master/onnx/a.onnx"
        );
    }

    /// 每个模型文件至少要有一个下载地址，且都是 https。
    /// 新登记的模型包尽量再配一个镜像（某个源失效时自动换下一个）；
    /// PP-OCRv6 目前只有 ModelScope 一个已验证的源。
    #[test]
    fn every_file_has_an_https_url() {
        for p in catalog() {
            for f in &p.files {
                assert!(!f.urls.is_empty(), "{} 的 {} 没有下载地址", p.id, f.path);
                let distinct: HashSet<&String> = f.urls.iter().collect();
                assert_eq!(
                    distinct.len(),
                    f.urls.len(),
                    "{} 的 {} 有重复的下载地址",
                    p.id,
                    f.path
                );
                for url in &f.urls {
                    assert!(
                        url.starts_with("https://"),
                        "{} 的 {} 含非 https 地址: {url}",
                        p.id,
                        f.path
                    );
                }
            }
        }
    }
}
