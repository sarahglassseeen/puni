use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::fs;
use std::path::{Component, Path, PathBuf, Prefix};
use unicode_normalization::{is_nfc_quick, IsNormalized, UnicodeNormalization};

use crate::config::{webui_dir, Config};
use crate::state::WorkspaceScope;

pub use crate::skills::{load_all_skills, skill_dirs_of_other_clis, skills_payload, SkillInfo};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceStateFile {
    pub schema_version: u32,
    pub default_access_mode: String,
    pub updated_at: Option<String>,
    pub recent_projects: Vec<String>,
    pub favorite_projects: Vec<String>,
}

impl Default for WorkspaceStateFile {
    fn default() -> Self {
        Self {
            schema_version: 1,
            default_access_mode: "default".to_string(),
            updated_at: None,
            recent_projects: Vec::new(),
            favorite_projects: Vec::new(),
        }
    }
}

pub fn read_workspace_state() -> WorkspaceStateFile {
    let path = webui_dir().join("workspace-state.json");
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn write_workspace_state(mut state: WorkspaceStateFile) -> std::io::Result<WorkspaceStateFile> {
    state.updated_at = Some(chrono::Utc::now().to_rfc3339());
    let dir = webui_dir();
    fs::create_dir_all(&dir)?;
    let path = dir.join("workspace-state.json");
    // Through a second file: whoever reads meanwhile gets the old list or the
    // new one, never half of it.
    let new = dir.join(format!("workspace-state.{}.tmp", std::process::id()));
    fs::write(&new, serde_json::to_string_pretty(&state).unwrap_or_default())?;
    crate::config::move_over(&new, &path)?;
    Ok(state)
}

/// Puts a folder first among the recent ones, at once: the owner's rules go by
/// the list right after. Whether the others are still there is looked at on a
/// thread of its own: a network drive that is gone takes half a minute to say
/// so, and a turn must not wait for that.
pub fn remember_project(project_path: &str) {
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let known = {
        let _one = ONE.lock().unwrap_or_else(|p| p.into_inner());
        let mut state = read_workspace_state();
        if state.recent_projects.first().is_some_and(|p| p == project_path) {
            return;
        }
        state.recent_projects.retain(|p| p != project_path);
        state.recent_projects.insert(0, project_path.to_string());
        state.recent_projects.truncate(2 * RECENT);
        let known = state.recent_projects.clone();
        let _ = write_workspace_state(state);
        known
    };
    if known.len() <= RECENT {
        return;
    }
    // Folders that are gone only take the places of those that are there.
    let _ = std::thread::Builder::new().name("recent-projects".into()).spawn(move || {
        let gone: Vec<String> = known.into_iter().filter(|p| !Path::new(p).is_dir()).collect();
        let _one = ONE.lock().unwrap_or_else(|p| p.into_inner());
        let mut state = read_workspace_state();
        state.recent_projects.retain(|p| !gone.contains(p));
        state.recent_projects.truncate(RECENT);
        let _ = write_workspace_state(state);
    });
}

/// Folders worth remembering.
const RECENT: usize = 20;

pub fn workspaces_payload(cfg: &Config) -> Value {
    let st = read_workspace_state();
    let default_scope = WorkspaceScope::from_default(cfg);
    let to_dir_entries = |paths: &[String]| -> Vec<Value> {
        paths
            .iter()
            .filter_map(|p| {
                let pb = PathBuf::from(p);
                if pb.is_dir() {
                    let name = pb
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| p.clone());
                    Some(json!({ "name": name, "path": p }))
                } else {
                    None
                }
            })
            .collect()
    };
    json!({
        "schema_version": 1,
        "default_access_mode": st.default_access_mode,
        "default_scope": default_scope.to_payload(),
        "recent_projects": to_dir_entries(&st.recent_projects),
        "favorite_projects": to_dir_entries(&st.favorite_projects),
        "host": {
            "name": std::env::var("COMPUTERNAME").unwrap_or_else(|_| "localhost".to_string()),
            "platform": std::env::consts::OS,
        },
        "controls": {
            "can_change_project": true,
            "can_browse_directories": true,
            "can_resolve_project": true,
            "can_manage_favorites": true,
        }
    })
}

pub fn browse_directories(
    raw_path: &str,
    default_workspace: &str,
    query: &str,
    show_hidden: bool,
    allow_partial: bool,
) -> Result<Value, (u16, String)> {
    let mut target = if raw_path.trim().is_empty() {
        PathBuf::from(default_workspace)
    } else {
        PathBuf::from(raw_path.trim())
    };
    let mut prefix = String::new();
    let mut partial = false;
    if allow_partial && !target.is_dir() {
        if let Some(name) = target.file_name() {
            prefix = name.to_string_lossy().to_lowercase();
        }
        if let Some(parent) = target.parent() {
            target = parent.to_path_buf();
            partial = true;
        }
    }
    let resolved = fs::canonicalize(&target).map_err(|_| (404, "Directory not found".to_string()))?;
    let q_lc = query.trim().to_lowercase();
    let mut entries = Vec::new();
    let rd = fs::read_dir(&resolved).map_err(|_| (403, "Directory is not accessible".to_string()))?;
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if !ft.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let name_lc = name.to_lowercase();
        if !prefix.is_empty() && !name_lc.starts_with(&prefix) {
            continue;
        }
        if !q_lc.is_empty() && !name_lc.contains(&q_lc) {
            continue;
        }
        if !show_hidden && name.starts_with('.') && !prefix.starts_with('.') {
            continue;
        }
        entries.push(json!({
            "name": name,
            "path": entry.path().to_string_lossy().to_string(),
        }));
    }
    entries.sort_by(|a, b| {
        let an = a["name"].as_str().unwrap_or("").to_lowercase();
        let bn = b["name"].as_str().unwrap_or("").to_lowercase();
        an.cmp(&bn)
    });
    let truncated = entries.len() > 500;
    entries.truncate(500);
    let parent = resolved
        .parent()
        .filter(|p| *p != resolved.as_path())
        .map(|p| p.to_string_lossy().to_string());
    Ok(json!({
        "partial": partial,
        "path": clean_win_path(&resolved),
        "parent": parent.map(|s| clean_win_path_str(&s)),
        "entries": entries,
        "truncated": truncated,
        "host": std::env::var("COMPUTERNAME").unwrap_or_else(|_| "localhost".to_string()),
        "platform": std::env::consts::OS,
    }))
}

pub fn clean_win_path(p: &Path) -> String {
    clean_win_path_str(&p.to_string_lossy())
}

/// A path without the `\\?\` Windows puts in front of one it has looked up; a
/// folder of the network has `\\?\UNC\server` for `\\server`.
pub fn clean_win_path_str(s: &str) -> String {
    match s.strip_prefix(r"\\?\UNC\") {
        Some(rest) => format!(r"\\{rest}"),
        None => s.strip_prefix(r"\\?\").unwrap_or(s).to_string(),
    }
}

pub fn default_sidebar_state() -> Value {
    json!({
        "schema_version": 1,
        "pinned_keys": [],
        "session_order": [],
        "title_overrides": {},
        "project_name_overrides": {},
        "tags_by_key": {},
        "collapsed_groups": {},
        "workbench": { "version": 1, "tabs": {} },
        "view": {
            "density": "comfortable",
            "show_archived": false,
            "sort": "updated_desc",
        },
        "updated_at": null,
    })
}

pub fn read_sidebar_state() -> Value {
    let path = webui_dir().join("sidebar-state.json");
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(default_sidebar_state)
}

pub fn write_sidebar_state(mut state: Value) -> Result<Value, String> {
    let obj = state.as_object_mut().ok_or_else(|| "state must be an object".to_string())?;
    obj.insert("schema_version".to_string(), json!(1));
    obj.insert("updated_at".to_string(), json!(chrono::Utc::now().to_rfc3339()));
    let dir = webui_dir();
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    fs::write(
        dir.join("sidebar-state.json"),
        serde_json::to_string_pretty(&state).unwrap_or_default(),
    )
    .map_err(|e| e.to_string())?;
    Ok(state)
}

/// The agent's own workspace (skills, memory), as the running config has it.
static AGENT_WORKSPACE: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

pub fn set_agent_workspace(path: &str) {
    let mut g = AGENT_WORKSPACE.lock().unwrap_or_else(|p| p.into_inner());
    if g.as_deref() != Some(Path::new(path)) {
        *g = Some(PathBuf::from(path));
    }
}

/// Files the user attached to a message: handing one over is the permission
/// to read it, wherever it lies.
static ATTACHED: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

pub fn allow_reading(files: &[String]) {
    let mut g = ATTACHED.lock().unwrap_or_else(|p| p.into_inner());
    for f in files {
        let p = PathBuf::from(f);
        if p.is_absolute() && !g.contains(&p) {
            g.push(p);
        }
    }
    let extra = g.len().saturating_sub(500);
    g.drain(..extra);
}

/// Folders outside the project the agent may always read: files chat channels
/// downloaded, saved tool output, skills, and its own memory, plans and plugins.
fn read_roots() -> Vec<PathBuf> {
    let mut out = vec![crate::config::media_dir(), crate::tools::output::dir()];
    out.extend(ATTACHED.lock().unwrap_or_else(|p| p.into_inner()).iter().cloned());
    if let Some(ws) = AGENT_WORKSPACE.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
        out.extend(["skills", "memory", "plans", "plugins"].iter().map(|d| ws.join(d)));
    }
    out.extend(skill_dirs_of_other_clis());
    out
}

/// Text with every accent in one piece with its letter, as it is typed on
/// Windows. Files from a Mac, and some PDFs, have them in two; both look the
/// same.
pub fn composed(text: &str) -> Cow<'_, str> {
    if text.is_ascii() || is_nfc_quick(text.chars()) == IsNormalized::Yes { Cow::Borrowed(text) } else { Cow::Owned(text.nfc().collect()) }
}

/// The path of what is there when names on disk have their accents in two
/// pieces and `path` has not; `None` when that is not so. An exact name wins.
fn on_disk(path: &Path) -> Option<PathBuf> {
    if path.as_os_str().is_ascii() || path.exists() {
        return None;
    }
    let same = |name: &std::ffi::OsStr| composed(&name.to_string_lossy()).to_lowercase();
    let mut out = PathBuf::new();
    let mut found = false;
    let mut left = path.components();
    for c in left.by_ref() {
        let next = out.join(c);
        if next.exists() {
            out = next;
            continue;
        }
        let want = same(c.as_os_str());
        let mut like = fs::read_dir(&out).ok()?.flatten().map(|e| e.file_name()).filter(|n| same(n) == want);
        match (like.next(), like.next()) {
            (Some(name), None) => out.push(name),
            _ => {
                out = next;
                break;
            }
        }
        found = true;
    }
    // What is not there yet stays as it was written.
    found.then(|| out.join(left.as_path()))
}

/// [`resolve_scoped_path`] for a tool that opens the file: it is found, too,
/// when its name is written with the other kind of accents (see [`composed`]).
pub fn resolve_file(raw: &str, scope: &WorkspaceScope) -> Result<PathBuf, (u16, String)> {
    let path = resolve_scoped_path(raw, scope)?;
    match on_disk(&path) {
        // (Looked at again: that folder may lead out of the workspace.)
        Some(there) => resolve_scoped_path(&there.to_string_lossy(), scope).or(Ok(path)),
        None => Ok(path),
    }
}

/// [`resolve_file`] for the folder a command stands in. A drive that leads into
/// the network stays that drive, as the project's own folder does: cmd.exe
/// cannot stand in `\\server\share`, and a rule about `Z:\` would not know it.
pub fn resolve_command_folder(raw: &str, scope: &WorkspaceScope) -> Result<PathBuf, (u16, String)> {
    let real = resolve_file(raw, scope)?;
    if !in_network(&real) {
        return Ok(real);
    }
    let given = Path::new(&scope.project_path).join(native_path(raw));
    let same = !in_network(&given) && fs::canonicalize(&given).is_ok_and(|g| g == real);
    Ok(if same { given } else { real })
}

/// `\\server\share\…`, not a drive that leads there.
pub fn in_network(path: &Path) -> bool {
    matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..)))
}

/// Whether a look at `path` asks another machine: `\\server\share\…`, or a drive
/// that leads there. One that is away takes half a minute to say nothing.
pub(crate) fn is_remote(path: &Path) -> bool {
    #[cfg(windows)]
    if let Some(Component::Prefix(p)) = path.components().next() {
        /// DRIVE_REMOTE
        const REMOTE: u32 = 4;
        if let Prefix::Disk(d) | Prefix::VerbatimDisk(d) = p.kind() {
            let root = [d as u16, b':' as u16, b'\\' as u16, 0];
            return unsafe { windows_sys::Win32::Storage::FileSystem::GetDriveTypeW(root.as_ptr()) } == REMOTE;
        }
    }
    in_network(path)
}

/// Whether `path` is one of those that may always be read ([`read_roots`]).
/// `follow`: as Windows reaches it; else its spelling alone counts, which is all
/// there is for a root on another machine: that is not asked only to judge.
pub(crate) fn is_handed_over(path: &Path, follow: bool) -> bool {
    let real = if follow { canonical(path) } else { path.to_path_buf() };
    read_roots().iter().any(|r| if follow && !is_remote(r) { path_is_within(&canonical(r), &real) } else { path_is_within(r, path) })
}

/// Whether `path` is the agent's own workspace itself (what lies in it is not).
pub(crate) fn is_agent_workspace(path: &Path) -> bool {
    let own = AGENT_WORKSPACE.lock().unwrap_or_else(|p| p.into_inner());
    own.as_deref().is_some_and(|ws| path_is_within(ws, path) && path_is_within(path, ws))
}

/// Like [`resolve_file`] for reading: what is in [`read_roots`] may be read even
/// in a restricted scope.
pub fn resolve_read_path(raw: &str, scope: &WorkspaceScope) -> Result<PathBuf, (u16, String)> {
    match resolve_file(raw, scope) {
        Err((403, msg)) => {
            let mut open = scope.clone();
            open.restrict_to_workspace = false;
            let path = resolve_file(raw, &open)?;
            let allowed = read_roots().into_iter().any(|r| path_is_within(&fs::canonicalize(&r).unwrap_or(r), &path));
            if allowed {
                Ok(path)
            } else {
                Err((403, msg))
            }
        }
        other => other,
    }
}

/// [`resolve_file`] for a file that goes along with a message; `true` when only
/// this lets a restricted chat reach it: PUNI's media folder, where the pictures
/// and recordings it made lie, and what was pasted or sent to it.
pub(crate) fn resolve_attachment(raw: &str, scope: &WorkspaceScope) -> Result<(PathBuf, bool), (u16, String)> {
    match resolve_file(raw, scope) {
        Err((403, msg)) => {
            let path = resolve_file(raw, &WorkspaceScope { restrict_to_workspace: false, ..scope.clone() })?;
            if path_is_within(&canonical(&crate::config::media_dir()), &path) { Ok((path, true)) } else { Err((403, msg)) }
        }
        found => found.map(|path| (path, false)),
    }
}

/// The user's temp folder as Git Bash names it.
fn is_tmp(path: &str) -> bool {
    path == "/tmp" || path.starts_with("/tmp/")
}

/// A path as Windows writes it, from the spellings a shell prints and a model
/// passes on: `/c/x` (Git Bash), `/mnt/c/x` (WSL), `/cygdrive/c/x`, `~/x`, and
/// `/tmp/x`, which is the user's temp folder in Git Bash.
pub fn native_path(raw: &str) -> String {
    let t = raw.trim();
    if let Some(rest) = t.strip_prefix('~').filter(|r| r.is_empty() || r.starts_with(['/', '\\'])) {
        if let Some(home) = dirs::home_dir() {
            return format!("{}{rest}", home.display());
        }
    }
    if !cfg!(windows) || !t.starts_with('/') {
        return t.to_string();
    }
    if is_tmp(t) {
        return format!("{}{}", std::env::temp_dir().display(), &t[4..]);
    }
    for mount in ["/mnt/", "/cygdrive/", "/"] {
        let Some(rest) = t.strip_prefix(mount) else { continue };
        if let [drive, tail @ ..] = rest.as_bytes() {
            if drive.is_ascii_alphabetic() && matches!(tail.first(), None | Some(b'/' | b'\\')) {
                return format!("{}:/{}", drive.to_ascii_uppercase() as char, rest[1..].trim_start_matches(['/', '\\']));
            }
        }
    }
    t.to_string()
}

/// `path` with links, junctions and short names resolved as far as it exists;
/// the part that does not exist yet stays as it is.
pub(crate) fn canonical(path: &Path) -> PathBuf {
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    let mut at = path.to_path_buf();
    let mut links = 0;
    // A server that is away is asked once, not for every folder of the path.
    let network = matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::UNC(..) | Prefix::DeviceNS(_)));
    loop {
        if let Ok(mut found) = fs::canonicalize(&at) {
            found.extend(rest.iter().rev());
            return found;
        }
        // A link to something that is not there yet: writing would create it.
        if let Some(to) = fs::read_link(&at).ok().filter(|_| links < 8) {
            links += 1;
            at = at.parent().unwrap_or(&at).join(to);
            continue;
        }
        match (at.file_name().map(ToOwned::to_owned), at.parent().map(Path::to_path_buf)) {
            (Some(name), Some(parent)) if !network && !parent.as_os_str().is_empty() => {
                rest.push(name);
                at = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// Why Windows would make something else of a path than a file with that name,
/// and what to write instead: `note: a.md` is a hidden part of a file `note`,
/// `nul.txt` leads nowhere, and `con` waits for somebody to type.
fn not_a_file_name(raw: &str, path: &Path) -> Option<String> {
    // (`C://x` is a path.)
    if raw.split_once("://").is_some_and(|(scheme, _)| scheme.len() > 1 && scheme.bytes().all(|b| b.is_ascii_alphanumeric())) {
        return Some(format!("{raw} is an address, not the path of a file"));
    }
    for c in path.components() {
        let Component::Normal(name) = c else { continue };
        let name = name.to_string_lossy();
        let base = name.split([':', '.']).next().unwrap_or("").trim_end();
        let low = base.to_lowercase();
        let port = low.strip_prefix("com").or_else(|| low.strip_prefix("lpt")).is_some_and(|n| n.chars().count() == 1 && n.contains(|c: char| c.is_ascii_digit() || "¹²³".contains(c)));
        if port || matches!(low.as_str(), "con" | "prn" | "aux" | "nul" | "conin$" | "conout$") {
            return Some(format!("\"{name}\" cannot be a file: Windows keeps the name \"{base}\", with any ending, for a device. Use another name, such as \"_{}\"", name.replace(':', "-")));
        }
        let Some((front, behind)) = name.split_once(':') else { continue };
        // `app.rs:12`, `app.rs:12:5`
        let line = behind.split(':').all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
        let line = if line { format!(" If a line is meant, give the path only up to \"{front}\" and the line by itself (read_file: offset).") } else { String::new() };
        return Some(format!("\"{name}\" cannot be a file name: on Windows what follows the ':' would go into a hidden part of the file \"{front}\". Use a name such as \"{}\".{line}", name.replace(": ", " - ").replace(':', "-")));
    }
    None
}

/// The file a path of a tool call means, seen from the chat's folder. In a
/// restricted scope it has to lie in that folder, or in the user's temp folder:
/// scratch files go there, and commands write there anyway. (A chat whose own
/// folder lies in the temp folder reaches the rest of it only as `/tmp/x`.)
pub fn resolve_scoped_path(raw: &str, scope: &WorkspaceScope) -> Result<PathBuf, (u16, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err((400, "missing path".to_string()));
    }
    let root = PathBuf::from(&scope.project_path);
    let joined = root.join(native_path(trimmed));
    let mut normalized = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::ParentDir => {
                normalized.pop();
            }
            Component::CurDir => {}
            other => normalized.push(other),
        }
    }
    // Before anything looks at the disk: to open `con` never returns.
    if cfg!(windows) {
        if let Some(why) = not_a_file_name(trimmed, &normalized) {
            return Err((400, why));
        }
    }
    // "C:x" is seen from whatever folder this program runs in.
    let nowhere = matches!(normalized.components().next(), Some(Component::Prefix(_))) && !normalized.has_root();
    if scope.restrict_to_workspace {
        // A new file in a folder that leads elsewhere is outside, too.
        let (home, real, temp) = (canonical(&root), canonical(&normalized), canonical(&std::env::temp_dir()));
        let scratch = path_is_within(&temp, &real) && (is_tmp(trimmed) || !path_is_within(&temp, &home));
        if nowhere || !path_is_within(&home, &real) && !scratch {
            return Err((
                403,
                format!("Path is outside the workspace boundary: {}. In this chat you may only use files below {}, and /tmp for scratch files.", clean_win_path(&real), clean_win_path(&home)),
            ));
        }
    }
    if nowhere && normalized.components().nth(1).is_some() {
        return Err((400, format!("{trimmed} would be a file on the drive {}, in whatever folder is open there. Leave out the ':' if it belongs to the name, or write the whole path", trimmed.get(..2).unwrap_or(trimmed))));
    }
    Ok(fs::canonicalize(&normalized).unwrap_or(normalized))
}

/// True when `candidate` is `root` or inside it. Compares whole path components,
/// so `C:\ws2` is not inside `C:\ws`. Case-insensitive on Windows.
pub fn path_is_within(root: &Path, candidate: &Path) -> bool {
    fn parts(p: &Path) -> Vec<String> {
        let cleaned = PathBuf::from(clean_win_path(p));
        cleaned
            .components()
            .filter(|c| !matches!(c, Component::CurDir))
            .map(|c| {
                let s = c.as_os_str().to_string_lossy().to_string();
                if cfg!(windows) { s.to_lowercase() } else { s }
            })
            .collect()
    }
    let r = parts(root);
    let c = parts(candidate);
    !r.is_empty() && c.len() >= r.len() && c[..r.len()] == r[..]
}

#[cfg(test)]
mod boundary_tests {
    use super::*;

    #[test]
    fn sibling_folder_with_same_prefix_is_outside() {
        let root = Path::new(r"C:\ws");
        assert!(path_is_within(root, Path::new(r"C:\ws")));
        assert!(path_is_within(root, Path::new(r"C:\ws\src\main.rs")));
        assert!(!path_is_within(root, Path::new(r"C:\ws2\secret.txt")));
        assert!(!path_is_within(root, Path::new(r"C:\other")));
        assert!(path_is_within(Path::new(r"\\?\C:\ws"), Path::new(r"C:\WS\a.txt")) == cfg!(windows));
    }

    /// Windows spells a folder of the network in its own way, too.
    #[test]
    fn a_path_in_the_network_stays_one() {
        for (raw, want) in [(r"\\?\UNC\srv\share\a.txt", r"\\srv\share\a.txt"), (r"\\?\C:\x\a.txt", r"C:\x\a.txt"), (r"\\srv\share\a.txt", r"\\srv\share\a.txt"), (r"C:\UNC\a.txt", r"C:\UNC\a.txt"), ("src/a.txt", "src/a.txt")] {
            assert_eq!(clean_win_path_str(raw), want);
        }
        if cfg!(windows) {
            let (long, short) = (Path::new(r"\\?\UNC\srv\share\du-an"), Path::new(r"\\SRV\share\du-an"));
            assert!(path_is_within(long, &short.join("a.txt")) && path_is_within(short, &long.join("a.txt")));
            assert!(!path_is_within(short, Path::new(r"\\srv\share\du-an-2\a.txt")) && !path_is_within(short, Path::new(r"C:\du-an\a.txt")));
            assert!(in_network(long) && in_network(short) && !in_network(Path::new(r"\\?\C:\x")) && !in_network(Path::new(r"Z:\x")) && !in_network(Path::new("x")));
        }
        // On this PC's own disk the folder is the one that was looked up.
        let dir = std::env::temp_dir().join(format!("punibot-scope-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(dir.join("inner")).unwrap();
        let scope = WorkspaceScope::new(&dir.to_string_lossy(), true);
        assert_eq!(resolve_command_folder("inner", &scope).unwrap(), resolve_file("inner", &scope).unwrap());
        assert!(resolve_command_folder("..", &scope).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    /// A file handed over in the office, on a server that is away in the evening.
    #[cfg(windows)]
    #[test]
    fn no_server_is_asked_what_may_be_read() {
        let (far, own) = (r"\\puni-no-such-server\chung\bang-gia.xlsx", std::env::temp_dir().join(format!("punibot-given-{}", uuid::Uuid::new_v4().simple())));
        fs::create_dir_all(own.join("sub")).unwrap();
        allow_reading(&[far.into(), own.to_string_lossy().into_owned()]);
        let began = std::time::Instant::now();
        let given = [is_handed_over(Path::new(far), false), is_handed_over(&own.join("sub/../sub"), true), is_handed_over(Path::new(r"C:\Windows\win.ini"), true)];
        let took = began.elapsed();
        ATTACHED.lock().unwrap().retain(|p| p != Path::new(far) && *p != own);
        let _ = fs::remove_dir_all(&own);
        assert_eq!(given, [true, true, false]);
        assert!(took < std::time::Duration::from_secs(2), "{took:?}");
    }

    #[test]
    fn restricted_scope_rejects_parent_escape() {
        let dir = std::env::temp_dir().join(format!("punibot-scope-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(dir.join("inner")).unwrap();
        let sibling = PathBuf::from(format!("{}2", dir.display()));
        fs::create_dir_all(&sibling).unwrap();
        let scope = WorkspaceScope::new(&dir.to_string_lossy(), true);
        assert!(resolve_scoped_path("inner/x.txt", &scope).is_ok());
        assert!(resolve_scoped_path("../outside.txt", &scope).is_err());
        assert!(resolve_scoped_path(&sibling.join("f.txt").to_string_lossy(), &scope).is_err());
        let open = WorkspaceScope::new(&dir.to_string_lossy(), false);
        assert!(resolve_scoped_path("../outside.txt", &open).is_ok());
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&sibling);
    }

    /// `C:\Users\x` the way Git Bash prints it.
    #[cfg(windows)]
    fn unix(p: &Path) -> String {
        let s = clean_win_path(p).replace('\\', "/");
        format!("/{}{}", s[..1].to_lowercase(), &s[2..])
    }

    #[cfg(windows)]
    #[test]
    fn paths_of_other_shells_are_the_same_files() {
        let dir = std::env::temp_dir().join(format!("punibot-native-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.txt"), "x").unwrap();
        let scope = WorkspaceScope::new(&dir.to_string_lossy(), true);
        let want = fs::canonicalize(dir.join("a.txt")).unwrap();
        let git_bash = unix(&dir.join("a.txt"));
        for spelled in [git_bash.clone(), format!("/mnt{git_bash}"), format!("/cygdrive{git_bash}"), "./a.txt".into()] {
            assert_eq!(resolve_scoped_path(&spelled, &scope).unwrap(), want, "{spelled}");
        }
        assert_eq!(native_path("/c"), "C:/");
        assert_eq!(native_path("/d/x y/z.rs"), "D:/x y/z.rs");
        assert_eq!(native_path("~/a"), format!("{}/a", dirs::home_dir().unwrap().display()));
        for other in ["src/c/x", "/usr/bin/x", "/code/x", "~user/x", "/tmpx/a", r"C:\x", r"\\server\c\x"] {
            assert_eq!(native_path(other), other);
        }
        // Refused, and it says where the chat may work.
        let (code, why) = resolve_scoped_path("/c/Windows/win.ini", &scope).unwrap_err();
        assert!(code == 403 && why.contains(r"C:\Windows\win.ini") && why.contains(&clean_win_path(&fs::canonicalize(&dir).unwrap())), "{why}");
        assert!(resolve_read_path("/c/Windows/win.ini", &scope).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn names_windows_reads_otherwise_are_refused_at_once() {
        let dir = std::env::temp_dir().join(format!("punibot-names-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let full = clean_win_path(&fs::canonicalize(&dir).unwrap());
        for restricted in [true, false] {
            let scope = WorkspaceScope::new(&dir.to_string_lossy(), restricted);
            for (name, instead) in [
                ("Báo cáo: tháng 12.md", "\"Báo cáo - tháng 12.md\""),
                ("sub/họp 10:30.md", "\"họp 10-30.md\""),
                ("a.txt::$DATA", "\"a.txt--$DATA\""),
                ("note:x/y.md", "\"note-x\""),
                ("a.txt:12", "up to \"a.txt\""),
                ("a.txt:12:5", "offset"),
                ("con", "\"_con\""),
                ("sub/AUX.md", "\"_AUX.md\""),
                ("nul.tar.gz", "\"_nul.tar.gz\""),
                ("com1.txt", "device"),
                ("lpt9", "device"),
                ("nul .txt", "device"),
                ("https://a.b/c.md", "address"),
            ] {
                for spelled in [name.to_string(), format!("{full}\\{name}"), format!(r"\\?\{full}\{}", name.replace('/', "\\"))] {
                    let (code, why) = resolve_scoped_path(&spelled, &scope).unwrap_err();
                    assert!(code == 400 && (why.contains(instead) || spelled != name && instead == "address"), "{spelled}: {why}");
                }
            }
            for fine in ["console.log", "com10.txt", "common", "null", "auxiliary/x", "prnt.md", "a.con", "com.md", "nul-1"] {
                assert!(resolve_scoped_path(fine, &scope).is_ok(), "{fine}");
            }
            for fine in [format!("{full}\\x.txt"), format!("{}/x.txt", full.replace('\\', "/")), full.replacen(":\\", "://", 1), format!(r"\\?\{full}\x.txt")] {
                assert!(resolve_scoped_path(&fine, &scope).is_ok(), "{fine}");
            }
            assert_eq!(resolve_scoped_path("D: kế hoạch.md", &scope).unwrap_err().0, if restricted { 403 } else { 400 });
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn names_with_accents_in_two_pieces_are_found() {
        let dir = std::env::temp_dir().join(format!("punibot-accents-{}", uuid::Uuid::new_v4().simple()));
        let apart = |t: &str| t.nfd().collect::<String>();
        fs::create_dir_all(dir.join(apart("Tài liệu"))).unwrap();
        fs::write(dir.join(apart("Tài liệu")).join(apart("kế hoạch.txt")), "x").unwrap();
        let scope = WorkspaceScope::new(&dir.to_string_lossy(), true);
        let there = |raw: &str| resolve_file(raw, &scope).unwrap();
        assert_eq!(fs::read_to_string(there("Tài liệu/kế hoạch.txt")).unwrap(), "x");
        assert_eq!(resolve_read_path("Tài liệu/kế hoạch.txt", &scope).unwrap(), there("Tài liệu/kế hoạch.txt"));
        if cfg!(windows) {
            assert!(there("tài liệu/KẾ HOẠCH.txt").exists());
        }
        // A new file goes into the folder that is there, with the name it was given.
        let new = there("Tài liệu/báo cáo/tháng 1.md");
        assert!(new.ends_with(Path::new(&apart("Tài liệu")).join("báo cáo").join("tháng 1.md")), "{}", new.display());
        // The exact name wins.
        fs::write(dir.join("Tài liệu").with_extension("txt"), "1").unwrap();
        fs::write(dir.join(apart("Tài liệu.txt")), "2").unwrap();
        assert_eq!((fs::read_to_string(there("Tài liệu.txt")).unwrap(), fs::read_to_string(there(&apart("Tài liệu.txt"))).unwrap()), ("1".into(), "2".into()));
        assert!(!there("Tài liệu/không có.txt").exists() && !there("không/có.txt").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_temp_folder_is_scratch_space_and_nothing_else_opens() {
        let temp = std::env::temp_dir();
        // A chat whose folder is elsewhere; it need not exist.
        let scope = WorkspaceScope::new(if cfg!(windows) { r"C:\punibot-no-such-project\app" } else { "/punibot-no-such-project/app" }, true);
        let name = format!("punibot-{}.py", uuid::Uuid::new_v4().simple());
        for spelled in [format!("/tmp/{name}"), temp.join(&name).to_string_lossy().to_string(), format!("/tmp/new folder/../{name}")] {
            let p = resolve_scoped_path(&spelled, &scope).unwrap();
            assert!(path_is_within(&temp, &p) && p.ends_with(&name), "{spelled}: {}", p.display());
        }
        assert!(resolve_scoped_path("src/new.rs", &scope).is_ok());
        let up = temp.parent().unwrap().join("x.txt").to_string_lossy().to_string();
        for outside in ["/tmp/../x.txt", "/tmp/a/../../x.txt", "../other/x.txt", "~/x.txt", "../app2/x.txt", &up, &format!("{}2/x.txt", temp.to_string_lossy().trim_end_matches(['/', '\\']))] {
            assert_eq!(resolve_scoped_path(outside, &scope).unwrap_err().0, 403, "{outside}");
        }
        if cfg!(windows) {
            for outside in [r"\\localhost\C$\Windows\x", r"\\?\C:\Windows\x", r"\\.\C:\Windows\x", r"C:\punibot-no-such-project\app.\..\x", r"C:\punibot-no-such-project\app..\x", r"C:x.txt", "/c", "C:/"] {
                assert!(resolve_scoped_path(outside, &scope).is_err(), "{outside}");
            }
        }
        // A chat that works in the temp folder does not reach its neighbours by going up.
        let inside = WorkspaceScope::new(&temp.join("punibot-no-such-chat").to_string_lossy(), true);
        assert!(resolve_scoped_path(&format!("../{name}"), &inside).is_err() && resolve_scoped_path(&temp.join(&name).to_string_lossy(), &inside).is_err());
        assert!(resolve_scoped_path(&format!("/tmp/{name}"), &inside).is_ok());
    }

    /// A junction inside the workspace leads out of it, for files that are
    /// there and for new ones.
    #[cfg(windows)]
    #[test]
    fn junctions_do_not_lead_out() {
        let base = std::env::temp_dir().join(format!("punibot-junction-{}", uuid::Uuid::new_v4().simple()));
        let (ws, other) = (base.join("ws"), base.join("other"));
        fs::create_dir_all(ws.join("real")).unwrap();
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("there.txt"), "x").unwrap();
        let link = |name: &str, to: &Path| std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(ws.join(name)).arg(to).output().unwrap().status.success();
        assert!(link("out", &other) && link("in", &ws.join("real")));
        let scope = WorkspaceScope::new(&ws.to_string_lossy(), true);
        for p in ["out/there.txt", "out/new.txt", "out/deep/new.txt", "out./new.txt", "OUT/new.txt", "real/../out/new.txt"] {
            assert_eq!(resolve_scoped_path(p, &scope).unwrap_err().0, 403, "{p}");
        }
        assert!(resolve_scoped_path("in/new.txt", &scope).is_ok() && resolve_scoped_path("real/deep/new.txt", &scope).is_ok());
        let _ = fs::remove_dir(ws.join("out"));
        let _ = fs::remove_dir(ws.join("in"));
        let _ = fs::remove_dir_all(&base);
    }
}

pub fn file_preview_response(
    raw_path: &str,
    scope: &WorkspaceScope,
    probe: bool,
    metadata_only: bool,
) -> Result<Value, (u16, String)> {
    let resolved = resolve_scoped_path(raw_path, scope)?;
    if !resolved.is_file() {
        return Err((404, "File not found".to_string()));
    }
    let root = PathBuf::from(&scope.project_path);
    let clean_resolved = clean_win_path(&resolved);
    let clean_root = clean_win_path(&fs::canonicalize(&root).unwrap_or(root.clone()));
    let rel = Path::new(&clean_resolved)
        .strip_prefix(&clean_root)
        .ok()
        .map(|p| p.to_string_lossy().replace('\\', "/"));

    if metadata_only {
        return Ok(json!({
            "path": clean_resolved,
            "relative_path": rel,
        }));
    }

    let bytes = fs::read(&resolved).map_err(|_| (500, "Failed to read file".to_string()))?;
    let size = bytes.len();
    let img_mime = image_mime(&bytes);
    if probe {
        if let Some(_) = img_mime {
            if size > 8 * 1024 * 1024 {
                return Err((413, "Image too large".to_string()));
            }
            return Ok(json!({ "available": true }));
        }
        if bytes.iter().take(4096).any(|&b| b == 0) {
            return Err((415, "Binary file".to_string()));
        }
        return Ok(json!({ "available": true }));
    }

    let display_path = rel.clone().unwrap_or_else(|| clean_resolved.clone());
    if let Some(mime) = img_mime {
        if size > 8 * 1024 * 1024 {
            return Err((413, "Image too large to preview".to_string()));
        }
        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
        return Ok(json!({
            "path": clean_resolved,
            "display_path": display_path,
            "project_path": clean_root,
            "size": size,
            "kind": "image",
            "mime_type": mime,
            "data_url": format!("data:{mime};base64,{b64}"),
        }));
    }

    if bytes.iter().take(4096).any(|&b| b == 0) {
        return Err((415, "Binary files cannot be previewed".to_string()));
    }

    let max_bytes = 384 * 1024;
    let truncated = bytes.len() > max_bytes;
    let slice = &bytes[..bytes.len().min(max_bytes)];
    let content = String::from_utf8_lossy(slice).to_string();
    let lang = resolved
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("text")
        .to_lowercase();

    Ok(json!({
        "path": clean_resolved,
        "display_path": display_path,
        "project_path": clean_root,
        "size": size,
        "kind": "text",
        "language": lang,
        "content": content,
        "truncated": truncated,
    }))
}

pub fn image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

pub fn load_background_style() -> Value {
    let path = webui_dir().join("background-style");
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| json!({ "blur": 5, "veil": 88 }))
}

pub fn save_background_style(blur: i64, veil: i64) -> Result<(), String> {
    if !(0..=20).contains(&blur) || !(0..=100).contains(&veil) {
        return Err("Invalid background style".to_string());
    }
    let dir = webui_dir();
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    fs::write(
        dir.join("background-style"),
        json!({ "blur": blur, "veil": veil }).to_string(),
    )
    .map_err(|e| e.to_string())
}
