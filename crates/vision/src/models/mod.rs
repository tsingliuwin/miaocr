//! 跑在 ONNX Runtime 上的视觉小模型：去背景、超分、打标……
//!
//! 每个文件对应一类能力，只依赖 `infer`（会话缓存）和 `modelhub`（模型文件位置）。
//! 这一层不认识 `apps` 的进度与取消类型，统一用闭包表示，由应用层适配。

pub mod clip;
pub mod formula;
pub mod matting;
pub mod superres;
pub mod table;
pub mod tagging;

/// 进度回调：`(0.0..=1.0, 说明)`。
pub type ProgressFn<'a> = &'a (dyn Fn(f32, &str) + Sync);
/// 取消检查，返回 `true` 表示调用方要求停手。
pub type CancelFn<'a> = &'a (dyn Fn() -> bool + Sync);

/// 用户取消时返回的错误，应用层据此把它归为「已取消」而不是失败。
#[derive(Debug)]
pub struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("已取消")
    }
}

impl std::error::Error for Cancelled {}

/// 取消信号已置位时返回取消错误。
pub(crate) fn check_cancel(cancel: CancelFn<'_>) -> anyhow::Result<()> {
    if cancel() {
        Err(anyhow::Error::new(Cancelled))
    } else {
        Ok(())
    }
}

/// 清单里登记的模型文件的完整路径。
pub(crate) fn pack_file(rel: &str) -> std::path::PathBuf {
    modelhub::file_path(rel)
}

#[cfg(test)]
pub(crate) mod test_support {
    //! 需要真实模型的测试共用的开关与环境。

    use std::path::PathBuf;

    /// 设置了 `MIAOCR_TEST_MODELS` 才跑需要真实模型的测试；未设置时直接跳过。
    pub(crate) fn enabled() -> bool {
        std::env::var_os("MIAOCR_TEST_MODELS").is_some()
    }

    /// 初始化推理运行时（线程数取默认值），并把数据目录指到模型目录所在的 `~/.miaocr`，
    /// 这样测试里用到的文字识别与应用里一样，读的是同一套本地模型。
    pub(crate) fn init_runtime() {
        infer::init(infer::default_threads());
        let data_dir = modelhub::models_dir()
            .parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_default();
        crate::init(
            data_dir,
            std::sync::Arc::new(|_| {}),
            std::sync::Arc::new(|| {}),
        );
    }

    /// `MIAOCR_TEST_IMAGE` 指定的测试图片。
    pub(crate) fn test_image() -> image::DynamicImage {
        let path = std::env::var_os("MIAOCR_TEST_IMAGE").expect("需要 MIAOCR_TEST_IMAGE");
        image::open(&path).expect("测试图片应能解码")
    }

    /// `MIAOCR_TEST_OUT` 指定的输出目录。
    pub(crate) fn out_dir() -> PathBuf {
        let dir = PathBuf::from(std::env::var_os("MIAOCR_TEST_OUT").expect("需要 MIAOCR_TEST_OUT"));
        std::fs::create_dir_all(&dir).expect("应能创建输出目录");
        dir
    }
}
