//! The environment commands run in, and which shells this PC has.
//!
//! Commands get the user's own environment (JAVA_HOME, proxies, GOPATH …),
//! without variables that look like secrets, plus switches that keep programs
//! from waiting for a person or drawing progress bars. PATH is read from the
//! registry again: PUNI starts with Windows and runs for days, and what was
//! installed meanwhile (also by the agent itself) would not be found.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::text_file::weigh;
use crate::config::ExecToolConfig;

/// A variable whose value must not reach a command the model wrote.
pub fn is_secret_name(name: &str) -> bool {
    let up = name.to_ascii_uppercase();
    if up.starts_with("PUNIBOT_") || up.starts_with("NANOBOT_") {
        return true;
    }
    // The name of a setting of Git (see [`with_git_settings`]).
    if up.starts_with(GIT_KEY) {
        return false;
    }
    const PARTS: &[&str] = &["KEY", "KEYS", "APIKEY", "TOKEN", "TOKENS", "SECRET", "SECRETS", "PASSWORD", "PASSWD", "PASS", "PASSPHRASE", "CREDENTIAL", "CREDENTIALS", "COOKIE", "PAT", "JWT", "AUTH", "AUTHORIZATION"];
    up.split(['_', '-', '.']).any(|p| PARTS.contains(&p)) && up != "SSH_AUTH_SOCK" || ["APIKEY", "TOKEN", "SECRET", "PASSWORD"].iter().any(|s| up.ends_with(s))
}

/// Set for every command unless the user's environment says otherwise.
const DEFAULTS: &[(&str, &str)] = &[
    ("NO_COLOR", "1"),
    ("TERM", "dumb"),
    ("PAGER", "cat"),
    ("GIT_PAGER", "cat"),
    ("GH_PAGER", "cat"),
    ("SYSTEMD_PAGER", "cat"),
    // Ask nobody: there is no one at the keyboard of this process.
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GCM_INTERACTIVE", "never"),
    ("PIP_NO_INPUT", "1"),
    ("PIP_DISABLE_PIP_VERSION_CHECK", "1"),
    ("PIP_PROGRESS_BAR", "off"),
    ("NPM_CONFIG_YES", "true"),
    ("NPM_CONFIG_FUND", "false"),
    ("NPM_CONFIG_AUDIT", "false"),
    ("NPM_CONFIG_UPDATE_NOTIFIER", "false"),
    ("CARGO_TERM_PROGRESS_WHEN", "never"),
    ("DOTNET_NOLOGO", "1"),
    // Python on Windows would read and write files in the old code page.
    ("PYTHONUTF8", "1"),
    ("PYTHONIOENCODING", "utf-8"),
    ("PYTHONUNBUFFERED", "1"),
    ("AI_AGENT", "PUNI"),
];

/// Set whatever the user has: `git commit --amend` or `git rebase --continue`
/// would open an editor and wait for it. `true` takes the message as it is.
const ALWAYS: &[(&str, &str)] = &[("GIT_EDITOR", "true"), ("GIT_SEQUENCE_EDITOR", "true")];

/// Git's way of taking settings from the environment: how many there are, and
/// for each its name and its value, numbered from 0.
const GIT_COUNT: &str = "GIT_CONFIG_COUNT";
const GIT_KEY: &str = "GIT_CONFIG_KEY_";
const GIT_VALUE: &str = "GIT_CONFIG_VALUE_";

/// Adds a setting for every Git command to `env`, beside those that are there.
pub fn set_git(env: &mut Vec<(String, String)>, key: &str, value: &str) {
    let n = env.iter().find(|(k, _)| k.eq_ignore_ascii_case(GIT_COUNT)).and_then(|(_, v)| v.parse::<usize>().ok()).unwrap_or(0);
    env.retain(|(k, _)| !k.eq_ignore_ascii_case(GIT_COUNT));
    env.extend([(GIT_COUNT.to_string(), (n + 1).to_string()), (format!("{GIT_KEY}{n}"), key.to_string()), (format!("{GIT_VALUE}{n}"), value.to_string())]);
}

/// Whether a setting of Git holds, or gets, what signs in somewhere:
/// `http.https://x/.extraheader`, `credential.helper`, `url.https://token@x/.insteadOf`.
fn signs_in(setting: &str) -> bool {
    let low = setting.to_lowercase();
    let last = low.rsplit('.').next().unwrap_or("");
    let with_name = ["http://", "https://"].iter().any(|s| low.split_once(s).is_some_and(|(_, r)| r.split('/').next().is_some_and(|host| host.contains('@'))));
    low.starts_with("credential.") || last == "extraheader" || last.ends_with("pass") || is_secret_name(last) || with_name
}

/// The user's own settings of Git without those that sign in somewhere, numbered
/// anew: with a gap in them Git ends every command.
fn with_git_settings(env: Vec<(String, String)>, allowed: impl Fn(&str) -> bool) -> Vec<(String, String)> {
    let of_git = |k: &str| [GIT_COUNT, GIT_KEY, GIT_VALUE].iter().any(|g| k.to_ascii_uppercase().starts_with(g));
    let (own, mut env): (Vec<_>, Vec<_>) = env.into_iter().partition(|(k, _)| of_git(k));
    let get = |name: &str| own.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str());
    let count = get(GIT_COUNT).and_then(|n| n.trim().parse::<usize>().ok()).unwrap_or(0);
    for n in 0..count.min(own.len()) {
        let (key, value) = (format!("{GIT_KEY}{n}"), format!("{GIT_VALUE}{n}"));
        if let (Some(k), Some(v)) = (get(&key), get(&value)) {
            if !signs_in(k) || allowed(&key) || allowed(&value) {
                set_git(&mut env, k, v);
            }
        }
    }
    env
}

/// What commands get of the variables `all`, but for the PATH.
fn passed_on(all: impl Iterator<Item = (std::ffi::OsString, std::ffi::OsString)>, ex: &ExecToolConfig) -> Vec<(String, String)> {
    let allowed = |k: &str| ex.allowed_env_keys.iter().any(|a| a.eq_ignore_ascii_case(k));
    let env = all
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .filter(|(k, _)| !k.is_empty() && !k.starts_with('='))
        .filter(|(k, _)| !is_secret_name(k) || allowed(k))
        .filter(|(k, _)| !k.eq_ignore_ascii_case("PATH"))
        .collect();
    with_git_settings(env, allowed)
}

/// The environment of a command.
pub fn build_env(ex: &ExecToolConfig) -> Vec<(String, String)> {
    let mut env = passed_on(std::env::vars_os(), ex);
    let has = |env: &[(String, String)], k: &str| env.iter().any(|(n, _)| n.eq_ignore_ascii_case(k));
    let get = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.to_string());
    let sr = get("SYSTEMROOT", r"C:\Windows");
    for (k, v) in [
        ("SYSTEMROOT", sr.clone()),
        ("WINDIR", sr.clone()),
        ("COMSPEC", format!(r"{sr}\system32\cmd.exe")),
        ("TEMP", format!(r"{sr}\Temp")),
        ("TMP", format!(r"{sr}\Temp")),
        ("PATHEXT", ".COM;.EXE;.BAT;.CMD;.VBS;.JS;.PS1".into()),
        ("OS", "Windows_NT".into()),
    ] {
        if !has(&env, k) {
            env.push((k.to_string(), v));
        }
    }
    for (k, v) in DEFAULTS {
        if !has(&env, k) {
            env.push((k.to_string(), v.to_string()));
        }
    }
    env.retain(|(k, _)| !ALWAYS.iter().any(|(a, _)| a.eq_ignore_ascii_case(k)));
    env.extend(ALWAYS.iter().map(|(k, v)| (k.to_string(), v.to_string())));
    let mut path = current_path();
    if path.is_empty() {
        path = format!(r"{sr}\system32;{sr}");
    }
    if !ex.path_prepend.trim().is_empty() {
        path = format!("{};{path}", ex.path_prepend.trim().trim_end_matches(';'));
    }
    if !ex.path_append.trim().is_empty() {
        path = format!("{};{}", path.trim_end_matches(';'), ex.path_append.trim().trim_start_matches(';'));
    }
    env.push(("PATH".into(), path));
    // (`credential.helper` without a value is a setting, too.)
    env.retain(|(k, v)| !v.is_empty() || k.starts_with(GIT_VALUE));
    // "tệp.txt", not "t\341\273\207p.txt": a name every tool takes back.
    set_git(&mut env, "core.quotepath", "false");
    env
}

/// On some PCs an empty file named `npm` lies in C:\Windows\System32.
/// PowerShell takes it for the program and opens it in the editor: no test has
/// run and nothing says so. One command is told which is meant
/// (`exec_sessions::node_tools`); for scripts and what they start the folder of
/// the real one goes in front.
fn past_empty_files(path: String, names: &[&str]) -> String {
    let dirs: Vec<&str> = path.split(';').map(|d| d.trim().trim_matches('"')).filter(|d| std::path::Path::new(d).is_absolute()).collect();
    let mut front: Vec<&str> = Vec::new();
    for n in names {
        let empty = dirs.iter().position(|d| std::fs::metadata(std::path::Path::new(d).join(n)).is_ok_and(|m| m.is_file() && m.len() == 0));
        let real = || dirs.iter().position(|d| ["cmd", "exe"].iter().any(|e| std::path::Path::new(d).join(format!("{n}.{e}")).is_file()));
        if let Some((_, r)) = empty.and_then(|e| Some((e, real()?))).filter(|(e, r)| e < r) {
            if !front.contains(&dirs[r]) {
                front.push(dirs[r]);
            }
        }
    }
    front.into_iter().map(|d| format!("{d};")).collect::<String>() + &path
}

/// PATH of this process plus what the registry has by now.
pub fn current_path() -> String {
    static CACHE: Mutex<Option<(Instant, String)>> = Mutex::new(None);
    let mut g = CACHE.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((at, p)) = g.as_ref().filter(|(at, _)| at.elapsed() < Duration::from_secs(5)) {
        let _ = at;
        return p.clone();
    }
    let mut seen: Vec<String> = Vec::new();
    let mut out: Vec<String> = Vec::new();
    let own = std::env::var("PATH").unwrap_or_default();
    for source in [own, registry_path(true), registry_path(false)] {
        for part in source.split(';').map(str::trim).filter(|p| !p.is_empty()) {
            let key = part.trim_end_matches(['\\', '/']).to_lowercase();
            if !seen.contains(&key) {
                seen.push(key);
                out.push(part.to_string());
            }
        }
    }
    let path = past_empty_files(out.join(";"), &["npm", "npx", "pnpm", "yarn"]);
    *g = Some((Instant::now(), path.clone()));
    path
}

fn registry_path(machine: bool) -> String {
    let sub = if machine { r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment" } else { "Environment" };
    registry_string(machine, sub, "Path")
}

/// A text value under HKEY_LOCAL_MACHINE.
pub fn registry_text(sub: &str, name: &str) -> Option<String> {
    Some(registry_string(true, sub, name)).filter(|s| !s.trim().is_empty())
}

#[cfg(windows)]
fn registry_string(machine: bool, sub: &str, name: &str) -> String {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let root = if machine { HKEY_LOCAL_MACHINE } else { HKEY_CURRENT_USER };
    let (sub, name) = (wide(sub), wide(name));
    // %SystemRoot% and the like are filled in by the call.
    let mut size = 0u32;
    unsafe {
        if RegGetValueW(root, sub.as_ptr(), name.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), std::ptr::null_mut(), &mut size) != 0 || size == 0 {
            return String::new();
        }
        let mut buf = vec![0u16; size as usize / 2 + 2];
        let mut size = (buf.len() * 2) as u32;
        if RegGetValueW(root, sub.as_ptr(), name.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut size) != 0 {
            return String::new();
        }
        let end = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..end])
    }
}

#[cfg(not(windows))]
fn registry_string(_machine: bool, _sub: &str, _name: &str) -> String {
    String::new()
}

/// What programs print, line by line: several may have written it, each in its
/// own code page. A line that is no UTF-8 is read in the PC's own one, unless
/// it is UTF-8 that somebody cut inside a letter (`cut -c1-40`).
pub fn decode_output(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    let (good, bad) = weigh(bytes);
    // `tree` draws its lines in the code page of DOS.
    let dos = bytes.windows(3).any(|w| w == [0xC4; 3]);
    let mut out = String::with_capacity(bytes.len() + 16);
    for line in bytes.split_inclusive(|b| *b == b'\n') {
        match std::str::from_utf8(line) {
            Ok(s) => out.push_str(s),
            Err(_) if matches!(weigh(line), (g, b) if g > b) || good > bad && only_cut(line) => out.push_str(&String::from_utf8_lossy(line)),
            Err(_) => out.push_str(&from_code_page(line, dos).unwrap_or_else(|| String::from_utf8_lossy(line).into_owned())),
        }
    }
    out
}

/// Whether all that is wrong with a line is that its first or its last letter
/// is not whole.
fn only_cut(line: &[u8]) -> bool {
    let line = line.trim_ascii_end();
    let front = line.iter().take(3).take_while(|b| (0x80..0xC0).contains(*b)).count();
    std::str::from_utf8(&line[front..]).map_or_else(|e| e.error_len().is_none(), |_| true)
}

/// `dos`: in the code page of console programs, not of windows.
#[cfg(windows)]
fn from_code_page(bytes: &[u8], dos: bool) -> Option<String> {
    use windows_sys::Win32::Globalization::{MultiByteToWideChar, CP_ACP, CP_OEMCP};
    if bytes.is_empty() {
        return Some(String::new());
    }
    let page = if dos { CP_OEMCP } else { CP_ACP };
    unsafe {
        let n = MultiByteToWideChar(page, 0, bytes.as_ptr(), bytes.len() as i32, std::ptr::null_mut(), 0);
        if n <= 0 {
            return None;
        }
        let mut buf = vec![0u16; n as usize];
        let n = MultiByteToWideChar(page, 0, bytes.as_ptr(), bytes.len() as i32, buf.as_mut_ptr(), n);
        (n > 0).then(|| String::from_utf16_lossy(&buf[..n as usize]))
    }
}

#[cfg(not(windows))]
fn from_code_page(_bytes: &[u8], _dos: bool) -> Option<String> {
    None
}

/// Shells beside Windows PowerShell 5.1 and cmd.exe, which are always there.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Shells {
    /// PowerShell 7 or newer.
    pub pwsh: Option<PathBuf>,
    /// Git for Windows' bash (never WSL's, which sees another file system).
    pub bash: Option<PathBuf>,
}

pub fn shells() -> Shells {
    static CACHE: Mutex<Option<(Instant, Shells)>> = Mutex::new(None);
    let mut g = CACHE.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((_, s)) = g.as_ref().filter(|(at, _)| at.elapsed() < Duration::from_secs(120)) {
        return s.clone();
    }
    let found = look_for_shells(&current_path());
    *g = Some((Instant::now(), found.clone()));
    found
}

fn look_for_shells(path: &str) -> Shells {
    let dirs: Vec<PathBuf> = path.split(';').filter(|p| !p.trim().is_empty()).map(|p| PathBuf::from(p.trim().trim_matches('"'))).collect();
    let on_path = |exe: &str| dirs.iter().map(|d| d.join(exe)).filter(|p| p.is_file()).collect::<Vec<_>>();
    let standard = |sub: &str| {
        ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432", "LOCALAPPDATA"]
            .iter()
            .filter_map(|v| std::env::var(v).ok())
            .flat_map(|d| [PathBuf::from(&d).join(sub), PathBuf::from(&d).join("Programs").join(sub)])
            .find(|p| p.is_file())
    };
    let pwsh = on_path("pwsh.exe").into_iter().next().or_else(|| standard(r"PowerShell\7\pwsh.exe"));
    let not_wsl = |p: &Path| {
        let l = p.to_string_lossy().to_lowercase().replace('/', "\\");
        !l.contains(r"\system32\") && !l.contains(r"\windowsapps\") && !l.contains(r"\sysnative\")
    };
    // <git>\cmd\git.exe, <git>\mingw64\bin\git.exe → <git>\bin\bash.exe, which
    // also puts Git's tools on PATH.
    let bash = on_path("git.exe")
        .iter()
        .flat_map(|g| g.ancestors().skip(2).take(2).map(|r| r.join(r"bin\bash.exe")).collect::<Vec<_>>())
        .find(|p| p.is_file() && not_wsl(p))
        .or_else(|| standard(r"Git\bin\bash.exe"))
        .or_else(|| on_path("bash.exe").into_iter().find(|p| not_wsl(p)));
    Shells { pwsh, bash }
}

/// Programs that are only there as `name.bat`, `.cmd` or `.com` (conda, tree):
/// Bash looks for `name` and `name.exe` alone.
pub fn script_only(name: &str) -> Option<String> {
    static SEEN: Mutex<Option<(Instant, HashMap<String, Option<String>>)>> = Mutex::new(None);
    let mut g = SEEN.lock().unwrap_or_else(|p| p.into_inner());
    if g.as_ref().is_none_or(|(at, _)| at.elapsed() > Duration::from_secs(120)) {
        *g = Some((Instant::now(), HashMap::new()));
    }
    let (_, seen) = g.as_mut()?;
    seen.entry(name.to_string()).or_insert_with(|| script_only_in(name, &current_path())).clone()
}

fn script_only_in(name: &str, path: &str) -> Option<String> {
    let mut found = None;
    for dir in path.split(';').map(|d| d.trim().trim_matches('"')).filter(|d| !d.is_empty()) {
        let at = |ext: &str| Path::new(dir).join(format!("{name}{ext}")).is_file();
        if at("") || at(".exe") {
            return None;
        }
        found = found.or_else(|| [".com", ".bat", ".cmd"].into_iter().find(|e| at(e)));
    }
    found.map(|e| format!("{name}{e}"))
}

/// Where `python3` leads on this PC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Python3 {
    Works,
    /// Only the link to the Microsoft Store, or nothing; Python answers to this name.
    Is(&'static str),
    Missing,
}

pub fn python3() -> Python3 {
    static CACHE: Mutex<Option<(Instant, Python3)>> = Mutex::new(None);
    let mut g = CACHE.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((_, p)) = g.as_ref().filter(|(at, _)| at.elapsed() < Duration::from_secs(120)) {
        return *p;
    }
    let path = current_path();
    let found = python3_in(|exe| path.split(';').map(|d| Path::new(d.trim().trim_matches('"')).join(exe)).find(|p| p.symlink_metadata().is_ok()));
    *g = Some((Instant::now(), found));
    found
}

fn python3_in(first: impl Fn(&str) -> Option<PathBuf>) -> Python3 {
    // Windows' own python3.exe is an empty file that opens the Store. A Python
    // from the Store looks the same, so it is only passed over for another one.
    let linked = |p: &Path| p.to_string_lossy().to_lowercase().contains(r"\windowsapps\");
    let real = |exe: &str| first(exe).filter(|p| !linked(p)).is_some();
    if real("python3.exe") {
        Python3::Works
    } else if real("python.exe") {
        Python3::Is("python")
    } else if real("py.exe") {
        Python3::Is("py -3")
    } else if first("python3.exe").is_some() {
        Python3::Works
    } else {
        Python3::Missing
    }
}

/// Variables of the user that commands do not get, for the hint when one of
/// them is missed.
pub fn withheld(ex: &ExecToolConfig) -> Vec<String> {
    std::env::vars_os()
        .filter_map(|(k, _)| k.into_string().ok())
        .filter(|k| is_secret_name(k) && !k.starts_with("PUNIBOT_") && !k.starts_with("NANOBOT_") && !ex.allowed_env_keys.iter().any(|a| a.eq_ignore_ascii_case(k)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An empty `npm` in front of the real one is stepped over.
    #[test]
    fn an_empty_file_is_not_the_program() {
        let top = std::env::temp_dir().join(format!("puni-path-{}", uuid::Uuid::new_v4().simple()));
        let dir = |n: &str| top.join(n).to_string_lossy().into_owned();
        for (d, f, text) in [("win", "npm", ""), ("node", "npm.cmd", "x"), ("node", "npm", "#!"), ("bin", "yarn.cmd", "x")] {
            std::fs::create_dir_all(top.join(d)).unwrap();
            std::fs::write(top.join(d).join(f), text).unwrap();
        }
        let names = ["npm", "yarn"];
        let plain = format!("{};{};{}", dir("win"), dir("node"), dir("bin"));
        assert_eq!(past_empty_files(plain.clone(), &names), format!("{};{plain}", dir("node")));
        for fine in [format!("{};{}", dir("node"), dir("win")), format!("{};{}", dir("win"), dir("bin"))] {
            assert_eq!(past_empty_files(fine.clone(), &names), fine);
        }
        let _ = std::fs::remove_dir_all(top);
    }

    #[test]
    fn secrets_stay_home() {
        for n in ["OPENAI_API_KEY", "GITHUB_TOKEN", "AWS_SECRET_ACCESS_KEY", "DB_PASSWORD", "MYAPIKEY", "NPM_AUTH", "PUNIBOT_HOME", "HF_TOKEN", "SESSION_COOKIE"] {
            assert!(is_secret_name(n), "{n}");
        }
        for n in ["PATH", "JAVA_HOME", "KEYBOARD", "MONKEY", "HTTP_PROXY", "SSH_AUTH_SOCK", "AUTHOR", "PATHEXT", "PASSENGER_HOME", "GOPATH", "GIT_CONFIG_KEY_0", "GIT_CONFIG_COUNT"] {
            assert!(!is_secret_name(n), "{n}");
        }
    }

    /// Settings of Git come in pairs, with their number: what is left out goes
    /// whole, and the others are counted anew.
    #[test]
    fn settings_of_git_stay_together() {
        let given = |pairs: &[(&str, &str)], ex: &ExecToolConfig| {
            let mut all: Vec<(String, String)> = vec![("GIT_CONFIG_COUNT".into(), pairs.len().to_string()), ("GITHUB_TOKEN".into(), "made-up".into()), ("LANG".into(), "vi".into())];
            all.extend(pairs.iter().enumerate().flat_map(|(n, (k, v))| [(format!("GIT_CONFIG_KEY_{n}"), k.to_string()), (format!("Git_Config_Value_{n}"), v.to_string())]));
            let mut env = passed_on(all.into_iter().map(|(k, v)| (std::ffi::OsString::from(k), std::ffi::OsString::from(v))), ex);
            assert!(env.iter().any(|(k, _)| k == "LANG") && !env.iter().any(|(k, _)| k == "GITHUB_TOKEN"));
            set_git(&mut env, "core.quotepath", "false");
            env
        };
        let settings = |env: &[(String, String)]| {
            let get = |name: String| env.iter().find(|(k, _)| *k == name).map(|(_, v)| v.clone());
            let n: usize = get("GIT_CONFIG_COUNT".into()).unwrap().parse().unwrap();
            assert_eq!(env.iter().filter(|(k, _)| k.to_uppercase().starts_with("GIT_CONFIG_")).count(), 2 * n + 1, "{env:?}");
            (0..n).map(|i| format!("{}={}", get(format!("GIT_CONFIG_KEY_{i}")).unwrap(), get(format!("GIT_CONFIG_VALUE_{i}")).unwrap())).collect::<Vec<_>>()
        };
        let ex = ExecToolConfig::default();
        assert_eq!(settings(&given(&[("safe.directory", "*")], &ex)), ["safe.directory=*", "core.quotepath=false"]);
        assert_eq!(settings(&given(&[], &ex)), ["core.quotepath=false"]);
        let env = given(&[("http.https://x.y/.extraheader", "Authorization: made-up"), ("user.name", "An"), ("credential.helper", ""), ("url.https://me:made-up@x.y/.insteadOf", "https://x.y/"), ("sendemail.smtpPass", "made-up"), ("url.ssh://git@x.y/.insteadOf", "https://x.y/"), ("branch.auth.remote", "")], &ex);
        assert_eq!(settings(&env), ["user.name=An", "url.ssh://git@x.y/.insteadOf=https://x.y/", "branch.auth.remote=", "core.quotepath=false"]);
        assert!(!format!("{env:?}").contains("made-up"));
        // Whoever has allowed it by its name gets it.
        let mut ex = ExecToolConfig::default();
        ex.allowed_env_keys = vec!["GIT_CONFIG_KEY_0".into()];
        assert_eq!(settings(&given(&[("credential.helper", "manager"), ("credential.x.helper", "y")], &ex)), ["credential.helper=manager", "core.quotepath=false"]);
        // Git takes what comes out of it.
        let mut git = std::process::Command::new("git");
        git.args(["config", "--get", "user.name"]).envs(given(&[("http.extraheader", "x"), ("user.name", "An")], &ExecToolConfig::default()));
        if let Ok(out) = crate::proc::hide_std(&mut git).output() {
            assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "An", "{}", String::from_utf8_lossy(&out.stderr));
        }
    }

    #[test]
    fn env_and_path() {
        let mut ex = ExecToolConfig::default();
        ex.path_prepend = r"C:\tools".into();
        ex.path_append = r"D:\more".into();
        let env = build_env(&ex);
        let get = |k: &str| env.iter().find(|(n, _)| n.eq_ignore_ascii_case(k)).map(|(_, v)| v.as_str());
        let path = get("PATH").unwrap();
        assert!(path.starts_with(r"C:\tools;") && path.ends_with(r";D:\more"), "{path}");
        assert_eq!(env.iter().filter(|(k, _)| k.eq_ignore_ascii_case("path")).count(), 1);
        assert_eq!((get("NO_COLOR"), get("GIT_TERMINAL_PROMPT")), (Some("1"), Some("0")));
        assert_eq!((get("GIT_EDITOR"), get("GIT_SEQUENCE_EDITOR"), get("PIP_PROGRESS_BAR")), (Some("true"), Some("true"), Some("off")));
        assert!(get("SYSTEMROOT").is_some() && get("TEMP").is_some());
        let at = get("GIT_CONFIG_COUNT").unwrap().parse::<usize>().unwrap() - 1;
        assert_eq!((get(&format!("GIT_CONFIG_KEY_{at}")), get(&format!("GIT_CONFIG_VALUE_{at}"))), (Some("core.quotepath"), Some("false")));
    }

    #[test]
    fn python3_is_found_under_its_other_names() {
        let with = |files: &'static [&'static str]| python3_in(move |exe| files.iter().map(PathBuf::from).find(|p| p.to_string_lossy().ends_with(&format!(r"\{exe}"))));
        const STORE: &str = r"C:\Users\a\AppData\Local\Microsoft\WindowsApps\python3.exe";
        assert_eq!(with(&[STORE, r"C:\Python312\python.exe"]), Python3::Is("python"));
        assert_eq!(with(&[r"C:\Windows\py.exe"]), Python3::Is("py -3"));
        assert_eq!(with(&[r"C:\msys\python3.exe", r"C:\Python312\python.exe"]), Python3::Works);
        assert_eq!((with(&[STORE]), with(&[])), (Python3::Works, Python3::Missing));
    }

    #[test]
    fn programs_that_are_only_scripts() {
        let dir = std::env::temp_dir().join(format!("puni-only-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        for f in ["alone.bat", "both", "both.cmd"] {
            std::fs::write(dir.join(f), "").unwrap();
        }
        let find = |n: &str| script_only_in(n, &dir.to_string_lossy());
        assert_eq!((find("alone"), find("both"), find("none")), (Some("alone.bat".into()), None, None));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(windows)]
    #[test]
    fn old_code_pages_and_shells() {
        assert_eq!(decode_output("tiếng Việt".as_bytes()), "tiếng Việt");
        assert!(!decode_output(b"caf\xE9").contains('\u{fffd}'));
        // A letter that somebody cut, among whole ones.
        let line = "Dòng 1: khách hàng Nguyễn Thị Ánh đặt hai áo";
        for n in 1..line.len() {
            let text: Vec<u8> = [line.as_bytes(), b"\n", &line.as_bytes()[..n], b"\n", &line.as_bytes()[n..], b"\n"].concat();
            let seen = decode_output(&text);
            assert!(seen.starts_with(line) && !seen.contains(['Ã', '»', '¡', 'º']), "{n}: {seen}");
        }
        // Another program wrote in its own code page meanwhile.
        let mixed = decode_output(&["tệp có dấu\r\n".as_bytes(), b"caf\xE9 cr\xE8me\r\n"].concat());
        assert!(mixed.starts_with("tệp có dấu\r\ncaf") && !mixed.contains('\u{fffd}'), "{mixed}");
        // tree /f
        let tree = decode_output(b"\xC3\xC4\xC4\xC4a.txt\r\n\xB3   b.txt\r\n");
        assert!(!tree.contains('\u{fffd}') && tree.contains("a.txt\r\n"), "{tree}");
        let s = shells();
        assert!(s.bash.iter().all(|b| !b.to_string_lossy().to_lowercase().contains("system32")), "{s:?}");
    }
}
