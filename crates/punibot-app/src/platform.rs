//! Windows integration: single instance, start with Windows, opening links.
//! Other platforms get no-op fallbacks so the crate still builds there.

use std::path::Path;

/// Stable short hash so each data directory gets its own instance lock.
fn fnv1a(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.to_lowercase().bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

pub fn instance_names(data_dir: &Path) -> (String, String) {
    let id = fnv1a(&data_dir.to_string_lossy());
    (format!("Local\\punibot-instance-{id:016x}"), format!("Local\\punibot-show-{id:016x}"))
}

#[cfg(windows)]
mod win {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, LocalFree, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_SUCCESS, HANDLE};
    use windows_sys::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
    use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
        KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ,
    };
    use windows_sys::Win32::System::Threading::{
        CreateEventW, CreateMutexW, OpenEventW, SetEvent, WaitForSingleObject, EVENT_MODIFY_STATE, INFINITE,
    };
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{AllowSetForegroundWindow, ASFW_ANY, SW_SHOWNORMAL};

    pub fn wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
    }

    /// Owns the named mutex for the life of the process.
    pub struct InstanceGuard {
        mutex: HANDLE,
        event: HANDLE,
    }

    // The handles are only used to keep kernel objects alive and to wait on the event.
    unsafe impl Send for InstanceGuard {}
    unsafe impl Sync for InstanceGuard {}

    impl Drop for InstanceGuard {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.event);
                CloseHandle(self.mutex);
            }
        }
    }

    pub enum Acquire {
        First(InstanceGuard),
        AlreadyRunning,
        /// It runs, and Windows does not let this start speak to it: it was
        /// started as administrator, by a PUNI older than 0.7.2.
        OutOfReach,
    }

    /// Whoever is signed in may open these, also when PUNI runs as administrator
    /// and is started once more without: by default Windows says "no access"
    /// then, which looked like "nothing runs yet", and two PUNIs wrote into the
    /// same data.
    const FOR_THE_USER: &str = "D:(A;;GA;;;IU)(A;;GA;;;SY)(A;;GA;;;BA)S:(ML;;NW;;;ME)";

    pub fn acquire(mutex_name: &str, event_name: &str) -> Acquire {
        acquire_as(mutex_name, event_name, FOR_THE_USER)
    }

    fn acquire_as(mutex_name: &str, event_name: &str, access: &str) -> Acquire {
        unsafe {
            let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
            let made = ConvertStringSecurityDescriptorToSecurityDescriptorW(wide(access).as_ptr(), SDDL_REVISION_1, &mut sd, std::ptr::null_mut()) != 0;
            let attributes = SECURITY_ATTRIBUTES { nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: sd, bInheritHandle: 0 };
            let attributes: *const SECURITY_ATTRIBUTES = if made { &attributes } else { std::ptr::null() };
            let m = CreateMutexW(attributes, 0, wide(mutex_name).as_ptr());
            let found = match GetLastError() {
                ERROR_ALREADY_EXISTS if !m.is_null() => {
                    CloseHandle(m);
                    Acquire::AlreadyRunning
                }
                ERROR_ACCESS_DENIED if m.is_null() => Acquire::OutOfReach,
                // Auto-reset event: one SetEvent wakes the waiting thread once.
                _ => Acquire::First(InstanceGuard { mutex: m, event: CreateEventW(attributes, 0, 0, wide(event_name).as_ptr()) }),
            };
            if made {
                LocalFree(sd);
            }
            found
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn one_that_may_not_be_opened_runs_too() {
            let name = |what: &str| format!("Local\\puni-test-{what}-{}", std::process::id());
            let (mutex, event) = (name("m"), name("e"));
            let Acquire::First(first) = acquire(&mutex, &event) else { panic!("nothing runs yet") };
            assert!(matches!(acquire(&mutex, &event), Acquire::AlreadyRunning));
            assert!(signal_existing(&event));
            drop(first);
            assert!(!signal_existing(&event));
            // Nobody may open it: as one of an administrator is for the others.
            let Acquire::First(first) = acquire_as(&mutex, &event, "D:(D;;GA;;;WD)") else { panic!("nothing runs any more") };
            assert!(matches!(acquire(&mutex, &event), Acquire::OutOfReach));
            drop(first);
        }
    }

    impl InstanceGuard {
        /// Calls `on_show` each time another launch asks this instance to show itself.
        pub fn listen(&self, on_show: impl Fn() + Send + 'static) {
            let event = self.event as usize;
            if event == 0 {
                return;
            }
            std::thread::Builder::new()
                .name("punibot-instance".into())
                .spawn(move || loop {
                    let r = unsafe { WaitForSingleObject(event as HANDLE, INFINITE) };
                    if r != 0 {
                        break;
                    }
                    on_show();
                })
                .ok();
        }
    }

    /// Tells the running instance to show its window.
    pub fn signal_existing(event_name: &str) -> bool {
        unsafe {
            AllowSetForegroundWindow(ASFW_ANY);
            let e = OpenEventW(EVENT_MODIFY_STATE, 0, wide(event_name).as_ptr());
            if e.is_null() {
                return false;
            }
            let ok = SetEvent(e) != 0;
            CloseHandle(e);
            ok
        }
    }

    const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
    const VALUE_NAME: &str = "punibot";

    fn open_run_key(access: u32) -> Option<HKEY> {
        let mut key: HKEY = std::ptr::null_mut();
        let r = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, wide(RUN_KEY).as_ptr(), 0, access, &mut key) };
        (r == ERROR_SUCCESS).then_some(key)
    }

    pub fn autostart_command() -> Option<String> {
        let key = open_run_key(KEY_QUERY_VALUE)?;
        let name = wide(VALUE_NAME);
        let mut len: u32 = 0;
        let mut kind = 0u32;
        unsafe {
            if RegQueryValueExW(key, name.as_ptr(), std::ptr::null(), &mut kind, std::ptr::null_mut(), &mut len) != ERROR_SUCCESS
                || kind != REG_SZ
            {
                RegCloseKey(key);
                return None;
            }
            let mut buf = vec![0u16; (len as usize).div_ceil(2)];
            let r = RegQueryValueExW(key, name.as_ptr(), std::ptr::null(), &mut kind, buf.as_mut_ptr() as *mut u8, &mut len);
            RegCloseKey(key);
            if r != ERROR_SUCCESS {
                return None;
            }
            let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            Some(String::from_utf16_lossy(&buf[..end]))
        }
    }

    pub fn set_autostart_command(command: Option<&str>) -> Result<(), String> {
        let key = open_run_key(KEY_SET_VALUE).ok_or("Cannot open the Windows Run registry key")?;
        let name = wide(VALUE_NAME);
        let r = unsafe {
            match command {
                Some(cmd) => {
                    let data = wide(cmd);
                    RegSetValueExW(key, name.as_ptr(), 0, REG_SZ, data.as_ptr() as *const u8, (data.len() * 2) as u32)
                }
                None => {
                    let r = RegDeleteValueW(key, name.as_ptr());
                    if r == windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND { ERROR_SUCCESS } else { r }
                }
            }
        };
        unsafe { RegCloseKey(key) };
        if r == ERROR_SUCCESS { Ok(()) } else { Err(format!("Registry error {r}")) }
    }

    /// Shows the file in its folder (it is not opened: it may be a program).
    pub fn reveal(path: &str) {
        use std::os::windows::process::CommandExt;
        let path = path.replace('/', "\\");
        if !path.contains('"') {
            let _ = std::process::Command::new("explorer.exe").raw_arg(format!("/select,\"{path}\"")).spawn();
        }
    }

    pub fn shell_open(target: &str) {
        unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                wide("open").as_ptr(),
                wide(target).as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            );
        }
    }
}

#[cfg(windows)]
pub use win::{acquire, reveal, signal_existing, Acquire, InstanceGuard};

#[cfg(not(windows))]
mod fallback {
    pub fn reveal(_path: &str) {}
    pub struct InstanceGuard;
    impl InstanceGuard {
        pub fn listen(&self, _on_show: impl Fn() + Send + 'static) {}
    }
    pub enum Acquire {
        First(InstanceGuard),
        #[allow(dead_code)]
        AlreadyRunning,
        #[allow(dead_code)]
        OutOfReach,
    }
    pub fn acquire(_m: &str, _e: &str) -> Acquire {
        Acquire::First(InstanceGuard)
    }
    pub fn signal_existing(_e: &str) -> bool {
        false
    }
}
#[cfg(not(windows))]
pub use fallback::{reveal, acquire, signal_existing, Acquire, InstanceGuard};

/// The command Windows runs at sign-in: this exe, started hidden in the tray.
pub fn autostart_target() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    Some(format!("\"{}\" --minimized", exe.display()))
}

pub fn autostart_enabled() -> bool {
    #[cfg(windows)]
    {
        win::autostart_command().is_some()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

pub fn set_autostart(enabled: bool) -> Result<(), String> {
    #[cfg(windows)]
    {
        if enabled {
            let cmd = autostart_target().ok_or("Cannot find the program path")?;
            win::set_autostart_command(Some(&cmd))
        } else {
            win::set_autostart_command(None)
        }
    }
    #[cfg(not(windows))]
    {
        let _ = enabled;
        Err("Start with the computer is only available on Windows".into())
    }
}

/// If autostart is on but points at an old location of the exe, point it here.
pub fn refresh_autostart_path() {
    #[cfg(windows)]
    if let (Some(current), Some(target)) = (win::autostart_command(), autostart_target()) {
        if !current.eq_ignore_ascii_case(&target) {
            let _ = win::set_autostart_command(Some(&target));
        }
    }
}

/// Lets a release build (which has no console of its own) print to the
/// console it was started from, for command-line use.
pub fn attach_parent_console() {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
        AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

/// Shows an error when the app cannot start (there is no console in release builds).
/// Other running copies of the app (PUNI.exe or the older punibot.exe)
/// started from a different file than this one: (pid, path).
#[cfg(windows)]
pub fn other_builds() -> Vec<(u32, String)> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS};
    use windows_sys::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION};
    let me = std::process::id();
    let my_path = std::env::current_exe().ok().and_then(|p| p.canonicalize().ok()).map(|p| p.to_string_lossy().to_lowercase()).unwrap_or_default();
    let mut out = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return out;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut ok = Process32FirstW(snap, &mut entry) != 0;
        while ok {
            let end = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..end]).to_lowercase();
            if entry.th32ProcessID != me && (name == "puni.exe" || name == "punibot.exe") {
                let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, entry.th32ProcessID);
                if !h.is_null() {
                    let mut buf = vec![0u16; 1024];
                    let mut len = buf.len() as u32;
                    if QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) != 0 {
                        let path = String::from_utf16_lossy(&buf[..len as usize]);
                        let norm = std::path::Path::new(&path).canonicalize().map(|p| p.to_string_lossy().to_lowercase()).unwrap_or_else(|_| path.to_lowercase());
                        if norm != my_path {
                            out.push((entry.th32ProcessID, path));
                        }
                    }
                    CloseHandle(h);
                }
            }
            ok = Process32NextW(snap, &mut entry) != 0;
        }
        CloseHandle(snap);
    }
    out
}

#[cfg(not(windows))]
pub fn other_builds() -> Vec<(u32, String)> {
    Vec::new()
}

/// Keep a "PUNI" shortcut in the Start menu pointing at this exe, so typing
/// PUNI in Windows search finds the app (not build files of the same name).
#[cfg(windows)]
pub fn ensure_start_menu_shortcut() {
    use windows::core::{Interface, HSTRING};
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, IPersistFile, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    let Ok(exe) = std::env::current_exe() else { return };
    let Some(appdata) = std::env::var_os("APPDATA") else { return };
    let dir = std::path::PathBuf::from(appdata).join("Microsoft").join("Windows").join("Start Menu").join("Programs");
    let lnk = dir.join("PUNI.lnk");
    let marker = dir.join("PUNI.lnk.target");
    // Rewrite only when missing or the exe moved.
    if lnk.exists() && std::fs::read_to_string(&marker).ok().as_deref() == Some(exe.to_string_lossy().as_ref()) {
        return;
    }
    // A thread of its own: COM is initialized there, never on the UI thread.
    std::thread::spawn(move || unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let Ok(link) = CoCreateInstance::<_, IShellLinkW>(&ShellLink, None, CLSCTX_INPROC_SERVER) else { return };
        let _ = link.SetPath(&HSTRING::from(exe.as_os_str()));
        if let Some(parent) = exe.parent() {
            let _ = link.SetWorkingDirectory(&HSTRING::from(parent.as_os_str()));
        }
        let _ = link.SetDescription(&HSTRING::from("PUNI"));
        let _ = link.SetIconLocation(&HSTRING::from(exe.as_os_str()), 0);
        let Ok(file) = link.cast::<IPersistFile>() else { return };
        if file.Save(&HSTRING::from(lnk.as_os_str()), true).is_ok() {
            let _ = std::fs::write(&marker, exe.to_string_lossy().as_bytes());
        }
    });
}

#[cfg(not(windows))]
pub fn ensure_start_menu_shortcut() {}

/// Wake the copy that holds our data folder (it shows its window) and find
/// which process it is, from the window that comes to the front. `None`
/// when no window of a known process came forward.
#[cfg(windows)]
pub fn holder_pid(event_name: &str, candidates: &[(u32, String)]) -> Option<u32> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    signal_existing(event_name);
    for _ in 0..30 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        let mut pid = 0u32;
        unsafe {
            let hwnd = GetForegroundWindow();
            if !hwnd.is_null() {
                GetWindowThreadProcessId(hwnd, &mut pid);
            }
        }
        if pid != 0 && candidates.iter().any(|(p, _)| *p == pid) {
            return Some(pid);
        }
    }
    None
}

#[cfg(not(windows))]
pub fn holder_pid(_event_name: &str, _candidates: &[(u32, String)]) -> Option<u32> {
    None
}

/// Ask whether to close the copy at `path` and start this one instead.
#[cfg(windows)]
pub fn ask_replace(path: &str) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, IDYES, MB_ICONQUESTION, MB_YESNO};
    let text = format!(
        "Một bản PUNI/punibot khác đang chạy từ:
{path}

Đóng bản đó và mở PUNI (bản này) thay thế?

Another copy of PUNI/punibot is running from the path above. Close it and start this one instead?"
    );
    unsafe { MessageBoxW(std::ptr::null_mut(), win::wide(&text).as_ptr(), win::wide("PUNI").as_ptr(), MB_YESNO | MB_ICONQUESTION) == IDYES }
}

#[cfg(not(windows))]
pub fn ask_replace(_path: &str) -> bool {
    false
}

/// End the process `pid` (an older copy the user chose to replace).
#[cfg(windows)]
pub fn end_process(pid: u32) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, TerminateProcess, WaitForSingleObject, PROCESS_TERMINATE, PROCESS_SYNCHRONIZE};
    unsafe {
        let h = OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, 0, pid);
        if !h.is_null() {
            TerminateProcess(h, 0);
            WaitForSingleObject(h, 5000);
            CloseHandle(h);
        }
    }
}

#[cfg(not(windows))]
pub fn end_process(_pid: u32) {}

pub fn fatal(message: &str) {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
        MessageBoxW(std::ptr::null_mut(), win::wide(message).as_ptr(), win::wide("PUNI").as_ptr(), MB_OK | MB_ICONERROR);
    }
    #[cfg(not(windows))]
    eprintln!("{message}");
}

/// Opens a URL, file or folder with its default program.
pub fn open(target: &str) {
    #[cfg(windows)]
    win::shell_open(target);
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("xdg-open").arg(target).spawn();
    }
}

/// What "open" does with a file of a chat.
#[derive(Debug, PartialEq, Eq)]
pub enum Opens {
    /// The program Windows has for it shows it.
    Shown,
    /// Windows would run it, so it is opened as text.
    AsText,
}

/// Files Windows runs, or takes into its settings, when they are opened. The
/// list names what runs, not what is harmless: everything else goes on
/// opening in its own program. What this PC runs by name (PATHEXT) counts too.
const RUNS: &[&str] = &[
    "exe", "com", "bat", "cmd", "pif", "scr", "cpl", "msi", "msp", "msc", "js", "jse", "vbs", "vbe", "ws", "wsf", "wsh", "wsc", "sct", "hta", "ps1", "psm1", "sh", "bash", "py", "pyw", "pyc", "pyz", "rb", "pl", "ahk", "jar", "reg",
    "inf", "lnk", "url", "application", "appref-ms",
];

pub fn how_to_open(path: &str) -> Opens {
    // Windows leaves out dots and spaces at the end of a name.
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path).trim_end_matches(['.', ' ']);
    let Some((_, ext)) = name.rsplit_once('.') else { return Opens::Shown };
    let runs = |e: &str| e.eq_ignore_ascii_case(ext);
    let by_name = std::env::var("PATHEXT").unwrap_or_default();
    if RUNS.iter().any(|e| runs(e)) || by_name.split(';').any(|e| runs(e.trim().trim_start_matches('.'))) {
        Opens::AsText
    } else {
        Opens::Shown
    }
}

/// Opens a file PUNI has written, for reading. A script is shown in Notepad:
/// it may be a program nobody has looked at yet.
pub fn open_file(path: &str) {
    if how_to_open(path) == Opens::Shown {
        return open(path);
    }
    let windows = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
    let notepad = std::path::Path::new(&windows).join("System32").join("notepad.exe");
    if std::process::Command::new(notepad).arg(path).spawn().is_err() {
        reveal(path);
    }
}

/// Ctrl+V went down since the last call (`was` keeps the state between calls).
/// egui hands over pasted text and pictures itself, but nothing at all when
/// only files were copied in Explorer: the keys are read from Windows then.
pub fn paste_keys_pressed(was: &mut bool) -> bool {
    #[cfg(windows)]
    {
        #[link(name = "user32")]
        extern "system" {
            fn GetAsyncKeyState(key: i32) -> i16;
        }
        const VK_CONTROL: i32 = 0x11;
        const VK_V: i32 = 0x56;
        // SAFETY: reads the keyboard state, no pointers.
        let down = unsafe { GetAsyncKeyState(VK_CONTROL) < 0 && GetAsyncKeyState(VK_V) < 0 };
        let pressed = down && !*was;
        *was = down;
        pressed
    }
    #[cfg(not(windows))]
    {
        let _ = was;
        false
    }
}

/// The files copied in Explorer (the clipboard's file list), if any.
pub fn clipboard_files() -> Vec<String> {
    #[cfg(windows)]
    {
        #[link(name = "user32")]
        extern "system" {
            fn OpenClipboard(owner: isize) -> i32;
            fn CloseClipboard() -> i32;
            fn IsClipboardFormatAvailable(format: u32) -> i32;
            fn GetClipboardData(format: u32) -> isize;
        }
        #[link(name = "shell32")]
        extern "system" {
            fn DragQueryFileW(drop: isize, index: u32, file: *mut u16, len: u32) -> u32;
        }
        const CF_HDROP: u32 = 15;
        let mut out = Vec::new();
        // SAFETY: the clipboard is opened and closed here; the HDROP handle is
        // only used while it is open, and every buffer is as long as it says.
        unsafe {
            if IsClipboardFormatAvailable(CF_HDROP) == 0 || OpenClipboard(0) == 0 {
                return out;
            }
            let drop = GetClipboardData(CF_HDROP);
            if drop != 0 {
                let count = DragQueryFileW(drop, u32::MAX, std::ptr::null_mut(), 0);
                for i in 0..count.min(64) {
                    let len = DragQueryFileW(drop, i, std::ptr::null_mut(), 0);
                    let mut buf = vec![0u16; len as usize + 1];
                    let got = DragQueryFileW(drop, i, buf.as_mut_ptr(), buf.len() as u32);
                    if got > 0 {
                        out.push(String::from_utf16_lossy(&buf[..got as usize]));
                    }
                }
            }
            CloseClipboard();
        }
        out.retain(|p| std::path::Path::new(p).is_file());
        out
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// Writes a picture pasted from the clipboard as a PNG file.
pub fn save_png(path: &std::path::Path, image: &eframe::egui::ColorImage) -> Result<(), String> {
    let [w, h] = image.resolution();
    let mut rgba = Vec::with_capacity(w * h * 4);
    for p in image.pixels() {
        rgba.extend_from_slice(&p.to_srgba_unmultiplied());
    }
    // Some programs put pictures with an empty alpha channel on the clipboard:
    // they are meant to be opaque, not invisible.
    if rgba.chunks_exact(4).all(|p| p[3] == 0) {
        rgba.chunks_exact_mut(4).for_each(|p| p[3] = 255);
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    image::save_buffer(path, &rgba, w as u32, h as u32, image::ExtendedColorType::Rgba8).map_err(|e| e.to_string())
}

/// Decode a picture file (JPEG, PNG, GIF, BMP, TIFF) with Windows' own GDI+
/// into RGBA pixels, so the exe needs no image decoders of its own.
/// Returns (width, height, pixels).
pub fn load_image_rgba(path: &str) -> Option<(u32, u32, Vec<u8>)> {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::Graphics::GdiPlus::*;
        const PIXEL_FORMAT_32BPP_ARGB: i32 = 0x0026_200A;
        let input = GdiplusStartupInput { GdiplusVersion: 1, DebugEventCallback: 0, SuppressBackgroundThread: 0, SuppressExternalCodecs: 0 };
        let mut token = 0usize;
        if GdiplusStartup(&mut token, &input, std::ptr::null_mut()) != 0 {
            return None;
        }
        let mut out = None;
        let mut bmp: *mut GpBitmap = std::ptr::null_mut();
        if GdipCreateBitmapFromFile(win::wide(path).as_ptr(), &mut bmp) == 0 && !bmp.is_null() {
            let (mut w, mut h) = (0u32, 0u32);
            GdipGetImageWidth(bmp as *mut GpImage, &mut w);
            GdipGetImageHeight(bmp as *mut GpImage, &mut h);
            let rect = Rect { X: 0, Y: 0, Width: w as i32, Height: h as i32 };
            let mut data = BitmapData::default();
            if w > 0 && h > 0 && GdipBitmapLockBits(bmp, &rect, ImageLockModeRead as u32, PIXEL_FORMAT_32BPP_ARGB, &mut data) == 0 {
                let mut rgba = Vec::with_capacity((w * h * 4) as usize);
                for y in 0..h as isize {
                    let row = (data.Scan0 as *const u8).offset(y * data.Stride as isize);
                    for x in 0..w as usize {
                        let px = std::slice::from_raw_parts(row.add(x * 4), 4);
                        // GDI+ gives BGRA in memory.
                        rgba.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
                    }
                }
                GdipBitmapUnlockBits(bmp, &mut data);
                out = Some((w, h, rgba));
            }
            GdipDisposeImage(bmp as *mut GpImage);
        }
        GdiplusShutdown(token);
        out
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        None
    }
}

/// Match the native title bar to the app's theme: a dark caption in dark
/// mode (Windows 10 2004 and later) and, on Windows 11, rounded corners, a
/// hairline border and the app's own surface and text colours. Systems that do
/// not know an attribute ignore it.
#[cfg(windows)]
pub fn style_title_bar(hwnd: isize, dark: bool, caption: [u8; 3], text: [u8; 3], border: [u8; 3]) {
    use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
    const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
    const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
    const DWMWA_BORDER_COLOR: u32 = 34;
    const DWMWA_CAPTION_COLOR: u32 = 35;
    const DWMWA_TEXT_COLOR: u32 = 36;
    const DWMWCP_ROUND: u32 = 2;
    let colorref = |c: [u8; 3]| c[0] as u32 | (c[1] as u32) << 8 | (c[2] as u32) << 16;
    let h = hwnd as windows_sys::Win32::Foundation::HWND;
    let dark = dark as i32;
    let round = DWMWCP_ROUND;
    let (cap, txt, brd) = (colorref(caption), colorref(text), colorref(border));
    unsafe {
        DwmSetWindowAttribute(h, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const i32 as *const _, 4);
        DwmSetWindowAttribute(h, DWMWA_WINDOW_CORNER_PREFERENCE, &round as *const u32 as *const _, 4);
        DwmSetWindowAttribute(h, DWMWA_BORDER_COLOR, &brd as *const u32 as *const _, 4);
        DwmSetWindowAttribute(h, DWMWA_CAPTION_COLOR, &cap as *const u32 as *const _, 4);
        DwmSetWindowAttribute(h, DWMWA_TEXT_COLOR, &txt as *const u32 as *const _, 4);
    }
}

#[cfg(not(windows))]
pub fn style_title_bar(_hwnd: isize, _dark: bool, _caption: [u8; 3], _text: [u8; 3], _border: [u8; 3]) {}

/// Whether Windows shows animations (Settings → Accessibility → Visual
/// effects → Animation effects). When it is off, PUNI keeps its motion to
/// the least: no sweeps, slides or fades, only what changes state.
#[cfg(windows)]
pub fn animations_on() -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SystemParametersInfoW, SPI_GETCLIENTAREAANIMATION};
    let mut on: i32 = 1;
    let ok = unsafe { SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, &mut on as *mut i32 as *mut _, 0) };
    ok == 0 || on != 0
}

#[cfg(not(windows))]
pub fn animations_on() -> bool {
    true
}

/// Keep the window's own drawing out of its child windows (the island's
/// settings window is one), so they are not painted over.
#[cfg(windows)]
pub fn clip_children(hwnd: isize) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowLongPtrW, SetWindowLongPtrW, GWL_STYLE, WS_CLIPCHILDREN};
    let h = hwnd as windows_sys::Win32::Foundation::HWND;
    unsafe {
        let style = GetWindowLongPtrW(h, GWL_STYLE);
        SetWindowLongPtrW(h, GWL_STYLE, style | WS_CLIPCHILDREN as isize);
    }
}

#[cfg(not(windows))]
pub fn clip_children(_hwnd: isize) {}

/// Before the window closes: hand back child windows that belong to other
/// processes (the island's embedded settings), hidden and parentless.
/// Destroying our window would destroy them too, and the island's windowing
/// code panics when its window disappears under it.
#[cfg(windows)]
pub fn release_foreign_children(hwnd: isize) {
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{EnumChildWindows, GetWindowThreadProcessId, SetParent, ShowWindow, SW_HIDE};
    unsafe extern "system" fn visit(child: HWND, _: LPARAM) -> i32 {
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(child, &mut pid) };
        if pid != 0 && pid != std::process::id() {
            unsafe {
                ShowWindow(child, SW_HIDE);
                SetParent(child, std::ptr::null_mut());
            }
        }
        1
    }
    if hwnd != 0 {
        unsafe { EnumChildWindows(hwnd as HWND, Some(visit), 0) };
    }
}

#[cfg(not(windows))]
pub fn release_foreign_children(_hwnd: isize) {}

#[cfg(test)]
mod open_tests {
    use super::{how_to_open, Opens};

    /// "Open" on the card of an edited file is for reading it.
    #[test]
    fn a_script_is_opened_as_text() {
        for path in [r"C:\a\don-dep.bat", "A.CMD", "web/app.js", "tool.py", "z.sh", "r.reg", "b.bat.", "b.bat ", "x.HTA", "a.b.vbs", r"C:\có dấu\cài đặt.ps1", "go.exe", "site.url"] {
            assert_eq!(how_to_open(path), Opens::AsText, "{path}");
        }
        for path in ["page.html", "note.md", r"C:\x\table.xlsx", "ảnh.png", "Makefile", r"C:\my.bat\readme", "a.json", "main.rs", ""] {
            assert_eq!(how_to_open(path), Opens::Shown, "{path}");
        }
    }
}

#[cfg(all(test, windows))]
mod shortcut_tests {
    #[test]
    fn start_menu_shortcut_is_written_under_appdata() {
        let dir = std::env::temp_dir().join(format!("puni-lnk-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Microsoft").join("Windows").join("Start Menu").join("Programs")).unwrap();
        std::env::set_var("APPDATA", &dir);
        super::ensure_start_menu_shortcut();
        let lnk = dir.join("Microsoft").join("Windows").join("Start Menu").join("Programs").join("PUNI.lnk");
        // The marker is written once the link is saved.
        let marker = lnk.with_file_name("PUNI.lnk.target");
        for _ in 0..50 {
            if marker.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let bytes = std::fs::read(&lnk).expect("PUNI.lnk was not written");
        // Shell link header: size 0x4C and the link CLSID.
        assert_eq!(&bytes[..4], &[0x4C, 0, 0, 0]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_pasted_picture_is_saved_as_png() {
        use eframe::egui::{Color32, ColorImage};
        let dir = std::env::temp_dir().join(format!("puni-paste-{}", std::process::id()));
        let path = dir.join("pasted.png");
        let mut img = ColorImage::new([3, 2], vec![Color32::from_rgba_unmultiplied(10, 20, 30, 255); 6]);
        img.pixels_mut()[0] = Color32::from_rgb(255, 0, 0);
        super::save_png(&path, &img).unwrap();
        let back = image::open(&path).unwrap().into_rgba8();
        assert_eq!(back.dimensions(), (3, 2));
        assert_eq!(back.get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert_eq!(back.get_pixel(2, 1).0, [10, 20, 30, 255]);
        // A picture whose alpha channel is empty is meant to be seen.
        let clear = ColorImage::new([2, 2], vec![Color32::TRANSPARENT; 4]);
        super::save_png(&path, &clear).unwrap();
        assert!(image::open(&path).unwrap().into_rgba8().pixels().all(|p| p.0[3] == 255));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
