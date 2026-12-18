//! Agent Plugins v1 (https://agent-plugins.org), ported from nanobot's
//! `agent/plugins.py`.
//!
//! A plugin is a folder `<workspace>/plugins/<dir>/` with a `plugin.json`
//! manifest, an optional `mcp.json` (stdio servers only) and optional
//! `skills/<name>/SKILL.md`. Nothing from a plugin runs until the user enables
//! it. Enabling writes a marker holding a fingerprint of every file in the
//! package; if the package changes afterwards, the marker no longer matches
//! and the plugin is disabled again until the user re-enables it.

use base64::Engine;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const PLUGIN_SCHEMA: &str = "https://agent-plugins.org/schemas/1.0.0/plugin.schema.json";
pub const MCP_SCHEMA: &str = "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json";
const MAX_LOGO_BYTES: usize = 256 * 1024;
const MCP_SERVER_FIELDS: [&str; 5] = ["type", "command", "args", "env", "cwd"];

#[derive(Debug, Clone, Default)]
pub struct AgentPlugin {
    pub name: String,
    pub root: PathBuf,
    pub description: String,
    pub repository: String,
    pub display_name: String,
    pub category: String,
    pub accent_color: Option<String>,
    /// `data:` URL of the plugin's logo.
    pub logo: Option<String>,
    pub permissions: Vec<String>,
    pub mcp_servers: Vec<String>,
    pub skills: Vec<String>,
    pub enabled: bool,
}

#[derive(Debug, Clone)]
pub struct PluginSkill {
    pub name: String,
    pub path: PathBuf,
    pub content: String,
}

/// `^(?!.*(?:--|\.\.))[a-z0-9](?:[a-z0-9.-]*[a-z0-9])?$`, at most 64 chars.
pub fn valid_name(name: &str) -> bool {
    let b = name.as_bytes();
    if b.is_empty() || b.len() > 64 || name.contains("--") || name.contains("..") {
        return false;
    }
    let edge = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    edge(b[0]) && edge(b[b.len() - 1]) && b.iter().all(|&c| edge(c) || c == b'.' || c == b'-')
}

/// Strip the `\\?\` prefix `canonicalize` adds on Windows (when it is a
/// plain drive path), so child processes and `cmd.exe` accept it.
fn simplify(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        if rest.as_bytes().get(1) == Some(&b':') {
            return PathBuf::from(rest);
        }
    }
    p
}

fn canonical(p: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(p).ok().map(simplify)
}

/// `path` resolved (following links) when it exists, has the wanted kind and
/// stays inside `root` (already canonical).
fn contained(path: &Path, root: &Path, directory: bool) -> Option<PathBuf> {
    let resolved = canonical(path)?;
    let kind_ok = if directory { resolved.is_dir() } else { resolved.is_file() };
    (kind_ok && crate::workspaces::path_is_within(root, &resolved)).then_some(resolved)
}

fn children(root: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(root).map(|rd| rd.flatten().map(|e| e.path()).collect()).unwrap_or_default();
    out.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
    out
}

fn read_object(path: &Path, root: &Path) -> Option<Map<String, Value>> {
    let file = contained(path, root, false)?;
    let text = std::fs::read_to_string(file).ok()?;
    match serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) {
        Ok(Value::Object(m)) => Some(m),
        _ => None,
    }
}

fn string(v: Option<&Value>) -> String {
    v.and_then(Value::as_str).map(|s| s.trim().to_string()).unwrap_or_default()
}

fn accent_color(v: Option<&Value>) -> Option<String> {
    let s = v?.as_str()?;
    (s.len() == 7 && s.starts_with('#') && s[1..].chars().all(|c| c.is_ascii_hexdigit())).then(|| s.to_string())
}

fn plugin_logo(v: Option<&Value>, root: &Path) -> Option<String> {
    let rel = v?.as_str()?.strip_prefix("./")?;
    let file = contained(&root.join(rel), root, false)?;
    let data = std::fs::read(&file).ok()?;
    if data.len() > MAX_LOGO_BYTES {
        return None;
    }
    let ext = file.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    let mime = match ext.as_str() {
        "png" if data.starts_with(b"\x89PNG\r\n\x1a\n") => "png",
        "jpg" | "jpeg" if data.starts_with(b"\xff\xd8\xff") => "jpeg",
        "webp" if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") => "webp",
        _ => return None,
    };
    Some(format!("data:image/{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(data)))
}

fn load_manifest(root: &Path) -> Option<AgentPlugin> {
    let m = read_object(&root.join("plugin.json"), root)?;
    if m.get("$schema").and_then(Value::as_str) != Some(PLUGIN_SCHEMA) {
        return None;
    }
    let name = m.get("name").and_then(Value::as_str).filter(|n| valid_name(n))?.to_string();
    let ext = m.get("extensions").and_then(|e| e.get("dev.nanobot")).filter(|v| v.is_object());
    let get = |k: &str| ext.and_then(|e| e.get(k));
    let display = string(get("displayName"));
    let category = string(get("category"));
    Some(AgentPlugin {
        display_name: if display.is_empty() { name.clone() } else { display },
        category: if category.is_empty() { "Plugin".into() } else { category },
        description: string(m.get("description")),
        repository: string(m.get("repository")),
        accent_color: accent_color(get("accentColor")),
        logo: plugin_logo(get("logo"), root),
        permissions: get("permissions")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect())
            .unwrap_or_default(),
        name,
        root: root.to_path_buf(),
        ..Default::default()
    })
}

fn installed(workspace: &Path) -> Vec<AgentPlugin> {
    let Some(ws) = canonical(workspace) else { return Vec::new() };
    let Some(root) = contained(&ws.join("plugins"), &ws, true) else { return Vec::new() };
    let mut found: BTreeMap<String, Option<AgentPlugin>> = BTreeMap::new();
    for candidate in children(&root) {
        let Some(plugin_root) = contained(&candidate, &root, true) else { continue };
        let Some(p) = load_manifest(&plugin_root) else { continue };
        match found.get_mut(&p.name) {
            // Two folders claim the same identity: trust neither.
            Some(slot) => *slot = None,
            None => {
                found.insert(p.name.clone(), Some(p));
            }
        }
    }
    found.into_values().flatten().collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sha256_hex(data: &[u8]) -> String {
    hex(ring::digest::digest(&ring::digest::SHA256, data).as_ref())
}

/// SHA-256 over every path in the package (sorted), its kind and its bytes.
/// `documents` receives the bytes of the files it names, read in the same
/// pass, so skills load exactly what was fingerprinted.
fn package_fingerprint(root: &Path, mut documents: Option<&mut BTreeMap<PathBuf, Option<Vec<u8>>>>) -> Option<String> {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    let walker = walkdir::WalkDir::new(root).min_depth(1).follow_links(false).sort_by_file_name();
    for entry in walker {
        let entry = entry.ok()?;
        let path = entry.path();
        let rel = path.strip_prefix(root).ok()?.to_string_lossy().replace('\\', "/");
        ctx.update(rel.as_bytes());
        let ft = entry.file_type();
        if ft.is_symlink() {
            ctx.update(b"\0link\0");
            let target = std::fs::read_link(path).ok()?;
            ctx.update(target.to_string_lossy().replace('\\', "/").as_bytes());
        } else if ft.is_file() {
            let content = std::fs::read(path).ok()?;
            ctx.update(b"\0file\0");
            ctx.update(&content);
            if let Some(docs) = documents.as_deref_mut() {
                if let Some(slot) = docs.get_mut(path) {
                    *slot = Some(content);
                }
            }
        } else if ft.is_dir() {
            ctx.update(b"\0dir\0");
        } else {
            return None;
        }
        ctx.update(b"\0");
    }
    Some(hex(ctx.finish().as_ref()))
}

fn activation_marker(p: &AgentPlugin, documents: Option<&mut BTreeMap<PathBuf, Option<Vec<u8>>>>) -> Option<String> {
    let fp = package_fingerprint(&p.root, documents)?;
    // Keys sorted, compact: matches json.dumps(..., sort_keys=True, separators=(",", ":")).
    Some(json!({ "fingerprint": fp, "root": p.root.to_string_lossy() }).to_string())
}

/// `<data>/plugin-data/<sha256(workspace)[:12]>/<plugin>`.
fn plugin_data_dir(workspace: &Path, name: &str, create: bool) -> PathBuf {
    let ws = canonical(workspace).unwrap_or_else(|| workspace.to_path_buf());
    let id = sha256_hex(ws.to_string_lossy().as_bytes());
    let dir = crate::config::data_dir().join("plugin-data").join(&id[..12]).join(name);
    if create {
        let _ = std::fs::create_dir_all(&dir);
    }
    dir
}

fn enabled_fingerprint(workspace: &Path, p: &AgentPlugin, documents: Option<&mut BTreeMap<PathBuf, Option<Vec<u8>>>>) -> Option<String> {
    let marker = plugin_data_dir(workspace, &p.name, false).join("enabled");
    let current = std::fs::read_to_string(&marker).ok()?;
    let Some(activation) = activation_marker(p, documents) else {
        let _ = std::fs::remove_file(&marker);
        return None;
    };
    let fp = serde_json::from_str::<Value>(&activation).ok()?.get("fingerprint")?.as_str()?.to_string();
    if current == activation {
        return Some(fp);
    }
    if current == p.root.to_string_lossy() {
        // Older marker format: upgrade it in place.
        let _ = std::fs::write(&marker, &activation);
        return Some(fp);
    }
    // The package changed since it was enabled.
    let _ = std::fs::remove_file(&marker);
    None
}

fn skill_files(p: &AgentPlugin) -> Vec<(String, PathBuf)> {
    let Some(skills_root) = contained(&p.root.join("skills"), &p.root, true) else { return Vec::new() };
    let mut out = Vec::new();
    for candidate in children(&skills_root) {
        let Some(dir) = contained(&candidate, &skills_root, true) else { continue };
        let Some(file) = contained(&dir.join("SKILL.md"), &p.root, false) else { continue };
        let name = candidate.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        out.push((name, file));
    }
    out
}

fn stdio_command(v: Option<&Value>, root: &Path) -> Option<String> {
    let s = v?.as_str().filter(|s| !s.is_empty())?;
    if let Some(rel) = s.strip_prefix("./") {
        return contained(&root.join(rel), root, false).map(|p| p.to_string_lossy().to_string());
    }
    if s.chars().any(char::is_whitespace) || s.contains('/') || s.contains('\\') {
        return None;
    }
    Some(s.to_string())
}

fn stdio_cwd(v: Option<&Value>, root: &Path, data: &Path) -> Option<PathBuf> {
    let Some(v) = v else { return Some(root.to_path_buf()) };
    let s = v.as_str()?;
    if let Some(rel) = s.strip_prefix("./") {
        return contained(&root.join(rel), root, true);
    }
    for (placeholder, base) in [("${PLUGIN_ROOT}", root), ("${PLUGIN_DATA}", data)] {
        if s == placeholder || s.starts_with(&format!("{placeholder}/")) {
            let rel = s[placeholder.len()..].trim_start_matches('/');
            let candidate = base.join(rel);
            if base == data {
                let _ = std::fs::create_dir_all(&candidate);
            }
            return contained(&candidate, base, true);
        }
    }
    None
}

fn expand(v: &str, root: &Path, data: &Path) -> String {
    v.replace("${PLUGIN_ROOT}", &root.to_string_lossy()).replace("${PLUGIN_DATA}", &data.to_string_lossy())
}

fn plugin_mcp_server(raw: &Value, root: &Path, data: &Path) -> Option<Value> {
    let m = raw.as_object()?;
    if m.keys().any(|k| !MCP_SERVER_FIELDS.contains(&k.as_str())) {
        return None;
    }
    if m.get("type").and_then(Value::as_str) != Some("stdio") {
        return None;
    }
    let command = stdio_command(m.get("command"), root)?;
    let cwd = stdio_cwd(m.get("cwd"), root, data)?;
    let args: Vec<String> = match m.get("args") {
        None => Vec::new(),
        Some(Value::Array(a)) => a.iter().map(|v| v.as_str().map(|s| expand(s, root, data))).collect::<Option<_>>()?,
        Some(_) => return None,
    };
    let mut env = Map::new();
    match m.get("env") {
        None => {}
        Some(Value::Object(e)) => {
            for (k, v) in e {
                if k == "PLUGIN_ROOT" || k == "PLUGIN_DATA" {
                    return None;
                }
                env.insert(k.clone(), json!(expand(v.as_str()?, root, data)));
            }
        }
        Some(_) => return None,
    }
    env.insert("PYTHONDONTWRITEBYTECODE".into(), json!("1"));
    env.insert("PLUGIN_ROOT".into(), json!(root.to_string_lossy()));
    env.insert("PLUGIN_DATA".into(), json!(data.to_string_lossy()));
    Some(json!({
        "type": "stdio",
        "command": command,
        "args": args,
        "env": env,
        "cwd": cwd.to_string_lossy(),
    }))
}

fn plugin_mcp_servers(workspace: &Path, p: &AgentPlugin, create_data: bool) -> BTreeMap<String, Value> {
    let Some(m) = read_object(&p.root.join("mcp.json"), &p.root) else { return BTreeMap::new() };
    let keys_ok = m.len() == 2 && m.contains_key("$schema") && m.contains_key("mcpServers");
    let Some(raw) = m.get("mcpServers").and_then(Value::as_object).filter(|_| keys_ok && m.get("$schema").and_then(Value::as_str) == Some(MCP_SCHEMA)) else {
        return BTreeMap::new();
    };
    let data = plugin_data_dir(workspace, &p.name, create_data);
    let mut out = BTreeMap::new();
    for (name, srv) in raw {
        if name.is_empty() || name.len() > 128 || name.chars().any(|c| (c as u32) < 32) {
            continue;
        }
        if let Some(v) = plugin_mcp_server(srv, &p.root, &data) {
            out.insert(name.clone(), v);
        }
    }
    out
}

/// The host-side MCP server name: the plugin's name when it ships one
/// server, else `plugin--server` ("--" cannot occur in a plugin name).
pub fn mcp_server_name(plugin: &str, server: &str, count: usize) -> String {
    if count == 1 {
        plugin.to_string()
    } else {
        format!("{plugin}--{server}")
    }
}

/// Every installed plugin with its components and enabled state.
pub fn discover(workspace: &Path) -> Vec<AgentPlugin> {
    installed(workspace)
        .into_iter()
        .map(|mut p| {
            p.mcp_servers = plugin_mcp_servers(workspace, &p, false).into_keys().collect();
            p.skills = skill_files(&p).into_iter().map(|(n, _)| n).collect();
            p.enabled = enabled_fingerprint(workspace, &p, None).is_some();
            p
        })
        .collect()
}

pub fn set_enabled(workspace: &Path, name: &str, enabled: bool) -> Result<(), String> {
    let p = installed(workspace).into_iter().find(|p| p.name == name).ok_or_else(|| format!("unknown Agent Plugin '{name}'"))?;
    let marker = plugin_data_dir(workspace, &p.name, true).join("enabled");
    if enabled {
        let activation = activation_marker(&p, None).ok_or_else(|| format!("Agent Plugin '{name}' could not be read"))?;
        std::fs::write(&marker, activation).map_err(|e| e.to_string())?;
    } else {
        let _ = std::fs::remove_file(&marker);
    }
    Ok(())
}

/// MCP servers of enabled plugins, keyed by host name. User config wins on
/// a name collision (the caller merges).
pub fn mcp_servers(workspace: &Path) -> BTreeMap<String, (String, Value)> {
    let mut out = BTreeMap::new();
    for p in installed(workspace) {
        if enabled_fingerprint(workspace, &p, None).is_none() {
            continue;
        }
        let servers = plugin_mcp_servers(workspace, &p, true);
        let count = servers.len();
        for (name, srv) in servers {
            out.insert(mcp_server_name(&p.name, &name, count), (p.name.clone(), srv));
        }
    }
    out
}

/// Skill documents of enabled plugins, read in the same pass that verified
/// the package fingerprint.
pub fn enabled_skills(workspace: &Path) -> Vec<PluginSkill> {
    let mut out = Vec::new();
    for p in installed(workspace) {
        let files = skill_files(&p);
        if files.is_empty() {
            continue;
        }
        let mut docs: BTreeMap<PathBuf, Option<Vec<u8>>> = files.iter().map(|(_, f)| (f.clone(), None)).collect();
        if enabled_fingerprint(workspace, &p, Some(&mut docs)).is_none() {
            continue;
        }
        for (name, file) in files {
            let content = docs
                .get(&file)
                .cloned()
                .flatten()
                .and_then(|b| String::from_utf8(b).ok())
                .map(|s| s.replace("\r\n", "\n").replace('\r', "\n"))
                .unwrap_or_default();
            out.push(PluginSkill { name, path: file, content });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_names() {
        for ok in ["a", "my-plugin", "x.y", "a1-b2.c3"] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in ["", "-a", "a-", "A", "a--b", "a..b", "a_b", ".a", &"a".repeat(65)] {
            assert!(!valid_name(bad), "{bad}");
        }
    }

    #[test]
    fn server_names() {
        assert_eq!(mcp_server_name("notes", "main", 1), "notes");
        assert_eq!(mcp_server_name("notes", "main", 2), "notes--main");
    }
}
