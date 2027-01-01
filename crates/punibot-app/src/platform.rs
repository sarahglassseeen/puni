//! Windows integration: single instance, start with Windows, opening links.
//! Other platforms get no-op fallbacks so the crate still builds there.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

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
    use windows_sys::Win32::Foundation::{CloseHandle, DuplicateHandle, GetLastError, LocalFree, DUPLICATE_SAME_ACCESS, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_SUCCESS, HANDLE};
    use windows_sys::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
    use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
        KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ,
    };
    use windows_sys::Win32::System::Threading::{
        CreateEventW, CreateMutexW, GetCurrentProcess, OpenEventW, SetEvent, WaitForSingleObject, EVENT_MODIFY_STATE, INFINITE,
    };
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{AllowSetForegroundWindow, FindWindowExW, IsWindowVisible, ASFW_ANY, SW_SHOWNORMAL};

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

        /// PUNI is started again while the one that was quit still ends: its window is
        /// gone, then the guard of the window, then what it had to put right.
        #[test]
        fn a_start_waits_for_the_one_that_ends() {
            use std::time::{Duration, Instant};
            let name = |what: &str| format!("Local\\puni-test-end-{what}-{}", std::process::id());
            let (mutex, event) = (name("m"), name("e"));
            let wait = |ms: u64, runs: bool| super::super::once_it_has_gone(&mutex, &event, Duration::from_millis(ms), || runs);
            let Acquire::First(first) = acquire(&mutex, &event) else { panic!("nothing runs yet") };
            let second = first.twin();
            // It runs, or takes longer than anybody waits: it is left alone.
            let began = Instant::now();
            assert!(wait(60_000, true).is_none() && began.elapsed() < Duration::from_secs(30));
            assert!(wait(250, false).is_none());
            drop(first);
            assert!(matches!(acquire(&mutex, &event), Acquire::AlreadyRunning));
            let ends = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                drop(second);
            });
            let guard = wait(60_000, false);
            assert!(guard.is_some() && matches!(acquire(&mutex, &event), Acquire::AlreadyRunning));
            drop(guard);
            ends.join().unwrap();
            assert!(matches!(acquire(&mutex, &event), Acquire::First(_)));
        }
    }

    impl InstanceGuard {
        /// A second hold on the same, for what PUNI has to put right once its window
        /// and the first one are gone: nobody starts on its data before that is done.
        pub fn twin(&self) -> Option<InstanceGuard> {
            let mut mutex: HANDLE = std::ptr::null_mut();
            let made = unsafe { DuplicateHandle(GetCurrentProcess(), self.mutex, GetCurrentProcess(), &mut mutex, 0, 0, DUPLICATE_SAME_ACCESS) } != 0;
            made.then(|| InstanceGuard { mutex, event: std::ptr::null_mut() })
        }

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

    /// Whether the window of a PUNI is to be seen, also minimized. (By its class too:
    /// an open folder of that name is none.)
    pub fn window_is_up() -> bool {
        let (class, title) = (wide("Window Class"), wide("PUNI"));
        let mut window = std::ptr::null_mut();
        loop {
            window = unsafe { FindWindowExW(std::ptr::null_mut(), window, class.as_ptr(), title.as_ptr()) };
            if window.is_null() {
                return false;
            }
            if unsafe { IsWindowVisible(window) } != 0 {
                return true;
            }
        }
    }

    const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
    /// Where Windows notes what was switched off in Task Manager or in its Settings.
    const APPROVED_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\Run";
    const VALUE_NAME: &str = "punibot";

    fn open_key(path: &str, access: u32) -> Option<HKEY> {
        let mut key: HKEY = std::ptr::null_mut();
        let r = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, wide(path).as_ptr(), 0, access, &mut key) };
        (r == ERROR_SUCCESS).then_some(key)
    }

    /// Windows' own note on PUNI, if there is one.
    pub fn startup_note() -> Option<Vec<u8>> {
        let key = open_key(APPROVED_KEY, KEY_QUERY_VALUE)?;
        let mut note = vec![0u8; 64];
        let mut len = note.len() as u32;
        let r = unsafe {
            let r = RegQueryValueExW(key, wide(VALUE_NAME).as_ptr(), std::ptr::null(), std::ptr::null_mut(), note.as_mut_ptr(), &mut len);
            RegCloseKey(key);
            r
        };
        note.truncate(len as usize);
        (r == ERROR_SUCCESS).then_some(note)
    }

    pub fn forget_startup_note() {
        if let Some(key) = open_key(APPROVED_KEY, KEY_SET_VALUE) {
            unsafe {
                RegDeleteValueW(key, wide(VALUE_NAME).as_ptr());
                RegCloseKey(key);
            }
        }
    }

    pub fn autostart_command() -> Option<String> {
        let key = open_key(RUN_KEY, KEY_QUERY_VALUE)?;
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
        let key = open_key(RUN_KEY, KEY_SET_VALUE).ok_or("Cannot open the Windows Run registry key")?;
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
pub use win::{acquire, reveal, signal_existing, window_is_up, Acquire, InstanceGuard};

#[cfg(not(windows))]
mod fallback {
    pub fn reveal(_path: &str) {}
    pub struct InstanceGuard;
    impl InstanceGuard {
        pub fn listen(&self, _on_show: impl Fn() + Send + 'static) {}
        pub fn twin(&self) -> Option<InstanceGuard> {
            None
        }
    }
    pub fn window_is_up() -> bool {
        false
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
pub use fallback::{reveal, acquire, signal_existing, window_is_up, Acquire, InstanceGuard};

/// Another PUNI holds our data folder: it is asked to show its window. One that was
/// just quit has none any more (`runs`) and may need a moment to end, so this start
/// waits for that instead of coming to nothing. `None`: it runs, or is still there
/// after `limit`; it is never ended.
pub fn once_it_has_gone(mutex_name: &str, event_name: &str, limit: Duration, runs: impl Fn() -> bool) -> Option<InstanceGuard> {
    signal_existing(event_name);
    let began = Instant::now();
    loop {
        if let Acquire::First(guard) = acquire(mutex_name, event_name) {
            return Some(guard);
        }
        if runs() || began.elapsed() >= limit {
            return None;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The command Windows runs at sign-in: this exe, started hidden in the tray.
pub fn autostart_target() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    Some(format!("\"{}\" --minimized", exe.display()))
}

/// Whether PUNI really starts with Windows: it is entered there, and was not
/// switched off in Task Manager since.
pub fn autostart_enabled() -> bool {
    #[cfg(windows)]
    {
        win::autostart_command().is_some() && !win::startup_note().is_some_and(|note| switched_off(&note))
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// What Windows writes in `StartupApproved` begins with an even number while the
/// program may start, and with an odd one once it was switched off there.
#[cfg_attr(not(windows), allow(dead_code))]
fn switched_off(note: &[u8]) -> bool {
    note.first().is_some_and(|first| first % 2 == 1)
}

/// The owner's own click on the switch, so it also counts against one that was
/// switched off in Windows before.
pub fn set_autostart(enabled: bool) -> Result<(), String> {
    #[cfg(windows)]
    {
        if enabled {
            enter_autostart()?;
            win::forget_startup_note();
            Ok(())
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

/// Has PUNI start with Windows, as at its first launch: nobody has clicked, so
/// what was switched off in Windows stays off.
pub fn enter_autostart() -> Result<(), String> {
    #[cfg(windows)]
    {
        let cmd = autostart_target().ok_or("Cannot find the program path")?;
        win::set_autostart_command(Some(&cmd))
    }
    #[cfg(not(windows))]
    {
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

/// Opens a file or folder PUNI knows with its default program. Addresses go
/// through `open_url`.
pub fn open(target: &str) {
    #[cfg(windows)]
    win::shell_open(target);
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("xdg-open").arg(target).spawn();
    }
}

/// Opens a web address in the browser, and nothing else. What a server, a
/// plugin or a registry calls an address can be a program, a network share or
/// any registered protocol, and `open` would start that.
pub fn open_url(address: &str) {
    open_web(address, open);
}

fn open_web(address: &str, open: impl FnOnce(&str)) {
    match punibot_core::mcp_oauth::web_address(address) {
        Some(url) => open(url.as_str()),
        None => eprintln!("not opened, no web address: {:?}", address.chars().take(200).collect::<String>()),
    }
}

/// Where the file of a card in a chat is.
#[derive(Debug, PartialEq, Eq)]
pub enum Place {
    /// On a drive of this PC (which may lead to a server).
    Here,
    /// On another machine, by its name.
    Machine(String),
    /// A device of Windows: no file anybody attached.
    Device,
}

/// Only a look at `\\server\share\…`, to see whether it is there, has Windows sign
/// in to that server with the owner's account, and the path may come from the
/// text of an answer. So its spelling alone says where it leads.
pub fn place_of(path: &str) -> Place {
    let p = path.trim().replace('/', "\\");
    let machine = |rest: &str| rest.split('\\').find(|n| !n.is_empty()).map_or(Place::Device, |n| Place::Machine(n.to_string()));
    // Behind these Windows takes the path as it is: `\\?\C:\…`, `\\?\UNC\server\…`.
    // (With `..` it can lead out of the drive again.)
    match [r"\\?\", r"\\.\", r"\??\"].iter().find_map(|k| p.strip_prefix(k)) {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') && !rest.contains("..") => Place::Here,
        Some(rest) if rest.get(..4).is_some_and(|k| k.eq_ignore_ascii_case(r"UNC\")) => machine(&rest[4..]),
        Some(_) => Place::Device,
        None => p.strip_prefix(r"\\").map_or(Place::Here, machine),
    }
}

/// Whether the files on the cards of a chat are still there. The cards are drawn
/// in every frame, and a look at a drive whose server is away takes half a
/// minute: threads look, and the window goes by what they said last.
pub struct Looks {
    look: fn(&Path) -> bool,
    /// How long an answer counts.
    again: Duration,
    state: Mutex<Looked>,
}

struct Looked {
    /// By path: whether it was there, and when that was.
    known: BTreeMap<String, (bool, Instant)>,
    /// What is to be looked at, by drive: each has a thread while it is in here,
    /// so one that does not answer keeps only its own files waiting.
    asked: BTreeMap<Option<char>, Vec<String>>,
}

pub static FILES: Looks = Looks::new(Path::exists, Duration::from_secs(5));

impl Looks {
    const fn new(look: fn(&Path) -> bool, again: Duration) -> Self {
        Self { look, again, state: Mutex::new(Looked { known: BTreeMap::new(), asked: BTreeMap::new() }) }
    }

    fn state(&self) -> MutexGuard<'_, Looked> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Whether the file is there as far as is known: yes until somebody has
    /// looked. `seen`: its card is on the screen, so it is looked for again now
    /// and then. Never waits.
    pub fn there(&'static self, path: &str, seen: bool, ctx: &eframe::egui::Context) -> bool {
        let mut all = self.state();
        let known = all.known.get(path).copied();
        if seen && known.is_none_or(|(_, at)| at.elapsed() >= self.again) {
            let drive = path.split_once(':').and_then(|(d, _)| d.chars().last()).map(|c| c.to_ascii_lowercase());
            let idle = !all.asked.contains_key(&drive);
            let waiting = all.asked.entry(drive).or_default();
            if !waiting.iter().any(|p| p == path) {
                waiting.push(path.to_string());
            }
            if idle {
                let ctx = ctx.clone();
                if std::thread::Builder::new().name("puni-look".into()).spawn(move || self.work(drive, &ctx)).is_err() {
                    all.asked.remove(&drive);
                }
            }
        }
        known.is_none_or(|(there, _)| there)
    }

    /// The thread of a drive: looks until nobody asks any more.
    fn work(&self, drive: Option<char>, ctx: &eframe::egui::Context) {
        loop {
            let mut all = self.state();
            let next = all.asked.get(&drive).and_then(|w| w.first()).cloned();
            let Some(path) = next else {
                all.asked.remove(&drive);
                return;
            };
            drop(all);
            let there = (self.look)(Path::new(&path));
            let mut all = self.state();
            if let Some(waiting) = all.asked.get_mut(&drive) {
                waiting.retain(|p| *p != path);
            }
            if all.known.len() >= 500 {
                all.known.clear();
            }
            let shown = all.known.insert(path, (there, Instant::now())).is_none_or(|(before, _)| before);
            drop(all);
            if shown != there {
                ctx.request_repaint();
            }
        }
    }

    /// Whether anybody has looked for `path`, or is about to.
    #[cfg(test)]
    pub fn was_asked(&self, path: &str) -> bool {
        let all = self.state();
        all.known.contains_key(path) || all.asked.values().flatten().any(|p| p == path)
    }
}

/// Which of `files` are there, after a click that has to know: the window waits
/// for it, but no longer than `wait`. What has not answered by then (its server
/// is away) counts as there.
pub fn there_within(files: &[String], wait: Duration) -> Vec<bool> {
    let (tx, rx) = std::sync::mpsc::channel();
    for (i, file) in files.iter().cloned().enumerate() {
        let tx = tx.clone();
        std::thread::spawn(move || tx.send((i, Path::new(&file).exists())));
    }
    drop(tx);
    let (mut there, end) = (vec![true; files.len()], Instant::now() + wait);
    while let Ok((i, yes)) = rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
        there[i] = yes;
    }
    there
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

/// The longest side of a background picture: more than any window shows of it.
pub const BACKGROUND_SIDE: usize = 4096;

/// Width, height and the points as RGBA.
pub type Picture = (u32, u32, Vec<u8>);

/// Decode a picture file (JPEG, PNG, GIF, BMP, TIFF) with Windows' own GDI+
/// into RGBA pixels, so the exe needs no image decoders of its own but the one
/// for WebP that the mascot's art brings along. A photo stands upright. No side
/// is longer than `limit`: egui ends the program over a picture larger than the
/// graphics card takes.
pub fn load_image_rgba(path: &str, limit: u32) -> Option<Picture> {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::Graphics::GdiPlus::*;
        // (GDI+ works on these points: they stay until its bitmap is gone.)
        let webp = webp_points(path);
        let input = GdiplusStartupInput { GdiplusVersion: 1, DebugEventCallback: 0, SuppressBackgroundThread: 0, SuppressExternalCodecs: 0 };
        let mut token = 0usize;
        if GdiplusStartup(&mut token, &input, std::ptr::null_mut()) != 0 {
            return None;
        }
        let mut out = None;
        let mut bmp: *mut GpBitmap = std::ptr::null_mut();
        let opened = match &webp {
            Some((w, h, points)) => GdipCreateBitmapFromScan0(*w as i32, *h as i32, (*w * 4) as i32, PIXEL_FORMAT_32BPP_ARGB, points.as_ptr(), &mut bmp),
            None => GdipCreateBitmapFromFile(win::wide(path).as_ptr(), &mut bmp),
        };
        if opened == 0 && !bmp.is_null() {
            let (mut w, mut h) = (0u32, 0u32);
            GdipGetImageWidth(bmp as *mut GpImage, &mut w);
            GdipGetImageHeight(bmp as *mut GpImage, &mut h);
            if w > 0 && h > 0 && w as u64 * h as u64 <= MOST_POINTS {
                let turn = to_upright(bmp as *mut GpImage);
                out = if w.max(h) <= limit { bitmap_rgba(bmp, turn) } else { smaller_rgba(bmp, w, h, limit, turn) };
            }
            GdipDisposeImage(bmp as *mut GpImage);
        }
        GdiplusShutdown(token);
        out
    }
    #[cfg(not(windows))]
    {
        let _ = (path, limit);
        None
    }
}

#[cfg(windows)]
const PIXEL_FORMAT_32BPP_ARGB: i32 = 0x0026_200A;

/// All points of a picture are unpacked, 4 bytes for each: over a gigabyte is too much.
#[cfg(windows)]
const MOST_POINTS: u64 = 300_000_000;

/// A WebP picture (whatever its file is called), upright, with its points as GDI+
/// has them: blue first. GDI+ itself does not know the format.
#[cfg(windows)]
fn webp_points(path: &str) -> Option<Picture> {
    use image::ImageDecoder;
    let reader = image::ImageReader::open(path).ok()?.with_guessed_format().ok()?;
    if reader.format() != Some(image::ImageFormat::WebP) {
        return None;
    }
    let mut decoder = reader.into_decoder().ok()?;
    let (w, h) = decoder.dimensions();
    if w as u64 * h as u64 > MOST_POINTS {
        return None;
    }
    let turn = decoder.orientation().unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut picture = image::DynamicImage::from_decoder(decoder).ok()?;
    picture.apply_orientation(turn);
    let mut points = picture.into_rgba8();
    points.pixels_mut().for_each(|p| p.0.swap(0, 2));
    let (w, h) = points.dimensions();
    Some((w, h, points.into_raw()))
}

/// How a photo has to be turned: a phone stores it as its sensor saw it, and
/// beside it how it was held (the EXIF orientation).
#[cfg(windows)]
unsafe fn to_upright(image: *mut windows_sys::Win32::Graphics::GdiPlus::GpImage) -> windows_sys::Win32::Graphics::GdiPlus::RotateFlipType {
    use windows_sys::Win32::Graphics::GdiPlus::*;
    const ORIENTATION: u32 = 0x0112;
    unsafe {
        let mut size = 0u32;
        if GdipGetPropertyItemSize(image, ORIENTATION, &mut size) != 0 || (size as usize) < std::mem::size_of::<PropertyItem>() {
            return RotateNoneFlipNone;
        }
        // (In eights, so that the item stands where it may; its value is behind it.)
        let mut room = vec![0u64; (size as usize).div_ceil(8)];
        let item = room.as_mut_ptr() as *mut PropertyItem;
        if GdipGetPropertyItem(image, ORIENTATION, size, item) != 0 || (*item).length < 2 || (*item).value.is_null() {
            return RotateNoneFlipNone;
        }
        match ((*item).value as *const u16).read_unaligned() {
            2 => RotateNoneFlipX,
            3 => Rotate180FlipNone,
            4 => Rotate180FlipX,
            5 => Rotate90FlipX,
            6 => Rotate90FlipNone,
            7 => Rotate270FlipX,
            8 => Rotate270FlipNone,
            _ => RotateNoneFlipNone,
        }
    }
}

/// The points of a GDI+ bitmap, once it is turned.
#[cfg(windows)]
unsafe fn bitmap_rgba(bmp: *mut windows_sys::Win32::Graphics::GdiPlus::GpBitmap, turn: windows_sys::Win32::Graphics::GdiPlus::RotateFlipType) -> Option<Picture> {
    use windows_sys::Win32::Graphics::GdiPlus::*;
    unsafe {
        if turn != RotateNoneFlipNone {
            GdipImageRotateFlip(bmp as *mut GpImage, turn);
        }
        let (mut w, mut h) = (0u32, 0u32);
        GdipGetImageWidth(bmp as *mut GpImage, &mut w);
        GdipGetImageHeight(bmp as *mut GpImage, &mut h);
        let rect = Rect { X: 0, Y: 0, Width: w as i32, Height: h as i32 };
        let mut data = BitmapData::default();
        if GdipBitmapLockBits(bmp, &rect, ImageLockModeRead as u32, PIXEL_FORMAT_32BPP_ARGB, &mut data) != 0 {
            return None;
        }
        let mut rgba = Vec::with_capacity(w as usize * h as usize * 4);
        for y in 0..h as isize {
            let row = (data.Scan0 as *const u8).offset(y * data.Stride as isize);
            for x in 0..w as usize {
                let px = std::slice::from_raw_parts(row.add(x * 4), 4);
                // GDI+ gives BGRA in memory.
                rgba.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
            }
        }
        GdipBitmapUnlockBits(bmp, &mut data);
        Some((w, h, rgba))
    }
}

/// The same with no side longer than `limit`: GDI+ draws the picture into a
/// small one, so all its points are never held here. Of a panorama or a page-long
/// screenshot only the middle shows behind the chat; what lies beyond 4 to 1 is
/// left out, or the rest would be blurred for its sake.
#[cfg(windows)]
unsafe fn smaller_rgba(
    bmp: *mut windows_sys::Win32::Graphics::GdiPlus::GpBitmap,
    w: u32,
    h: u32,
    limit: u32,
    turn: windows_sys::Win32::Graphics::GdiPlus::RotateFlipType,
) -> Option<Picture> {
    use windows_sys::Win32::Graphics::GdiPlus::*;
    let (from_w, from_h) = (w.min(h.saturating_mul(4)), h.min(w.saturating_mul(4)));
    let k = (limit as f64 / from_w.max(from_h) as f64).min(1.0);
    let side = |v: u32| ((v as f64 * k).round() as u32).clamp(1, limit.max(1));
    let (to_w, to_h) = (side(from_w), side(from_h));
    unsafe {
        let mut small: *mut GpBitmap = std::ptr::null_mut();
        if GdipCreateBitmapFromScan0(to_w as i32, to_h as i32, 0, PIXEL_FORMAT_32BPP_ARGB, std::ptr::null(), &mut small) != 0 || small.is_null() {
            return None;
        }
        let mut out = None;
        let mut pen: *mut GpGraphics = std::ptr::null_mut();
        if GdipGetImageGraphicsContext(small as *mut GpImage, &mut pen) == 0 && !pen.is_null() {
            GdipSetInterpolationMode(pen, InterpolationModeHighQualityBilinear);
            GdipSetPixelOffsetMode(pen, PixelOffsetModeHalf);
            let (x, y) = ((w - from_w) / 2, (h - from_h) / 2);
            let drawn = GdipDrawImageRectRectI(
                pen,
                bmp as *mut GpImage,
                0,
                0,
                to_w as i32,
                to_h as i32,
                x as i32,
                y as i32,
                from_w as i32,
                from_h as i32,
                UnitPixel,
                std::ptr::null(),
                0,
                std::ptr::null_mut(),
            );
            GdipDeleteGraphics(pen);
            if drawn == 0 {
                out = bitmap_rgba(small, turn);
            }
        }
        GdipDisposeImage(small as *mut GpImage);
        out
    }
}

/// Reads the background picture on a thread of its own: a look at a drive whose
/// server is away takes half a minute, and the window waits for nothing. One that
/// could not be read is tried again, since its drive may be back.
pub struct PictureReader {
    read: fn(&str, u32) -> Option<Picture>,
    /// How long after a try that failed.
    again: Duration,
    path: String,
    failed: Option<Instant>,
    reading: Option<std::sync::mpsc::Receiver<Option<Picture>>>,
}

impl Default for PictureReader {
    fn default() -> Self {
        Self::new(load_image_rgba, Duration::from_secs(30))
    }
}

impl PictureReader {
    fn new(read: fn(&str, u32) -> Option<Picture>, again: Duration) -> Self {
        Self { read, again, path: String::new(), failed: None, reading: None }
    }

    /// Asked in every frame while `path` is to be read: the picture, or `Some(None)`
    /// when it could not be read, each once; `None` while there is nothing new.
    /// `at_once`: it has just been chosen, or its drive may just have come back.
    pub fn look(&mut self, path: &str, limit: u32, at_once: bool, ctx: &eframe::egui::Context) -> Option<Option<Picture>> {
        if self.path != path {
            self.path = path.to_string();
            (self.failed, self.reading) = (None, None);
        }
        if let Some(reading) = &self.reading {
            let got = match reading.try_recv() {
                Err(std::sync::mpsc::TryRecvError::Empty) => return None,
                got => got.ok().flatten(),
            };
            self.reading = None;
            self.failed = got.is_none().then(Instant::now);
            return Some(got);
        }
        if at_once || self.waits_for().is_none() {
            let (tx, rx) = std::sync::mpsc::channel();
            let (read, path, ctx) = (self.read, path.to_string(), ctx.clone());
            let work = move || {
                let _ = tx.send(read(&path, limit));
                ctx.request_repaint();
            };
            match std::thread::Builder::new().name("puni-picture".into()).spawn(work) {
                Ok(_) => self.reading = Some(rx),
                Err(_) => self.failed = Some(Instant::now()),
            }
        }
        None
    }

    /// How long until it is tried again after a failure.
    pub fn waits_for(&self) -> Option<Duration> {
        self.failed.map(|at| self.again.saturating_sub(at.elapsed())).filter(|rest| self.reading.is_none() && !rest.is_zero())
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

/// The edges of a rectangle on the screen, in pixels: left, top, right, bottom.
type Edges = [i32; 4];

/// `r` moved, and where it has to be made smaller, so that it lies in `area`.
fn fit_into(r: Edges, area: Edges) -> Edges {
    let side = |from: i32, to: i32, low: i32, high: i32| {
        let long = to.saturating_sub(from).min(high - low);
        let from = from.min(high - long).max(low);
        (from, from + long)
    };
    let (left, right) = side(r[0], r[2], area[0], area[2]);
    let (top, bottom) = side(r[1], r[3], area[1], area[3]);
    [left, top, right, bottom]
}

#[cfg(windows)]
fn edges(r: &windows_sys::Win32::Foundation::RECT) -> Edges {
    [r.left, r.top, r.right, r.bottom]
}

/// Of a screen: all of it, and what the taskbar leaves of it.
#[cfg(windows)]
fn screen_of(monitor: windows_sys::Win32::Graphics::Gdi::HMONITOR) -> Option<(Edges, Edges)> {
    use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITORINFO};
    let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    (unsafe { GetMonitorInfoW(monitor, &mut info) } != 0).then(|| (edges(&info.rcMonitor), edges(&info.rcWork)))
}

/// Puts the window where it stood when PUNI ended (`saved`), if there still is a
/// screen; else it stays where Windows opened it. All of it is above the taskbar
/// in both cases: on a small or enlarged screen the composer lay under that.
/// (Not maximized here: see [`maximize_unseen`].)
#[cfg(windows)]
pub fn place_window(hwnd: isize, saved: Option<crate::prefs::WindowPlace>) {
    use windows_sys::Win32::Foundation::{HWND, RECT};
    use windows_sys::Win32::Graphics::Gdi::{MonitorFromRect, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTONULL};
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowRect, IsIconic, IsZoomed, SetWindowPos, SWP_NOACTIVATE, SWP_NOZORDER};
    // Windows draws a window this much smaller at its sides and below.
    const RIM: i32 = 8;
    let h = hwnd as HWND;
    unsafe {
        let mut now = RECT::default();
        if hwnd == 0 || IsZoomed(h) != 0 || IsIconic(h) != 0 || GetWindowRect(h, &mut now) == 0 {
            return;
        }
        let there = saved
            .map(|p| RECT { left: p.x, top: p.y, right: p.x.saturating_add(p.w), bottom: p.y.saturating_add(p.h) })
            .filter(|r| r.right > r.left && r.bottom > r.top && !MonitorFromRect(r, MONITOR_DEFAULTTONULL).is_null());
        let wanted = there.unwrap_or(now);
        let Some((_, work)) = screen_of(MonitorFromRect(&wanted, MONITOR_DEFAULTTONEAREST)) else { return };
        let put = fit_into(edges(&wanted), [work[0] - RIM, work[1], work[2] + RIM, work[3] + RIM]);
        if put != edges(&now) {
            SetWindowPos(h, std::ptr::null_mut(), put[0], put[1], put[2] - put[0], put[3] - put[1], SWP_NOZORDER | SWP_NOACTIVATE);
        }
    }
}
#[cfg(not(windows))]
pub fn place_window(_hwnd: isize, _saved: Option<crate::prefs::WindowPlace>) {}

/// Where the window stands now, for the next start, also while it is hidden. Of
/// one that is maximized or minimized: where it stands without that.
#[cfg(windows)]
pub fn window_place(hwnd: isize) -> Option<crate::prefs::WindowPlace> {
    use windows_sys::Win32::Foundation::{HWND, RECT};
    use windows_sys::Win32::Graphics::Gdi::{MonitorFromWindow, MONITOR_DEFAULTTONEAREST};
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowPlacement, GetWindowRect, IsIconic, IsZoomed, WINDOWPLACEMENT, WPF_RESTORETOMAXIMIZED};
    let h = hwnd as HWND;
    unsafe {
        let mut placed = WINDOWPLACEMENT { length: std::mem::size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
        if hwnd == 0 || GetWindowPlacement(h, &mut placed) == 0 {
            return None;
        }
        let minimized = IsIconic(h) != 0;
        let maximized = IsZoomed(h) != 0 || minimized && placed.flags & WPF_RESTORETOMAXIMIZED != 0;
        let [x, y, right, bottom] = if minimized || maximized {
            // (Counted from the corner of what the taskbar leaves.)
            let (whole, work) = screen_of(MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST))?;
            let (dx, dy) = (work[0] - whole[0], work[1] - whole[1]);
            let [left, top, right, bottom] = edges(&placed.rcNormalPosition);
            [left + dx, top + dy, right + dx, bottom + dy]
        } else {
            let mut now = RECT::default();
            if GetWindowRect(h, &mut now) == 0 {
                return None;
            }
            edges(&now)
        };
        Some(crate::prefs::WindowPlace { x, y, w: right - x, h: bottom - y, maximized })
    }
}
#[cfg(not(windows))]
pub fn window_place(_hwnd: isize) -> Option<crate::prefs::WindowPlace> {
    None
}

/// Maximizes the window. Windows shows one that is hidden for that: it is cloaked
/// meanwhile, so that it does not flash up, and hidden again.
#[cfg(windows)]
pub fn maximize_unseen(hwnd: isize) {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_CLOAK};
    use windows_sys::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE, SW_SHOWMAXIMIZED};
    if hwnd == 0 {
        return;
    }
    let (h, hidden) = (hwnd as HWND, !window_shows(hwnd));
    let cloak = |on: i32| unsafe { DwmSetWindowAttribute(h, DWMWA_CLOAK as u32, (&raw const on).cast(), std::mem::size_of::<i32>() as u32) };
    if hidden {
        cloak(1);
    }
    unsafe { ShowWindow(h, SW_SHOWMAXIMIZED) };
    if hidden {
        unsafe { ShowWindow(h, SW_HIDE) };
        cloak(0);
    }
}
#[cfg(not(windows))]
pub fn maximize_unseen(_hwnd: isize) {}

/// Whether the window is on the screen, and not only in the tray.
pub fn window_shows(hwnd: isize) -> bool {
    #[cfg(windows)]
    {
        hwnd != 0 && unsafe { windows_sys::Win32::UI::WindowsAndMessaging::IsWindowVisible(hwnd as windows_sys::Win32::Foundation::HWND) } != 0
    }
    #[cfg(not(windows))]
    {
        let _ = hwnd;
        true
    }
}

#[cfg(test)]
mod place_tests {
    use super::{fit_into, switched_off};

    /// Full HD, 1920 by 1080 with the taskbar below: until 0.7.2 the composer lay
    /// under that when the screen was enlarged.
    #[test]
    fn the_window_opens_above_the_taskbar() {
        let work = [-8, 0, 1928, 1048];
        // 100 %, 125 % and 150 %, where Windows opened them.
        assert_eq!(fit_into([182, 182, 1378, 1021], work), [182, 182, 1378, 1021]);
        assert_eq!(fit_into([104, 104, 1595, 1143], work), [104, 9, 1595, 1048]);
        assert_eq!(fit_into([104, 104, 1890, 1222], work), [104, 0, 1890, 1048]);
        // Half of the screen, as Windows lays it out, stays that.
        assert_eq!(fit_into([-7, 0, 967, 1047], work), [-7, 0, 967, 1047]);
        // A screen on the left; one that has become smaller, or was moved.
        assert_eq!(fit_into([-1900, 100, -700, 900], [-1928, 0, 8, 1048]), [-1900, 100, -700, 900]);
        assert_eq!(fit_into([1700, 900, 2900, 1700], work), [728, 248, 1928, 1048]);
        assert_eq!(fit_into([-3000, -500, 9000, 9000], work), work);
    }

    /// PUNI started in the tray and opened before its first frame: the window has
    /// never been shown then. By hand: a window comes up for it, cloaked.
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn a_window_never_shown_is_maximized_unseen() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, WS_OVERLAPPEDWINDOW};
        let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
        let none = std::ptr::null_mut();
        let h = unsafe { CreateWindowExW(0, class.as_ptr(), std::ptr::null(), WS_OVERLAPPEDWINDOW, 120, 90, 640, 480, none, none, none, std::ptr::null()) };
        assert!(!h.is_null());
        let hwnd = h as isize;
        let before = super::window_place(hwnd).unwrap();
        super::maximize_unseen(hwnd);
        let (after, shows) = (super::window_place(hwnd).unwrap(), super::window_shows(hwnd));
        unsafe { DestroyWindow(h) };
        assert!(!before.maximized && after.maximized && !shows);
        // Where it goes back to is kept.
        assert_eq!((after.x, after.y, after.w, after.h), (before.x, before.y, before.w, before.h));
    }

    /// The first byte as Windows 10 and 11 write it.
    #[test]
    fn what_was_switched_off_in_task_manager_is_off() {
        for on in [&[2u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0][..], &[6, 0, 0, 0], &[0], &[]] {
            assert!(!switched_off(on), "{on:?}");
        }
        for off in [&[3u8, 0, 0, 0, 0x4A, 0x11, 0x9C, 0x6B, 0x5E, 0x51, 0xDC, 0x01][..], &[7, 0, 0, 0], &[1]] {
            assert!(switched_off(off), "{off:?}");
        }
    }
}

#[cfg(test)]
mod look_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[test]
    fn a_path_says_where_it_leads() {
        for far in [
            r"\\server\share\a.pdf",
            "//server/share/a.pdf",
            r"\/server\share\a.pdf",
            r"\\?\UNC\server\share\a.pdf",
            r"\\?\unc\server\share\a.pdf",
            "//?/UNC/server/share/a.pdf",
            r"\\.\UNC\server\share\a.pdf",
            r"\??\UNC\server\share\a.pdf",
            r"  \\server\share\a.pdf",
        ] {
            assert_eq!(place_of(far), Place::Machine("server".into()), "{far}");
        }
        assert_eq!(place_of(r"\\10.0.0.5@8080\DavWWWRoot\a.pdf"), Place::Machine("10.0.0.5@8080".into()));
        // Some of these lead to a server too.
        for device in [r"\\?\GLOBALROOT\Device\Mup\server\share\a.pdf", r"\\.\C:\..\UNC\server\share\a.pdf", r"\\.\pipe\x", r"\\.\PhysicalDrive0", r"\\"] {
            assert_eq!(place_of(device), Place::Device, "{device}");
        }
        // (Windows reads `file:` as a name in the current folder.)
        for here in [r"C:\Users\an\Báo cáo quý 3.pdf", "D:/ảnh/a b.png", r"\\?\C:\a.txt", r"Z:\chung\bảng giá.xlsx", r"C:\a\..\b.txt", "a.pdf", "file://server/share/a.pdf", ""] {
            assert_eq!(place_of(here), Place::Here, "{here}");
        }
    }

    /// The server behind Z: is away. The window goes on, and so do the files of
    /// the other drives.
    #[test]
    fn a_drive_that_does_not_answer_keeps_nobody_waiting() {
        static AWAY: AtomicBool = AtomicBool::new(true);
        static LOOKED_AT_Z: AtomicUsize = AtomicUsize::new(0);
        fn look(path: &Path) -> bool {
            if path.starts_with("Z:") {
                LOOKED_AT_Z.fetch_add(1, Ordering::SeqCst);
                while AWAY.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            path.ends_with("there.txt")
        }
        static LOOKS: Looks = Looks::new(look, Duration::ZERO);
        let ctx = eframe::egui::Context::default();
        let until = |done: &dyn Fn() -> bool| {
            let end = Instant::now() + Duration::from_secs(30);
            while !done() {
                assert!(Instant::now() < end, "nobody has looked");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        assert!(LOOKS.there(r"Z:\gone.txt", true, &ctx) && LOOKS.there(r"C:\gone.txt", true, &ctx), "yes until somebody has looked");
        until(&|| !LOOKS.there(r"C:\gone.txt", true, &ctx) && LOOKED_AT_Z.load(Ordering::SeqCst) > 0);
        // Drawn again and again, it is still asked only once.
        assert!((0..50).all(|_| LOOKS.there(r"Z:\gone.txt", true, &ctx)) && LOOKS.there(r"C:\there.txt", true, &ctx));
        assert_eq!(LOOKED_AT_Z.load(Ordering::SeqCst), 1);
        AWAY.store(false, Ordering::SeqCst);
        until(&|| !LOOKS.there(r"Z:\gone.txt", true, &ctx));
        // A card nobody sees is not looked for.
        assert!(LOOKS.there(r"C:\far down.txt", false, &ctx) && !LOOKS.was_asked(r"C:\far down.txt"));
    }
}

#[cfg(test)]
mod open_tests {
    use super::{how_to_open, open_web, Opens};

    /// Only a web address gets as far as Windows, whoever wrote it.
    #[test]
    fn a_link_opens_a_web_page_or_nothing() {
        let handed_on = |address: &str| {
            let mut got = None;
            open_web(address, |a| got = Some(a.to_string()));
            got
        };
        for page in ["https://github.com/login/device", "https://auth.openai.com/authorize?scope=openid%20email&state=a-b_c", "http://127.0.0.1:8765/", "https://t.me/BotFather"] {
            assert_eq!(handed_on(page).as_deref(), Some(page));
        }
        for other in [
            "file:///C:/Windows/System32/calc.exe?response_type=code",
            r"\\server\share\x.exe",
            r"C:\Windows\System32\calc.exe",
            "calc.exe",
            "javascript:alert(1)",
            "ms-settings:display",
            "search-ms:query=x",
            "data:text/html,x",
            "https:foo",
            "http://user@host",
            "https://example.com/\nx",
            "",
        ] {
            assert_eq!(handed_on(other), None, "{other:?}");
        }
    }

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

#[cfg(all(test, windows))]
mod picture_tests {
    use super::*;

    /// egui ends the program over a picture larger than the graphics card takes:
    /// until 0.7.2 a panorama behind the chat did so at every start.
    #[test]
    fn a_picture_is_no_larger_than_asked() {
        let dir = std::env::temp_dir().join(format!("puni-pictures-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Dark on the left, light on the right.
        let load = |w: u32, h: u32, limit: u32| {
            let path = dir.join(format!("{w}x{h}.png"));
            let grey: Vec<u8> = (0..h).flat_map(|_| (0..w).map(move |x| if x < w / 2 { 40 } else { 200 })).collect();
            image::save_buffer(&path, &grey, w, h, image::ExtendedColorType::L8).unwrap();
            let (w, h, rgba) = load_image_rgba(&path.to_string_lossy(), limit).expect("Windows reads it");
            assert!(w <= limit && h <= limit && rgba.len() == (w * h * 4) as usize, "{w}x{h}");
            assert!(rgba[0] < 60 && rgba[rgba.len() - 4] > 180, "the two sides are where they were");
            (w, h)
        };
        assert_eq!(load(300, 200, 4096), (300, 200), "one that fits stays as it is");
        assert_eq!(load(600, 300, 200), (200, 100));
        assert_eq!(load(300, 600, 200), (100, 200));
        // Longer than any card takes: the middle, which is what shows.
        assert_eq!(load(40_000, 20, 4096), (80, 20));
        assert_eq!(load(20, 20_000, 64), (16, 64));
        // What is no picture, or is not there, is left out.
        std::fs::write(dir.join("text.webp"), "no picture").unwrap();
        assert!(load_image_rgba(&dir.join("text.webp").to_string_lossy(), 4096).is_none());
        let text = dir.join("text.png");
        std::fs::write(&text, "no picture").unwrap();
        for path in [text, dir.join("gone.png")] {
            assert!(load_image_rgba(&path.to_string_lossy(), 4096).is_none());
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Written with byte `at` changed to `to`, and read again.
    fn read_again(name: &str, bytes: &[u8], at: usize, to: u8, limit: u32) -> Picture {
        let path = std::env::temp_dir().join(format!("puni-{}-{to}-{limit}-{name}", std::process::id()));
        let mut bytes = bytes.to_vec();
        bytes[at] = to;
        std::fs::write(&path, bytes).unwrap();
        let picture = load_image_rgba(&path.to_string_lossy(), limit);
        let _ = std::fs::remove_file(path);
        picture.unwrap_or_else(|| panic!("{name} {to} {limit}"))
    }

    /// Phones store a photo as the sensor saw it, and beside it how it was held.
    #[test]
    fn a_photo_stands_upright() {
        // 16 x 8, dark on the left; the number at 49 says how to turn it.
        const JPEG: &[u8] = b"\xff\xd8\xff\xe0\x00\x10\x4a\x46\x49\x46\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00\xff\xe1\x00\x22\x45\x78\x69\x66\x00\x00\x4d\x4d\x00\x2a\x00\x00\x00\x08\x00\x01\x01\x12\x00\x03\x00\x00\x00\x01\x00\x06\x00\x00\x00\x00\x00\x00\xff\xdb\x00\x43\x00\x14\x0e\x0f\x12\x0f\x0d\x14\x12\x10\x12\x17\x15\x14\x18\x1e\x32\x21\x1e\x1c\x1c\x1e\x3d\x2c\x2e\x24\x32\x49\x40\x4c\x4b\x47\x40\x46\x45\x50\x5a\x73\x62\x50\x55\x6d\x56\x45\x46\x64\x88\x65\x6d\x77\x7b\x81\x82\x81\x4e\x60\x8d\x97\x8c\x7d\x96\x73\x7e\x81\x7c\xff\xc0\x00\x0b\x08\x00\x08\x00\x10\x01\x01\x11\x00\xff\xc4\x00\x15\x00\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x06\x07\xff\xc4\x00\x14\x10\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\xff\xda\x00\x08\x01\x01\x00\x00\x3f\x00\x38\xa0\x3f\xff\xd9";
        // Whether it stands on its end then, and is dark where it begins.
        for (how, tall, dark_first) in [(1, false, true), (2, false, false), (3, false, false), (4, false, true), (5, true, true), (6, true, true), (7, true, false), (8, true, false), (0, false, true), (99, false, true)] {
            for limit in [4096, 8] {
                let (w, h, rgba) = read_again("photo.jpg", JPEG, 49, how, limit);
                let long = limit.min(16);
                assert_eq!((w, h), if tall { (long / 2, long) } else { (long, long / 2) }, "{how}");
                let (first, last) = (rgba[0], rgba[rgba.len() - 4]);
                assert!(if dark_first { first < 90 && last > 150 } else { first > 150 && last < 90 }, "{how} {limit}: {first} {last}");
            }
        }
    }

    /// The format of most pictures on the web; GDI+ does not know it.
    #[test]
    fn a_webp_picture_is_shown() {
        // 2 x 1, red and blue; the number at 85 says how to turn it.
        const WEBP: &[u8] = b"\x52\x49\x46\x46\x54\x00\x00\x00\x57\x45\x42\x50\x56\x50\x38\x58\x0a\x00\x00\x00\x08\x00\x00\x00\x01\x00\x00\x00\x00\x00\x56\x50\x38\x4c\x14\x00\x00\x00\x2f\x01\x00\x00\x00\x0f\x30\x0a\xa7\x30\xbf\x86\xfe\xfc\x47\x0b\x32\xa2\xff\x01\x45\x58\x49\x46\x1a\x00\x00\x00\x4d\x4d\x00\x2a\x00\x00\x00\x08\x00\x01\x01\x12\x00\x03\x00\x00\x00\x01\x00\x01\x00\x00\x00\x00\x00\x00";
        // (Also under another name, as browsers save them.)
        for name in ["wall.webp", "wall.jpg"] {
            let (w, h, rgba) = read_again(name, WEBP, 85, 1, 4096);
            assert_eq!((w, h, rgba), (2, 1, vec![250, 10, 20, 255, 20, 10, 250, 255]), "{name}");
        }
        assert_eq!(read_again("wall.webp", WEBP, 85, 6, 4096), (1, 2, vec![250, 10, 20, 255, 20, 10, 250, 255]));
        assert_eq!(read_again("wall.webp", WEBP, 85, 1, 1).0, 1);
    }

    /// A picture on a drive that is not there yet (E:, in the morning) is looked for
    /// again and again, one look at a time, and shown once it is back.
    #[test]
    fn a_picture_whose_drive_comes_back_is_shown() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        static BACK: AtomicBool = AtomicBool::new(false);
        static READ: AtomicUsize = AtomicUsize::new(0);
        fn read(_: &str, limit: u32) -> Option<Picture> {
            READ.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(20));
            BACK.load(Ordering::SeqCst).then(|| (1, 1, vec![limit as u8; 4]))
        }
        let ctx = eframe::egui::Context::default();
        let end = Instant::now() + Duration::from_secs(30);
        // Frame after frame, until there is something new.
        let news = |reader: &mut PictureReader, at_once: bool| loop {
            if let Some(news) = reader.look("E:/x.png", 7, at_once, &ctx) {
                return news;
            }
            assert!(Instant::now() < end, "nothing new");
            std::thread::sleep(Duration::from_millis(1));
        };
        let mut reader = PictureReader::new(read, Duration::from_secs(3600));
        assert!(news(&mut reader, true).is_none() && READ.load(Ordering::SeqCst) == 1);
        // It waits its time, however many frames are drawn.
        for _ in 0..50 {
            assert!(reader.look("E:/x.png", 7, false, &ctx).is_none());
        }
        assert!(READ.load(Ordering::SeqCst) == 1 && reader.waits_for().is_some());
        // The window comes to the front.
        assert!(news(&mut reader, true).is_none() && READ.load(Ordering::SeqCst) == 2);
        // Or the time is over.
        reader.again = Duration::ZERO;
        BACK.store(true, Ordering::SeqCst);
        assert_eq!(news(&mut reader, false), Some((1, 1, vec![7; 4])));
        assert!(READ.load(Ordering::SeqCst) == 3 && reader.waits_for().is_none());
        // Another one is chosen: that one counts, not what is known of the first.
        reader.again = Duration::from_secs(3600);
        assert!(reader.look("E:/y.png", 7, false, &ctx).is_none() && reader.reading.is_some());
    }
}
