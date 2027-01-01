//! Windows notifications: a balloon from the tray icon (Windows 10/11 show it
//! as a toast and keep it in the Action Center) and a flashing taskbar button.
//!
//! The balloon is shown on the icon that `tray.rs` builds with the `tray-icon`
//! crate: the shell names an icon by (window, id), so `Shell_NotifyIconW(NIM_MODIFY,
//! NIF_INFO)` on that pair adds a balloon without touching the crate. The window is
//! found by its class name (`tray_icon_app`, tray-icon 0.27) in this process and
//! subclassed to see balloon clicks. Without a tray icon (it failed to build), a
//! temporary icon of our own shows the balloon and is removed afterwards.
//!
//! Clicks call the handler given to [`init`] with the chat id passed to
//! [`notify_chat`] (from the handler's thread; wake the UI from there).

#![allow(dead_code)] // Until app.rs uses every item.

use std::sync::{Mutex, OnceLock};

type ClickHandler = Box<dyn Fn(Option<String>) + Send + Sync>;

static ON_CLICK: OnceLock<ClickHandler> = OnceLock::new();
/// Chat of the latest notification; handed to the click handler.
static LAST_CHAT: Mutex<Option<String>> = Mutex::new(None);

/// Sets what a click on a notification does (once, at startup). The handler
/// runs on the UI thread or a notification thread: send a message and call
/// `ctx.request_repaint()`.
pub fn init(on_click: impl Fn(Option<String>) + Send + Sync + 'static) {
    let _ = ON_CLICK.set(Box::new(on_click));
}

/// Shows a notification. Long texts are cut to what Windows accepts.
pub fn notify(title: &str, body: &str) {
    notify_chat(title, body, None);
}

/// Like [`notify`]; a click passes `chat_id` to the [`init`] handler.
pub fn notify_chat(title: &str, body: &str, chat_id: Option<&str>) {
    show(title, body, chat_id, true);
}

/// Like [`notify`], with Windows' sound or without it.
pub fn notify_with(title: &str, body: &str, sound: bool) {
    show(title, body, None, sound);
}

fn show(title: &str, body: &str, chat_id: Option<&str>, sound: bool) {
    if let Ok(mut last) = LAST_CHAT.lock() {
        *last = chat_id.map(String::from);
    }
    #[cfg(windows)]
    win::show(title, body, sound);
    #[cfg(not(windows))]
    let _ = (title, body, sound);
}

fn clicked() {
    let chat = LAST_CHAT.lock().ok().and_then(|mut c| c.take());
    if let Some(f) = ON_CLICK.get() {
        f(chat);
    }
}

/// Flashes the main window's taskbar button until the window comes to the
/// front. Does nothing while the window is hidden in the tray (no button).
pub fn flash_taskbar() -> bool {
    #[cfg(windows)]
    {
        win::flash_taskbar()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// `true` when a window of this process is the foreground window. Reliable
/// also while egui is not repainting (hidden or minimized window).
pub fn app_in_foreground() -> bool {
    #[cfg(windows)]
    {
        win::app_in_foreground()
    }
    #[cfg(not(windows))]
    {
        true
    }
}

/// Cuts `s` to at most `max` UTF-16 units (including the closing NUL), ending in "…" when cut.
fn fit_utf16(s: &str, max: usize) -> Vec<u16> {
    let s = s.trim();
    let units: Vec<u16> = s.encode_utf16().collect();
    if units.len() < max {
        return units;
    }
    let mut out = Vec::with_capacity(max);
    for ch in s.chars() {
        let mut buf = [0u16; 2];
        let enc = ch.encode_utf16(&mut buf);
        if out.len() + enc.len() + 2 > max {
            break;
        }
        out.extend_from_slice(enc);
    }
    out.push('…' as u16);
    out
}

#[cfg(windows)]
mod win {
    use super::fit_utf16;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Threading::{GetCurrentProcessId, GetCurrentThreadId};
    use windows_sys::Win32::UI::Shell::{
        DefSubclassProc, SetWindowSubclass, Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO,
        NIIF_LARGE_ICON, NIIF_NOSOUND, NIIF_RESPECT_QUIET_TIME, NIIF_USER, NIM_ADD, NIM_DELETE, NIM_MODIFY,
        NIN_BALLOONHIDE, NIN_BALLOONTIMEOUT, NIN_BALLOONUSERCLICK, NOTIFYICONDATAW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, EnumWindows, FlashWindowEx, GetClassNameW,
        GetForegroundWindow, GetMessageW, GetWindow, GetWindowLongW, GetWindowThreadProcessId, LoadIconW, LoadImageW,
        PostQuitMessage, RegisterClassW, SetTimer, FLASHWINFO, FLASHW_TIMERNOFG, FLASHW_TRAY, GWL_EXSTYLE, GWL_STYLE,
        GW_OWNER, HICON, HWND_MESSAGE, IDI_APPLICATION, IMAGE_ICON, LR_DEFAULTSIZE, LR_SHARED, MSG, WM_TIMER,
        WNDCLASSW, WS_CAPTION, WS_EX_TOOLWINDOW,
    };

    /// Window class and callback message of the `tray-icon` 0.27 crate (`WM_USER_TRAYICON`).
    const TRAY_CLASS: &str = "tray_icon_app";
    const TRAY_CALLBACK: u32 = 6002;
    const OWN_CLASS: &str = "punibot_notify";
    const OWN_CALLBACK: u32 = 0x8000 + 77; // WM_APP + 77
    /// How long a fallback icon stays when Windows reports nothing back.
    const OWN_ICON_MS: u32 = 30_000;

    /// (hwnd, uID) of the tray icon once found.
    pub(super) static TRAY: Mutex<Option<(usize, u32)>> = Mutex::new(None);
    static SUBCLASSED: AtomicBool = AtomicBool::new(false);

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn copy_into(dst: &mut [u16], s: &str) {
        let units = fit_utf16(s, dst.len());
        dst[..units.len()].copy_from_slice(&units);
        dst[units.len()] = 0;
    }

    /// The exe's icon (resource 1, from `build.rs`), else the stock application icon.
    fn app_icon() -> HICON {
        unsafe {
            let module = GetModuleHandleW(std::ptr::null());
            let icon = LoadImageW(module, 1 as _, IMAGE_ICON, 0, 0, LR_DEFAULTSIZE | LR_SHARED);
            if !icon.is_null() {
                return icon as HICON;
            }
            LoadIconW(std::ptr::null_mut(), IDI_APPLICATION)
        }
    }

    pub(super) fn balloon(hwnd: HWND, id: u32, title: &str, body: &str, sound: bool) -> NOTIFYICONDATAW {
        let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = id;
        nid.uFlags = NIF_INFO;
        copy_into(&mut nid.szInfoTitle, title);
        // An empty body would remove the balloon instead of showing it.
        copy_into(&mut nid.szInfo, if body.trim().is_empty() { " " } else { body });
        let icon = app_icon();
        nid.hBalloonIcon = icon;
        nid.dwInfoFlags = NIIF_RESPECT_QUIET_TIME | if icon.is_null() { NIIF_INFO } else { NIIF_USER | NIIF_LARGE_ICON };
        if !sound {
            nid.dwInfoFlags |= NIIF_NOSOUND;
        }
        nid
    }

    fn class_of(hwnd: HWND) -> String {
        let mut buf = [0u16; 64];
        let n = unsafe { GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
        String::from_utf16_lossy(&buf[..n.max(0) as usize])
    }

    /// A window of this process. Console windows (debug builds) are skipped: they
    /// belong to conhost but report the attached process as their owner.
    fn is_ours(hwnd: HWND) -> bool {
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
        pid == unsafe { GetCurrentProcessId() } && !matches!(class_of(hwnd).as_str(), "ConsoleWindowClass" | "PseudoConsoleWindow")
    }

    /// Top-level windows of this process (message-only windows are not listed).
    fn own_windows() -> Vec<HWND> {
        unsafe extern "system" fn collect(hwnd: HWND, lparam: LPARAM) -> windows_sys::core::BOOL {
            let list = unsafe { &mut *(lparam as *mut Vec<HWND>) };
            if is_ours(hwnd) {
                list.push(hwnd);
            }
            1
        }
        let mut list: Vec<HWND> = Vec::new();
        unsafe { EnumWindows(Some(collect), &mut list as *mut Vec<HWND> as LPARAM) };
        list
    }

    unsafe extern "system" fn tray_subclass(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _id: usize,
        _data: usize,
    ) -> LRESULT {
        if msg == TRAY_CALLBACK && (lparam as u32 & 0xffff) == NIN_BALLOONUSERCLICK {
            super::clicked();
        }
        unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
    }

    /// Watches the tray window for balloon clicks. Only possible from the thread
    /// that owns the window (the UI thread); retried on the next notification otherwise.
    fn ensure_subclass(hwnd: HWND) {
        if SUBCLASSED.load(Ordering::SeqCst) {
            return;
        }
        let owner = unsafe { GetWindowThreadProcessId(hwnd, std::ptr::null_mut()) };
        if owner == unsafe { GetCurrentThreadId() } && unsafe { SetWindowSubclass(hwnd, Some(tray_subclass), 0x7075_6e69, 0) } != 0 {
            SUBCLASSED.store(true, Ordering::SeqCst);
        }
    }

    fn show_on_app_tray(title: &str, body: &str, sound: bool) -> bool {
        let cached = TRAY.lock().ok().and_then(|g| *g);
        if let Some((hwnd, id)) = cached {
            let hwnd = hwnd as HWND;
            if unsafe { Shell_NotifyIconW(NIM_MODIFY, &balloon(hwnd, id, title, body, sound)) } != 0 {
                ensure_subclass(hwnd);
                return true;
            }
        }
        for hwnd in own_windows().into_iter().filter(|&h| class_of(h) == TRAY_CLASS) {
            // tray-icon numbers its icons from a small process-wide counter.
            for id in 1..=32u32 {
                if unsafe { Shell_NotifyIconW(NIM_MODIFY, &balloon(hwnd, id, title, body, sound)) } != 0 {
                    if let Ok(mut g) = TRAY.lock() {
                        *g = Some((hwnd as usize, id));
                    }
                    ensure_subclass(hwnd);
                    return true;
                }
            }
        }
        false
    }

    unsafe extern "system" fn own_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        match msg {
            OWN_CALLBACK => match lparam as u32 & 0xffff {
                NIN_BALLOONUSERCLICK => {
                    super::clicked();
                    unsafe { PostQuitMessage(0) };
                }
                NIN_BALLOONTIMEOUT | NIN_BALLOONHIDE => unsafe { PostQuitMessage(0) },
                _ => {}
            },
            WM_TIMER => unsafe { PostQuitMessage(0) },
            _ => {}
        }
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    /// Fallback: a temporary icon of our own on its own thread, removed once the
    /// balloon is clicked, closed or timed out.
    fn show_on_own_icon(title: String, body: String, sound: bool) {
        let _ = std::thread::Builder::new().name("punibot-notify".into()).spawn(move || unsafe {
            let module = GetModuleHandleW(std::ptr::null());
            let class = wide(OWN_CLASS);
            let wc = WNDCLASSW {
                lpfnWndProc: Some(own_proc),
                hInstance: module,
                lpszClassName: class.as_ptr(),
                ..std::mem::zeroed()
            };
            RegisterClassW(&wc); // fails harmlessly when already registered
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                std::ptr::null(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                std::ptr::null_mut(),
                module,
                std::ptr::null(),
            );
            if hwnd.is_null() {
                return;
            }
            let mut nid = balloon(hwnd, 1, &title, &body, sound);
            nid.uFlags |= NIF_MESSAGE | NIF_ICON | NIF_TIP;
            nid.uCallbackMessage = OWN_CALLBACK;
            nid.hIcon = app_icon();
            copy_into(&mut nid.szTip, "PUNI");
            if Shell_NotifyIconW(NIM_ADD, &nid) == 0 {
                DestroyWindow(hwnd);
                return;
            }
            SetTimer(hwnd, 1, OWN_ICON_MS, None);
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                DispatchMessageW(&msg);
            }
            nid.uFlags = 0;
            Shell_NotifyIconW(NIM_DELETE, &nid);
            DestroyWindow(hwnd);
        });
    }

    pub fn show(title: &str, body: &str, sound: bool) {
        if !show_on_app_tray(title, body, sound) {
            show_on_own_icon(title.to_string(), body.to_string(), sound);
        }
    }

    /// The main (egui) window: our top-level, unowned window with a title bar.
    fn main_window() -> Option<HWND> {
        own_windows().into_iter().find(|&h| unsafe {
            let style = GetWindowLongW(h, GWL_STYLE) as u32;
            let ex = GetWindowLongW(h, GWL_EXSTYLE) as u32;
            style & WS_CAPTION == WS_CAPTION
                && ex & WS_EX_TOOLWINDOW == 0
                && GetWindow(h, GW_OWNER).is_null()
                && class_of(h) != TRAY_CLASS
        })
    }

    pub fn flash_taskbar() -> bool {
        let Some(hwnd) = main_window() else { return false };
        let info = FLASHWINFO {
            cbSize: std::mem::size_of::<FLASHWINFO>() as u32,
            hwnd,
            dwFlags: FLASHW_TRAY | FLASHW_TIMERNOFG,
            uCount: 0,
            dwTimeout: 0,
        };
        unsafe { FlashWindowEx(&info) };
        true
    }

    pub fn app_in_foreground() -> bool {
        let fg = unsafe { GetForegroundWindow() };
        !fg.is_null() && is_ours(fg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_utf16_keeps_short_text_and_cuts_long_text() {
        assert_eq!(fit_utf16("  hi ", 64), "hi".encode_utf16().collect::<Vec<_>>());
        let long = "xin chào ".repeat(40);
        let cut = fit_utf16(&long, 64);
        assert!(cut.len() < 64);
        assert_eq!(*cut.last().unwrap(), '…' as u16);
        // Never splits a surrogate pair.
        let emoji = "😀".repeat(100);
        let cut = fit_utf16(&emoji, 64);
        assert!(String::from_utf16(&cut).is_ok());
        assert!(cut.len() < 64);
    }

    /// What the island sends is silent unless its owner chose a sound; PUNI's own always has one.
    #[cfg(windows)]
    #[test]
    fn a_notification_is_silent_only_when_asked() {
        use windows_sys::Win32::UI::Shell::NIIF_NOSOUND;
        let flags = |sound| win::balloon(std::ptr::null_mut(), 1, "Việc đến hạn", "Gọi mẹ", sound).dwInfoFlags;
        assert_eq!(flags(false) & NIIF_NOSOUND, NIIF_NOSOUND);
        assert_eq!(flags(true) & NIIF_NOSOUND, 0);
        assert_eq!(flags(true) | NIIF_NOSOUND, flags(false));
    }

    /// Manual check: `cargo test -p punibot --bin punibot show_notification -- --ignored --nocapture`.
    /// First a balloon on a real tray icon (like the app's), then the fallback icon.
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn show_notification() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use windows_sys::Win32::UI::WindowsAndMessaging::{DispatchMessageW, PeekMessageW, MSG, PM_REMOVE};

        let clicked = Arc::new(AtomicBool::new(false));
        let c = clicked.clone();
        init(move |chat| {
            println!("notification clicked (chat {chat:?})");
            c.store(true, Ordering::SeqCst);
        });

        let (rgba, w, h) = crate::icon_rgba();
        let tray = tray_icon::TrayIconBuilder::new()
            .with_icon(tray_icon::Icon::from_rgba(rgba, w, h).unwrap())
            .with_tooltip("PUNI test")
            .build()
            .unwrap();
        notify_chat("PUNI", "Xong lượt: the answer is ready (tray icon).", Some("chat-1"));
        let found = win_tray_found();
        println!("balloon on the tray icon: {found}");
        // What the shell sends when the balloon is clicked (checks the subclass and handler).
        if let Some((hwnd, id)) = win::TRAY.lock().ok().and_then(|g| *g) {
            unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::SendMessageW(
                    hwnd as _,
                    6002,
                    id as usize,
                    windows_sys::Win32::UI::Shell::NIN_BALLOONUSERCLICK as isize,
                )
            };
            println!("simulated click handled: {}", clicked.swap(false, Ordering::SeqCst));
        }
        let pump = |secs: u64| {
            let end = std::time::Instant::now() + std::time::Duration::from_secs(secs);
            while std::time::Instant::now() < end {
                unsafe {
                    let mut msg: MSG = std::mem::zeroed();
                    while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                        DispatchMessageW(&msg);
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(30));
            }
        };
        pump(6);
        drop(tray);

        // No tray icon any more: the fallback path.
        if let Ok(mut g) = win::TRAY.lock() {
            *g = None;
        }
        notify("PUNI", "Fallback icon: a channel message arrived.");
        pump(6);
        println!("flash_taskbar (no main window in a test): {}", flash_taskbar());
        println!("app_in_foreground: {}", app_in_foreground());
        println!("clicked by hand: {}", clicked.load(Ordering::SeqCst));
    }

    #[cfg(windows)]
    fn win_tray_found() -> bool {
        win::TRAY.lock().map(|g| g.is_some()).unwrap_or(false)
    }
}
