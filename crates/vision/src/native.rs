//! 原生 OCR 引擎：macOS Vision（原生）。云端引擎已经删掉（项目主打本地模型）。

#[cfg(target_os = "macos")]
use anyhow::Result;
#[cfg(target_os = "macos")]
use crate::{data_dir, log};

#[cfg(target_os = "macos")]
fn ensure_macocr_binary() -> Result<std::path::PathBuf> {
    let bin_path = data_dir().join("macocr_bin_v2");
    if bin_path.exists() {
        return Ok(bin_path);
    }

    let swift_code = include_str!("mac_ocr.swift");
    let swift_path = data_dir().join("mac_ocr.swift");
    std::fs::write(&swift_path, swift_code)?;

    log("[SWIFT] 正在首次编译 macOS Vision OCR 辅助程序...");
    let status = std::process::Command::new("swiftc")
        .arg("-O")
        .arg(swift_path.to_str().unwrap())
        .arg("-o")
        .arg(bin_path.to_str().unwrap())
        .status();

    let _ = std::fs::remove_file(swift_path);

    match status {
        Ok(s) if s.success() => {
            log("[SWIFT] 辅助程序编译成功");
            Ok(bin_path)
        }
        Ok(s) => Err(anyhow::anyhow!("Swift 编译器退出异常: {}", s)),
        Err(e) => Err(anyhow::anyhow!("启动 Swift 编译器失败: {}", e)),
    }
}

#[cfg(target_os = "macos")]
pub fn ocr_mac_native(bgra: &[u8], width: u32, height: u32) -> Result<String> {
    let bin_path = ensure_macocr_binary()?;

    use std::io::Write;
    let mut child = std::process::Command::new(bin_path)
        .arg(width.to_string())
        .arg(height.to_string())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;

    {
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow::anyhow!("无法打开子进程 stdin"))?;
        stdin.write_all(bgra)?;
        stdin.flush()?;
    }

    let output = child.wait_with_output()?;
    if output.status.success() {
        let text = String::from_utf8_lossy(&output.stdout).to_string();
        Ok(text)
    } else {
        let err = String::from_utf8_lossy(&output.stderr).to_string();
        let out = String::from_utf8_lossy(&output.stdout).to_string();
        let combined = if err.is_empty() {
            out
        } else if out.is_empty() {
            err
        } else {
            format!("{}\n{}", err, out)
        };
        Err(anyhow::anyhow!(
            "Vision OCR 运行出错: {}",
            combined.trim()
        ))
    }
}