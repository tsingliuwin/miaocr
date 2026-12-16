//! Windows 窗口辅助：置顶、藏起来 / 显示回来。
//!
//! `Window` 实现了 raw-window-handle 的 `HasWindowHandle`，可以直接拿到真实 HWND，
//! 不需要按窗口标题 `FindWindowW` 去猜（标题一变就失效，且可能命中别的进程同名窗口）。

/// 当前窗口的原生句柄。
#[cfg(target_os = "windows")]
fn hwnd_of(window: &gpui_kit::Window) -> Option<windows::Win32::Foundation::HWND> {
    use raw_window_handle::RawWindowHandle;
    use windows::Win32::Foundation::HWND;

    // 注意：`Window` 自己也有一个 `window_handle()`（返回 GPUI 的 AnyWindowHandle），
    // 因此这里必须用 UFCS 明确调用 raw-window-handle 的 trait 方法。
    let handle = raw_window_handle::HasWindowHandle::window_handle(window).ok()?;
    let RawWindowHandle::Win32(raw) = handle.as_raw() else {
        return None;
    };
    // raw-window-handle 0.6 的 hwnd 是非零 isize
    Some(HWND(raw.hwnd.get() as *mut std::ffi::c_void))
}

/// 切换当前窗口的置顶状态，返回是否成功。
#[cfg(target_os = "windows")]
pub fn apply_topmost(window: &gpui_kit::Window, on: bool) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        SetWindowPos, HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    };

    let Some(hwnd) = hwnd_of(window) else {
        return false;
    };
    let after = if on { HWND_TOPMOST } else { HWND_NOTOPMOST };
    unsafe {
        SetWindowPos(
            hwnd,
            after,
            0,
            0,
            0,
            0,
            SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
        )
        .is_ok()
    }
}

/// 把窗口藏起来：屏幕上和任务栏上都不见了，程序继续在后台运行（缩到托盘）。
///
/// gpui 只提供了最小化，而最小化的窗口在任务栏上还占着一个位置——那不是「缩到托盘」。
/// 之后用 [`unhide`] 显示回来（`AppShell::reveal` 会接着把窗口激活到前台）。
#[cfg(target_os = "windows")]
pub fn hide(window: &gpui_kit::Window) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE};

    let Some(hwnd) = hwnd_of(window) else {
        window.minimize_window();
        return false;
    };
    // 返回值是「藏之前是不是显示着的」
    unsafe { ShowWindow(hwnd, SW_HIDE).as_bool() }
}

/// 窗口现在是藏起来的吗（[`hide`] 之后、[`unhide`] 之前）。
#[cfg(target_os = "windows")]
pub fn is_hidden(window: &gpui_kit::Window) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::IsWindowVisible;

    hwnd_of(window).is_none_or(|hwnd| !unsafe { IsWindowVisible(hwnd).as_bool() })
}

/// 非 Windows 平台：窗口不会被藏起来。
#[cfg(not(target_os = "windows"))]
pub fn is_hidden(_window: &gpui_kit::Window) -> bool {
    false
}

/// 让 DWM 暂时不把这个窗口合成到屏幕上（cloak）：窗口在系统眼里是显示着的，照常绘制、
/// 照常能激活，只是用户看不见。返回有没有设置成功。
///
/// 用来「显示窗口时不先闪一帧旧画面」。藏着的窗口最后一次提交的那一帧会一直留在交换链里，
/// [`unhide`] 的一瞬间 DWM 先把它合成出来（比如关闭按钮还是藏之前悬停时的红色），新的一帧
/// 要等下一次垂直同步才补上，看着就是闪一下。gpui 的 `present` 是私有的，藏着的窗口也没法
/// 提前画（gpui 的帧循环不驱动不可见的窗口），所以反过来：先 cloak、再显示，让窗口在看不见的
/// 状态下把新的一帧画完提交，然后再撤掉 cloak。屏幕上出现的第一帧就是新的。
#[cfg(target_os = "windows")]
pub fn cloak(window: &gpui_kit::Window, on: bool) -> bool {
    use std::mem::size_of;

    use windows::Win32::Foundation::BOOL;
    use windows::Win32::Graphics::Dwm::{DWMWA_CLOAK, DwmSetWindowAttribute};

    let Some(hwnd) = hwnd_of(window) else {
        return false;
    };
    let value = BOOL::from(on);
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_CLOAK,
            std::ptr::from_ref(&value).cast(),
            size_of::<BOOL>() as u32,
        )
        .is_ok()
    }
}

/// 非 Windows 平台不支持，调用方据此走直接显示的老路。
#[cfg(not(target_os = "windows"))]
pub fn cloak(_window: &gpui_kit::Window, _on: bool) -> bool {
    false
}

/// 把藏起来的窗口显示回屏幕，不抢前台焦点（要抢焦点接着调 `window.activate_window()`）。
/// 窗口本来就显示着的话什么都不做。返回这次有没有把它显示出来。
#[cfg(target_os = "windows")]
pub fn unhide(window: &gpui_kit::Window) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{IsWindowVisible, ShowWindow, SW_SHOW};

    let Some(hwnd) = hwnd_of(window) else {
        return false;
    };
    unsafe {
        if IsWindowVisible(hwnd).as_bool() {
            return false;
        }
        // ShowWindow 的返回值是「显示之前是不是可见的」，不是「这次显示出来了」，所以自己再查一次
        let _ = ShowWindow(hwnd, SW_SHOW);
        IsWindowVisible(hwnd).as_bool()
    }
}

/// 窗口从藏起来到显示回来，中间收不到任何鼠标事件：gpui 给每个元素缓存的「鼠标是否悬停」
/// 只在鼠标移动事件里更新，会一直停在藏起来之前的状态（比如点关闭按钮藏窗口时，鼠标正停在
/// 按钮上）。显示回来后的第一帧，布局按旧缓存画（关闭按钮用悬停色，近白），绘制却按实时的
/// 命中测试画（没有悬停背景），近白的 X 落在近白的标题栏上，看不见，直到鼠标动一下。
/// 所以显示回来之前按鼠标现在的真实位置补派发一次鼠标移动，让这些缓存和实际画面重新对上
/// （配合 [`cloak`]：补完、重画完再把窗口露出来）。
#[cfg(target_os = "windows")]
pub fn refresh_hover(window: &mut gpui_kit::Window, cx: &mut gpui_kit::App) {
    use gpui_kit::{MouseMoveEvent, PlatformInput, point, px};
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::ScreenToClient;
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

    let Some(hwnd) = hwnd_of(window) else {
        return;
    };
    let mut cursor = POINT::default();
    // GetCursorPos 给的是物理像素，gpui 要逻辑像素
    let position = unsafe {
        if GetCursorPos(&mut cursor).is_err() {
            return;
        }
        let _ = ScreenToClient(hwnd, &mut cursor);
        point(px(cursor.x as f32), px(cursor.y as f32))
    };
    let scale = window.scale_factor();
    window.dispatch_event(
        PlatformInput::MouseMove(MouseMoveEvent {
            position: position.map(|axis| axis / scale),
            modifiers: window.modifiers(),
            pressed_button: None,
        }),
        cx,
    );
}

/// 非 Windows 平台没有藏窗口这一说，不需要补鼠标事件。
#[cfg(not(target_os = "windows"))]
pub fn refresh_hover(_window: &mut gpui_kit::Window, _cx: &mut gpui_kit::App) {}

/// 非 Windows 平台：退化成最小化。
#[cfg(not(target_os = "windows"))]
pub fn hide(window: &gpui_kit::Window) -> bool {
    window.minimize_window();
    false
}

#[cfg(not(target_os = "windows"))]
pub fn unhide(_window: &gpui_kit::Window) -> bool {
    false
}

/// 非 Windows 平台暂不支持置顶。
#[cfg(not(target_os = "windows"))]
pub fn apply_topmost(_window: &gpui_kit::Window, _on: bool) -> bool {
    false
}
