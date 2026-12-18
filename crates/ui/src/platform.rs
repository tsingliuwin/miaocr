//! 平台相关的小工具：磁盘剩余空间、显示器信息。

/// 一块屏幕区域（物理像素；`None` 表示主显示器）所在的显示器：
/// 可用区域（物理像素，不含任务栏）和缩放（96 DPI 为 1.0）。取不到时返回 `None`。
#[cfg(target_os = "windows")]
pub fn monitor_of(region: Option<(i32, i32, u32, u32)>) -> Option<((i32, i32, i32, i32), f32)> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
        MONITOR_DEFAULTTOPRIMARY,
    };
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};

    let (center, flags) = match region {
        Some((x, y, w, h)) => (
            POINT {
                x: x + w as i32 / 2,
                y: y + h as i32 / 2,
            },
            MONITOR_DEFAULTTONEAREST,
        ),
        None => (POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY),
    };
    unsafe {
        let monitor = MonitorFromPoint(center, flags);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return None;
        }
        let (mut dpi_x, mut dpi_y) = (0u32, 0u32);
        GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).ok()?;
        let work = info.rcWork;
        Some((
            (work.left, work.top, work.right, work.bottom),
            dpi_x as f32 / 96.0,
        ))
    }
}

#[cfg(not(target_os = "windows"))]
pub fn monitor_of(_region: Option<(i32, i32, u32, u32)>) -> Option<((i32, i32, i32, i32), f32)> {
    None
}

/// 某块屏幕区域（物理像素）所在显示器的完整范围 `(x, y, w, h)`，含任务栏——「截整个屏幕」用。
/// [`monitor_of`] 给的是不含任务栏的可用区域。取不到时返回 `None`。
#[cfg(target_os = "windows")]
pub fn monitor_bounds(region: (i32, i32, u32, u32)) -> Option<(i32, i32, u32, u32)> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };

    let (x, y, w, h) = region;
    let center = POINT {
        x: x + w as i32 / 2,
        y: y + h as i32 / 2,
    };
    unsafe {
        let monitor = MonitorFromPoint(center, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return None;
        }
        let full = info.rcMonitor;
        Some((
            full.left,
            full.top,
            (full.right - full.left).max(1) as u32,
            (full.bottom - full.top).max(1) as u32,
        ))
    }
}

#[cfg(not(target_os = "windows"))]
pub fn monitor_bounds(_region: (i32, i32, u32, u32)) -> Option<(i32, i32, u32, u32)> {
    None
}

/// 路径所在磁盘的可用字节数。取不到时返回 `None`。
#[cfg(target_os = "windows")]
pub fn disk_free_bytes(path: &std::path::Path) -> Option<u64> {
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let dir = if path.is_dir() {
        path.to_path_buf()
    } else {
        path.parent().map(std::path::Path::to_path_buf)?
    };
    let mut wide: Vec<u16> = dir.to_string_lossy().encode_utf16().collect();
    wide.push(0);
    let mut free: u64 = 0;
    unsafe {
        GetDiskFreeSpaceExW(
            windows::core::PCWSTR(wide.as_ptr()),
            Some(std::ptr::addr_of_mut!(free)),
            None,
            None,
        )
        .ok()?;
    }
    Some(free)
}

#[cfg(not(target_os = "windows"))]
pub fn disk_free_bytes(_path: &std::path::Path) -> Option<u64> {
    None
}
