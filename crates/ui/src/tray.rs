//! 托盘图标和全局快捷键（Windows）。
//!
//! 两者都要一个消息循环，跑在独立线程上，不碰界面线程。和界面之间用「共享状态 + 轮询」
//! 通信：这边的动作写进一个全局队列，`AppShell` 每次轮询取走处理。
//!
//! 线程里是一个看不见的普通窗口（不是 message-only 窗口）：托盘回调、快捷键消息都发到它
//! 上面，右键菜单弹出前还要把它设成前台窗口，message-only 窗口做不到这一点。
//! 其它平台暂时没有托盘，这里的接口都是空操作。

use std::collections::VecDeque;
use std::sync::{LazyLock, Mutex};

/// 托盘菜单 / 快捷键触发的动作，界面线程轮询取走。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayAction {
    /// 显示并激活主窗口。
    Show,
    /// 截图识别：框选一块屏幕，识别后在选区旁弹出结果。
    Snip,
    /// 退出程序。
    Quit,
    /// 快捷键注册失败（多半是被别的程序占了）。
    HotkeyError(String),
}

static ACTIONS: LazyLock<Mutex<VecDeque<TrayAction>>> =
    LazyLock::new(|| Mutex::new(VecDeque::new()));

fn push(action: TrayAction) {
    ACTIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back(action);
}

/// 取走攒下的动作。
pub fn take_actions() -> Vec<TrayAction> {
    ACTIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .drain(..)
        .collect()
}

/// 设置页里可选的快捷键：`off` 表示不启用。
pub const HOTKEY_OPTIONS: &[(&str, &str)] = &[
    ("off", "不启用"),
    ("Ctrl+Shift+Q", "Ctrl + Shift + Q"),
    ("Alt+Q", "Alt + Q"),
    ("Ctrl+Alt+Q", "Ctrl + Alt + Q"),
    ("Ctrl+Alt+P", "Ctrl + Alt + P"),
    ("F1", "F1"),
    ("F2", "F2"),
];

/// 默认的截图识别快捷键。常用的截图组合（QQ 的 Ctrl+Alt+A、微信的 Alt+A、
/// Snipaste 的 F1）都避开；被占了界面上会提示，换一个就是。
pub const DEFAULT_HOTKEY: &str = "Ctrl+Shift+Q";

/// 快捷键的主键。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Char(char),
    F(u8),
    Space,
}

/// 解析后的快捷键：三个修饰键加一个主键。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hotkey {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub key: Key,
}

impl std::fmt::Display for Hotkey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.ctrl {
            f.write_str("Ctrl+")?;
        }
        if self.alt {
            f.write_str("Alt+")?;
        }
        if self.shift {
            f.write_str("Shift+")?;
        }
        match self.key {
            Key::Char(c) => write!(f, "{c}"),
            Key::F(number) => write!(f, "F{number}"),
            Key::Space => f.write_str("Space"),
        }
    }
}

/// 把 `Ctrl+Alt+Q` 这样的写法解析成快捷键。`off` 和空串表示不启用（返回 `None`）。
/// 写法不认识时也返回 `None`，调用方要回落到默认值。
pub fn parse_hotkey(text: &str) -> Option<Hotkey> {
    let text = text.trim();
    if text.is_empty() || text.eq_ignore_ascii_case("off") {
        return None;
    }
    let mut hotkey = Hotkey { ctrl: false, alt: false, shift: false, key: Key::Space };
    let mut has_key = false;
    for part in text.split('+').map(str::trim) {
        match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => hotkey.ctrl = true,
            "alt" => hotkey.alt = true,
            "shift" => hotkey.shift = true,
            "space" => {
                hotkey.key = Key::Space;
                has_key = true;
            }
            _ => {
                let upper = part.to_ascii_uppercase();
                // F1 到 F24；单独一个 F 当成字母
                let function = upper
                    .strip_prefix('F')
                    .and_then(|rest| rest.parse::<u8>().ok())
                    .filter(|number| (1..=24).contains(number));
                // 单个字母或数字
                let mut chars = upper.chars();
                let single = match (chars.next(), chars.next()) {
                    (Some(c), None) if c.is_ascii_alphanumeric() => Some(c),
                    _ => None,
                };
                hotkey.key = match function {
                    Some(number) => Key::F(number),
                    None => Key::Char(single?),
                };
                has_key = true;
            }
        }
    }
    has_key.then_some(hotkey)
}

#[cfg(target_os = "windows")]
mod imp {
    use super::{push, Hotkey, Key, TrayAction};
    use std::sync::atomic::{AtomicIsize, Ordering};
    use std::sync::Mutex;

    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
        MOD_SHIFT,
    };
    use windows::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIIF_INFO,
        NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NIN_BALLOONUSERCLICK, NIN_SELECT,
        NOTIFYICON_VERSION_4, NOTIFYICONDATAW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
        DispatchMessageW, GetCursorPos, GetMessageW, LoadCursorW, LoadIconW, PostMessageW,
        PostQuitMessage, RegisterClassExW, SetForegroundWindow, TrackPopupMenu, TranslateMessage,
        HICON, IDC_ARROW, IDI_APPLICATION, MF_SEPARATOR, MF_STRING, MSG, TPM_LEFTALIGN, TPM_NONOTIFY,
        TPM_RETURNCMD, TPM_RIGHTBUTTON, TPM_TOPALIGN, WINDOW_EX_STYLE, WM_APP, WM_CONTEXTMENU,
        WM_DESTROY, WM_HOTKEY, WM_LBUTTONUP, WM_NULL, WNDCLASSEXW, WS_OVERLAPPED,
    };

    /// 用键盘选中托盘图标（`NIN_SELECT` 加一，`windows` crate 没给出这个名字）。
    const NIN_KEYSELECT: u32 = NIN_SELECT + 1;

    /// 托盘回调发给窗口的消息。
    const WM_TRAY: u32 = WM_APP + 1;
    /// 让线程重新读快捷键设置。
    const WM_HOTKEY_CHANGED: u32 = WM_APP + 2;
    /// 让线程退出。
    const WM_TRAY_EXIT: u32 = WM_APP + 3;
    /// 调试：等同于点了菜单里的「退出」（`.tmp` 下的验证脚本用）。
    const WM_TRAY_QUIT: u32 = WM_APP + 4;
    const ICON_ID: u32 = 1;
    const HOTKEY_ID: i32 = 1;

    const CMD_SHOW: usize = 1;
    const CMD_SNIP: usize = 2;
    const CMD_QUIT: usize = 3;

    /// 线程窗口的句柄，0 表示线程没起来。
    static HWND_SLOT: AtomicIsize = AtomicIsize::new(0);
    /// 界面写、线程读：想要的快捷键（外层 `None` 表示还没人设置过）。
    static WANT_HOTKEY: Mutex<Option<Option<Hotkey>>> = Mutex::new(None);

    /// 把快捷键转成 `RegisterHotKey` 要的修饰键和虚拟键码。
    fn hotkey_bits(hotkey: &Hotkey) -> (HOT_KEY_MODIFIERS, u32) {
        let mut modifiers = HOT_KEY_MODIFIERS(0);
        if hotkey.ctrl {
            modifiers |= MOD_CONTROL;
        }
        if hotkey.alt {
            modifiers |= MOD_ALT;
        }
        if hotkey.shift {
            modifiers |= MOD_SHIFT;
        }
        // 按住不放也只触发一次
        modifiers |= MOD_NOREPEAT;
        let vk = match hotkey.key {
            Key::Char(c) => c as u32,
            Key::F(number) => 0x70 + u32::from(number) - 1,
            Key::Space => 0x20,
        };
        (modifiers, vk)
    }

    unsafe fn apply_hotkey(hwnd: HWND, hotkey: Option<Hotkey>) {
        let _ = UnregisterHotKey(hwnd, HOTKEY_ID);
        let Some(hotkey) = hotkey else {
            return;
        };
        let (modifiers, vk) = hotkey_bits(&hotkey);
        if let Err(e) = RegisterHotKey(hwnd, HOTKEY_ID, modifiers, vk) {
            crate::logging::tlog(&format!("tray: 注册 {hotkey} 失败：{e}"));
            push(TrayAction::HotkeyError(format!(
                "快捷键 {hotkey} 被别的程序占用了，换一个试试（{e}）"
            )));
        } else {
            crate::logging::tlog(&format!("tray: 快捷键 {hotkey} 已注册"));
        }
    }

    fn wide(text: &str, buffer: &mut [u16]) {
        // 留最后一个位置给结尾的 0
        let limit = buffer.len() - 1;
        for (slot, unit) in buffer.iter_mut().zip(text.encode_utf16().take(limit)) {
            *slot = unit;
        }
    }

    /// 可执行文件里的图标（资源编号 1），没有就用系统默认的。
    unsafe fn app_icon(hinstance: HINSTANCE) -> HICON {
        LoadIconW(hinstance, PCWSTR(1usize as *const u16))
            .or_else(|_| LoadIconW(HINSTANCE::default(), IDI_APPLICATION))
            .unwrap_or_default()
    }

    unsafe fn tray_data(hwnd: HWND, icon: HICON) -> NOTIFYICONDATAW {
        let mut data = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: ICON_ID,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP,
            uCallbackMessage: WM_TRAY,
            hIcon: icon,
            ..Default::default()
        };
        wide("喵Agent", &mut data.szTip);
        data
    }

    /// 气泡提示（第一次缩到托盘时告诉用户程序还在）。
    unsafe fn balloon(hwnd: HWND, icon: HICON, text: &str) {
        let mut data = tray_data(hwnd, icon);
        data.uFlags = NIF_INFO;
        wide(text, &mut data.szInfo);
        wide("喵Agent", &mut data.szInfoTitle);
        data.dwInfoFlags = NIIF_INFO;
        let sent = Shell_NotifyIconW(NIM_MODIFY, &data).as_bool();
        crate::logging::tlog(if sent { "tray: 气泡提示已发出" } else { "tray: 气泡提示发送失败" });
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_TRAY => {
                // 新版协议：低 16 位是事件，高 16 位是图标编号
                let event = (lparam.0 as u32) & 0xFFFF;
                if ((lparam.0 as u32) >> 16) & 0xFFFF != ICON_ID {
                    return LRESULT(0);
                }
                let clicked = event == WM_LBUTTONUP
                    || event == NIN_SELECT
                    || event == NIN_KEYSELECT
                    || event == NIN_BALLOONUSERCLICK;
                if clicked {
                    push(TrayAction::Show);
                } else if event == WM_CONTEXTMENU {
                    show_menu(hwnd);
                }
                LRESULT(0)
            }
            WM_HOTKEY => {
                if wparam.0 as i32 == HOTKEY_ID {
                    push(TrayAction::Snip);
                }
                LRESULT(0)
            }
            WM_HOTKEY_CHANGED => {
                let wanted = WANT_HOTKEY.lock().unwrap_or_else(|e| e.into_inner()).unwrap_or(None);
                apply_hotkey(hwnd, wanted);
                LRESULT(0)
            }
            WM_TRAY_EXIT => {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_TRAY_QUIT => {
                push(TrayAction::Quit);
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    unsafe fn show_menu(hwnd: HWND) {
        let Ok(menu) = CreatePopupMenu() else {
            return;
        };
        let _ = AppendMenuW(menu, MF_STRING, CMD_SHOW, w!("显示主窗口"));
        let _ = AppendMenuW(menu, MF_STRING, CMD_SNIP, w!("截图识别"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, CMD_QUIT, w!("退出"));
        let mut cursor = POINT::default();
        let _ = GetCursorPos(&mut cursor);
        // 菜单点外面能自动收起，靠的是这一步
        let _ = SetForegroundWindow(hwnd);
        let picked = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON | TPM_LEFTALIGN | TPM_TOPALIGN,
            cursor.x,
            cursor.y,
            0,
            hwnd,
            None,
        )
        .0 as usize;
        let _ = DestroyMenu(menu);
        let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
        match picked {
            CMD_SHOW => push(TrayAction::Show),
            CMD_SNIP => push(TrayAction::Snip),
            CMD_QUIT => push(TrayAction::Quit),
            _ => {}
        }
    }

    unsafe fn run() {
        let hinstance = GetModuleHandleW(None)
            .map(|module| HINSTANCE(module.0))
            .unwrap_or_default();
        let icon = app_icon(hinstance);
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinstance,
            hIcon: icon,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: w!("MiaAgentTrayWindow"),
            ..Default::default()
        };
        if RegisterClassExW(&class) == 0 {
            crate::logging::tlog("tray: 注册窗口类失败");
            return;
        }
        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("MiaAgentTrayWindow"),
            w!(""),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            hinstance,
            None,
        ) {
            Ok(hwnd) => hwnd,
            Err(e) => {
                crate::logging::tlog(&format!("tray: 建托盘窗口失败：{e}"));
                return;
            }
        };
        HWND_SLOT.store(hwnd.0 as isize, Ordering::SeqCst);
        let data = tray_data(hwnd, icon);
        if !Shell_NotifyIconW(NIM_ADD, &data).as_bool() {
            crate::logging::tlog("tray: Shell_NotifyIconW 失败");
        }
        let mut versioned = data;
        versioned.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        let _ = Shell_NotifyIconW(NIM_SETVERSION, &versioned);
        let wanted = WANT_HOTKEY.lock().unwrap_or_else(|e| e.into_inner()).unwrap_or(None);
        apply_hotkey(hwnd, wanted);
        crate::logging::tlog(&format!(
            "tray: 托盘图标已创建，快捷键 {}",
            wanted.map(|hotkey| hotkey.to_string()).unwrap_or_else(|| "未启用".into())
        ));

        let mut message = MSG::default();
        while GetMessageW(&mut message, hwnd, 0, 0).as_bool() {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
        let _ = UnregisterHotKey(hwnd, HOTKEY_ID);
        let _ = Shell_NotifyIconW(NIM_DELETE, &data);
        HWND_SLOT.store(0, Ordering::SeqCst);
        crate::logging::tlog("tray: 已退出");
    }

    fn hwnd() -> HWND {
        let raw = HWND_SLOT.load(Ordering::SeqCst);
        HWND(raw as *mut _)
    }

    fn post(message: u32) -> bool {
        if !running() {
            return false;
        }
        unsafe { PostMessageW(hwnd(), message, WPARAM(0), LPARAM(0)).is_ok() }
    }

    pub fn start(hotkey: Option<Hotkey>) -> bool {
        if running() {
            return true;
        }
        *WANT_HOTKEY.lock().unwrap_or_else(|e| e.into_inner()) = Some(hotkey);
        let spawned = std::thread::Builder::new()
            .name("tray".into())
            .spawn(|| unsafe { run() });
        if let Err(e) = spawned {
            crate::logging::tlog(&format!("tray: 启动托盘线程失败：{e}"));
            return false;
        }
        // 等窗口建好（最多两秒）：界面要靠它判断「托盘在不在」
        for _ in 0..40 {
            if running() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        false
    }

    pub fn running() -> bool {
        HWND_SLOT.load(Ordering::SeqCst) != 0
    }

    pub fn set_hotkey(hotkey: Option<Hotkey>) {
        *WANT_HOTKEY.lock().unwrap_or_else(|e| e.into_inner()) = Some(hotkey);
        post(WM_HOTKEY_CHANGED);
    }

    pub fn notify(text: &str) {
        if !running() {
            return;
        }
        let hinstance = unsafe { GetModuleHandleW(None) }
            .map(|module| HINSTANCE(module.0))
            .unwrap_or_default();
        unsafe {
            balloon(hwnd(), app_icon(hinstance), text);
        }
    }

    pub fn stop() {
        if !post(WM_TRAY_EXIT) {
            return;
        }
        // 等线程把图标收掉再放进程退出，不然通知区会留一个幽灵图标（最多等一秒）
        for _ in 0..200 {
            if !running() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}

/// 启动托盘（图标 + 右键菜单）和快捷键线程，返回托盘是否可用。
/// `hotkey` 是要注册的快捷键，`None` 不注册。
pub fn start(hotkey: Option<Hotkey>) -> bool {
    #[cfg(target_os = "windows")]
    {
        imp::start(hotkey)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = hotkey;
        false
    }
}

/// 托盘线程在不在。
pub fn running() -> bool {
    #[cfg(target_os = "windows")]
    {
        imp::running()
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// 换一个快捷键（设置改了之后调用）。
pub fn set_hotkey(hotkey: Option<Hotkey>) {
    #[cfg(target_os = "windows")]
    {
        imp::set_hotkey(hotkey);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = hotkey;
    }
}

/// 托盘气泡提示。
pub fn notify(text: &str) {
    #[cfg(target_os = "windows")]
    {
        imp::notify(text);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = text;
    }
}

/// 退出前收掉托盘图标。
pub fn stop() {
    #[cfg(target_os = "windows")]
    {
        imp::stop();
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_hotkey, Hotkey, Key};

    #[test]
    fn hotkeys_are_parsed() {
        assert_eq!(
            parse_hotkey("Ctrl+Alt+Q"),
            Some(Hotkey { ctrl: true, alt: true, shift: false, key: Key::Char('Q') })
        );
        assert_eq!(
            parse_hotkey(" alt + f2 "),
            Some(Hotkey { ctrl: false, alt: true, shift: false, key: Key::F(2) })
        );
        assert_eq!(parse_hotkey("F1").unwrap().key, Key::F(1));
        assert_eq!(parse_hotkey("F").unwrap().key, Key::Char('F'));
        assert_eq!(parse_hotkey("Ctrl+Space").unwrap().key, Key::Space);
    }

    #[test]
    fn bad_hotkeys_are_rejected() {
        assert_eq!(parse_hotkey("off"), None);
        assert_eq!(parse_hotkey(""), None);
        assert_eq!(parse_hotkey("Ctrl+Alt"), None, "没有主键");
        assert_eq!(parse_hotkey("Ctrl++Q"), None);
        assert_eq!(parse_hotkey("Ctrl+什么"), None);
        assert_eq!(parse_hotkey("Ctrl+F99"), None);
        assert_eq!(parse_hotkey("Ctrl+AB"), None);
    }

    #[test]
    fn every_option_parses() {
        for (value, _) in super::HOTKEY_OPTIONS {
            if *value == "off" {
                assert_eq!(parse_hotkey(value), None);
            } else {
                assert_eq!(parse_hotkey(value).unwrap().to_string(), *value);
            }
        }
    }
}
