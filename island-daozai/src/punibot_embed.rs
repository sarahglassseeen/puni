//! Hosted by PUNI: the island's settings are shown inside PUNI's Settings
//! page. PUNI sends `settings_embed` with its window handle and the area of
//! its content (physical pixels, client coordinates); the settings viewport
//! becomes a borderless child window of PUNI's window placed there. PUNI
//! picks the section (`tab`), so the island's own sidebar is not drawn.

use serde_json::Value;
use std::sync::Mutex;

/// Where the settings go, as PUNI asked.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Target {
    pub parent: isize,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    /// `tab:<n>` or `plugin:<id>`.
    pub tab: String,
    pub dark: bool,
    /// PUNI's page colour.
    pub bg: [u8; 3],
}

/// The embedded viewport's window title: only used to find the window.
pub const TITLE: &str = "PUNI island settings";

static TARGET: Mutex<Option<Target>> = Mutex::new(None);
/// The child window and the target it was last placed at.
static PLACED: Mutex<Option<(isize, Target)>> = Mutex::new(None);

/// A `settings_embed` message (`parent: 0` closes the settings).
pub fn parse(v: &Value) -> Option<Target> {
    let parent = v["parent"].as_i64().unwrap_or(0) as isize;
    if parent == 0 {
        return None;
    }
    let i = |k: &str| v[k].as_i64().unwrap_or(0) as i32;
    let bg = v["bg"].as_array().map(|a| {
        let c = |n: usize| a.get(n).and_then(|x| x.as_u64()).unwrap_or(255) as u8;
        [c(0), c(1), c(2)]
    });
    Some(Target {
        parent,
        x: i("x"),
        y: i("y"),
        w: i("w").max(1),
        h: i("h").max(1),
        tab: v["tab"].as_str().unwrap_or("").to_string(),
        dark: v["dark"].as_bool().unwrap_or(false),
        bg: bg.unwrap_or([255, 255, 255]),
    })
}

pub fn set(t: Option<Target>) {
    if t.is_none() {
        *PLACED.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
    *TARGET.lock().unwrap_or_else(|e| e.into_inner()) = t;
}

pub fn target() -> Option<Target> {
    TARGET.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Shown inside PUNI right now (or about to be).
pub fn active() -> bool {
    crate::punibot_host::connected() && target().is_some()
}

/// The settings section id for a built-in tab.
pub fn tab_id(tab: usize) -> String {
    format!("tab:{tab}")
}

/// Call from inside the settings viewport each frame: make its window a
/// child of PUNI's and keep it at the target area. True once it is in place.
#[cfg(windows)]
pub fn place() -> bool {
    use windows::Win32::Foundation::{BOOL, HWND, LPARAM};
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::*;

    let Some(t) = target() else { return false };
    let mut placed = PLACED.lock().unwrap_or_else(|e| e.into_inner());
    let alive = |h: isize| unsafe { IsWindow(HWND(h as _)).as_bool() };
    let child = match placed.as_ref() {
        Some((c, _)) if alive(*c) => *c,
        _ => {
            // Still a top-level window of this thread: find it by its title.
            unsafe extern "system" fn visit(h: HWND, data: LPARAM) -> BOOL {
                let mut buf = [0u16; 64];
                let n = unsafe { GetWindowTextW(h, &mut buf) } as usize;
                if String::from_utf16_lossy(&buf[..n]) == TITLE {
                    unsafe { *(data.0 as *mut isize) = h.0 as isize };
                    return BOOL(0);
                }
                BOOL(1)
            }
            let mut found: isize = 0;
            unsafe {
                let _ = EnumThreadWindows(GetCurrentThreadId(), Some(visit), LPARAM(&mut found as *mut isize as isize));
            }
            if found == 0 {
                return false;
            }
            *placed = None;
            found
        }
    };
    let h = HWND(child as _);
    let parent = HWND(t.parent as _);
    unsafe {
        if !IsWindow(parent).as_bool() {
            return false;
        }
        let reparent = placed.as_ref().is_none_or(|(c, p)| *c != child || p.parent != t.parent);
        if reparent {
            let style = (WS_CHILD | WS_CLIPSIBLINGS | WS_CLIPCHILDREN | WS_VISIBLE).0 as isize;
            SetWindowLongPtrW(h, GWL_STYLE, style);
            SetWindowLongPtrW(h, GWL_EXSTYLE, 0);
            let _ = SetParent(h, parent);
            // A click activates PUNI's window, which keeps the keyboard: take it.
            let _ = windows::Win32::UI::Shell::SetWindowSubclass(h, Some(take_focus_on_click), 0x5055_4e49, 0);
        }
        let moved = placed.as_ref().is_none_or(|(_, p)| (p.x, p.y, p.w, p.h) != (t.x, t.y, t.w, t.h));
        if reparent || moved {
            let _ = SetWindowPos(h, HWND_TOP, t.x, t.y, t.w, t.h, SWP_NOACTIVATE | SWP_FRAMECHANGED | SWP_SHOWWINDOW);
        }
    }
    *placed = Some((child, t));
    true
}

/// The embedded window's extra message handling: a mouse press gives it the
/// keyboard focus (a child window does not get it by itself).
#[cfg(windows)]
unsafe extern "system" fn take_focus_on_click(
    h: windows::Win32::Foundation::HWND,
    msg: u32,
    wp: windows::Win32::Foundation::WPARAM,
    lp: windows::Win32::Foundation::LPARAM,
    _id: usize,
    _data: usize,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetFocus, SetFocus};
    use windows::Win32::UI::WindowsAndMessaging::{WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_MOUSEACTIVATE, WM_RBUTTONDOWN};
    if matches!(msg, WM_MOUSEACTIVATE | WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN) && unsafe { GetFocus() } != h {
        let _ = unsafe { SetFocus(h) };
    }
    unsafe { windows::Win32::UI::Shell::DefSubclassProc(h, msg, wp, lp) }
}

#[cfg(not(windows))]
pub fn place() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn embed_messages_become_targets() {
        let t = parse(&json!({"type":"settings_embed","parent":1234,"x":10,"y":20,"w":800,"h":600,"tab":"tab:1","dark":true,"bg":[1,2,3]})).unwrap();
        assert_eq!(t, Target { parent: 1234, x: 10, y: 20, w: 800, h: 600, tab: "tab:1".into(), dark: true, bg: [1, 2, 3] });
        assert!(parse(&json!({"type":"settings_embed","parent":0})).is_none());
        let small = parse(&json!({"parent":5,"w":0,"h":-3})).unwrap();
        assert_eq!((small.w, small.h, small.bg), (1, 1, [255, 255, 255]));
    }
}
