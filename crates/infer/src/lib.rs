//! ONNX Runtime 的统一入口。
//!
//! workspace 里所有直接使用 `ort` 的代码都经由这里：
//!
//! - 全局只初始化一次运行时（[`init`]）；
//! - 同一份模型文件只加载一份会话，并按内存预算自动卸载最久没用的（[`SessionCache`]）；
//! - 提供张量读写与图像预处理的小工具。
//!
//! 默认用 CPU；GPU（Windows 上的 DirectML）没有在界面上开放，只能用环境变量 `MIAOCR_DEVICE=gpu`
//! 打开做实验，见 [`apply_env_device`]。

mod cache;
mod image;
mod tensor;

use std::panic::AssertUnwindSafe;

pub use cache::{
    apply_env_device, default_threads, device, probe_gpu, set_device, threads, Device, LoadedModel,
    ModelInfo, SessionCache,
};
pub(crate) use cache::run_error;
pub use image::{
    chw_f32_to_rgb, gray_to_f32, resize_bgr, resize_gray, resize_rgb, rgb_to_chw_f32,
    rgb_to_chw_normalized, rgb_to_chw_pm1, IMAGENET_MEAN, IMAGENET_STD,
};
pub use tensor::{
    argmax, dot, extract_f32, extract_i64, extract_u8, input_name, input_shape, l2_normalize,
    output_count, output_name, run, run_f32, run_f32_multi, run_multi, run_named, sigmoid,
    softmax_in_place, tensor_f32, tensor_i64, tensor_u8, Input, Shape,
};

/// 初始化 ONNX Runtime。应用启动时调用一次，重复调用无害。
pub fn init(threads: usize) {
    cache::init(threads)
}

/// 把可能的 panic 转成错误。模型前后处理里有大量下标运算，包一层，
/// 免得一次越界把整个界面进程带走。
pub fn guarded<T>(f: impl FnOnce() -> T) -> anyhow::Result<T> {
    match std::panic::catch_unwind(AssertUnwindSafe(f)) {
        Ok(value) => Ok(value),
        Err(payload) => Err(anyhow::anyhow!(
            "模型推理发生内部错误: {}",
            panic_text(payload.as_ref())
        )),
    }
}

/// 取出 panic 载荷里的文字，给各处 `catch_unwind` 拼错误信息用。
pub fn panic_text(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "未知错误".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guarded_turns_panic_into_error() {
        let ok = guarded(|| 42).unwrap();
        assert_eq!(ok, 42);
        let err = guarded(|| -> i32 { panic!("下标越界") }).unwrap_err();
        assert!(err.to_string().contains("下标越界"), "{err}");
    }
}
