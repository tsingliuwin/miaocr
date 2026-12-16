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

/// GPU（DirectML）和 CPU 跑同一个模型的对比。设置 `MIAOCR_TEST_MODELS=1`、`MIAOCR_TEST_GPU=1`
/// 和测试图片后才运行，打印两者的耗时和结果的平均差异。
/// 它会切换全局的推理设备，必须单独跑：`cargo test -p vision gpu_ -- --test-threads=1 --nocapture`。
#[cfg(test)]
mod gpu_tests {
    use super::matting::{remove_background, MattingModel};
    use super::superres::{upscale, SuperresModel};
    use crate::models::test_support;

    fn enabled() -> bool {
        test_support::enabled() && std::env::var_os("MIAOCR_TEST_GPU").is_some()
    }

    /// 逐像素比较 RGBA，返回平均每个像素差了多少（0 到 255）。
    fn mean_abs_diff(a: &image::RgbaImage, b: &image::RgbaImage) -> f64 {
        assert_eq!(a.dimensions(), b.dimensions());
        let total: u64 = a
            .pixels()
            .zip(b.pixels())
            .map(|(p, q)| p.0.iter().zip(q.0.iter()).map(|(x, y)| (*x as i64 - *y as i64).unsigned_abs()).sum::<u64>())
            .sum();
        total as f64 / (a.width() as f64 * b.height() as f64 * 4.)
    }

    fn report(name: &str, cpu: std::time::Duration, gpu: std::time::Duration, diff: f64) {
        let speedup = cpu.as_secs_f64() / gpu.as_secs_f64().max(1e-9);
        println!(
            "{name}: CPU {cpu:?}，GPU {gpu:?}（{}），平均每像素差 {diff:.3}",
            if speedup >= 1.0 { format!("快 {:.2} 倍", speedup) } else { format!("慢 {:.2} 倍", 1.0 / speedup) }
        );
    }

    #[test]
    fn gpu_matting_matches_cpu() {
        if !enabled() {
            return;
        }
        test_support::init_runtime();
        let img = test_support::test_image();
        // 记下原来的设备，测完改回去
        let previous = infer::device();
        infer::set_device(infer::Device::Cpu);
        let started = std::time::Instant::now();
        let cpu = remove_background(&img, MattingModel::Isnet, &|_, _| {}, &|| false).unwrap();
        let cpu_time = started.elapsed();
        match infer::probe_gpu() {
            Ok(elapsed) => println!("gpu probe: {elapsed:?}"),
            Err(e) => {
                println!("GPU 不可用：{e:#}");
                infer::set_device(previous);
                return;
            }
        }
        infer::set_device(infer::Device::Gpu);
        let started = std::time::Instant::now();
        let gpu = remove_background(&img, MattingModel::Isnet, &|_, _| {}, &|| false);
        infer::set_device(previous);
        // 跑不起来是一个结论，不是测试失败：如实报告
        let Ok(gpu) = gpu else {
            println!("matting isnet: GPU 跑不了：{:#}", gpu.unwrap_err());
            return;
        };
        let gpu_time = started.elapsed();
        let diff = mean_abs_diff(&cpu, &gpu);
        report("matting isnet", cpu_time, gpu_time, diff);
        let out = test_support::out_dir();
        gpu.save(out.join("matting-isnet-gpu.png")).unwrap();
        assert!(diff < 4.0, "GPU 和 CPU 的去背景结果差得太多：{diff}");
    }

    #[test]
    fn gpu_superres_matches_cpu() {
        if !enabled() {
            return;
        }
        test_support::init_runtime();
        let img = test_support::test_image();
        let crop = img
            .resize(1000, 1000, image::imageops::FilterType::Triangle)
            .crop_imm(20, 30, 400, 340);
        // 记下原来的设备，测完改回去
        let previous = infer::device();
        infer::set_device(infer::Device::Cpu);
        let started = std::time::Instant::now();
        let cpu = upscale(&crop, SuperresModel::GeneralX4, &|_, _| {}, &|| false).unwrap();
        let cpu_time = started.elapsed();
        if let Err(e) = infer::probe_gpu() {
            println!("GPU 不可用：{e:#}");
            infer::set_device(previous);
            return;
        }
        infer::set_device(infer::Device::Gpu);
        let started = std::time::Instant::now();
        let gpu = upscale(&crop, SuperresModel::GeneralX4, &|_, _| {}, &|| false);
        infer::set_device(previous);
        let Ok(gpu) = gpu else {
            println!("superres x4: GPU 跑不了：{:#}", gpu.unwrap_err());
            return;
        };
        let gpu_time = started.elapsed();
        let diff = mean_abs_diff(&cpu.to_rgba8(), &gpu.to_rgba8());
        report("superres x4", cpu_time, gpu_time, diff);
        let out = test_support::out_dir();
        gpu.save(out.join("superres-gpu.png")).unwrap();
        assert!(diff < 4.0, "GPU 和 CPU 的超分结果差得太多：{diff}");
    }
}
