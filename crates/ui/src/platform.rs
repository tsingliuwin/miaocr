//! 平台相关的小工具：磁盘剩余空间。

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
