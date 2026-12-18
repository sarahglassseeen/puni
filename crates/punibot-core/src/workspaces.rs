use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::path::{Component, Path, PathBuf};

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
    fs::write(path, serde_json::to_string_pretty(&state).unwrap_or_default())?;
    Ok(state)
}

pub fn remember_project(project_path: &str) {
    let mut state = read_workspace_state();
    // Folders that are gone only take the places of those that are there.
    state.recent_projects.retain(|p| p != project_path && Path::new(p).is_dir());
    state.recent_projects.insert(0, project_path.to_string());
    state.recent_projects.truncate(20);
    let _ = write_workspace_state(state);
}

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

pub fn clean_win_path_str(s: &str) -> String {
    s.strip_prefix(r"\\?\").unwrap_or(s).to_string()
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

/// Like [`resolve_scoped_path`] for reading: what is in [`read_roots`] may be
/// read even in a restricted scope.
pub fn resolve_read_path(raw: &str, scope: &WorkspaceScope) -> Result<PathBuf, (u16, String)> {
    match resolve_scoped_path(raw, scope) {
        Err((403, msg)) => {
            let mut open = scope.clone();
            open.restrict_to_workspace = false;
            let path = resolve_scoped_path(raw, &open)?;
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

pub fn resolve_scoped_path(raw: &str, scope: &WorkspaceScope) -> Result<PathBuf, (u16, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err((400, "missing path".to_string()));
    }
    let root = PathBuf::from(&scope.project_path);
    let candidate = PathBuf::from(trimmed);
    let joined = if candidate.is_absolute() {
        candidate
    } else {
        root.join(candidate)
    };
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
    let resolved = fs::canonicalize(&normalized).unwrap_or(normalized);
    if scope.restrict_to_workspace {
        let canon_root = fs::canonicalize(&root).unwrap_or(root);
        if !path_is_within(&canon_root, &resolved) {
            return Err((403, "Path is outside the workspace boundary".to_string()));
        }
    }
    Ok(resolved)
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
