//! Agent Plugins v1 (https://agent-plugins.org), ported from nanobot's
//! `agent/plugins.py`.
//!
//! A plugin is a folder `<workspace>/plugins/<dir>/` with a `plugin.json`
//! manifest, an optional `mcp.json` (stdio servers only) and optional
//! `skills/<name>/SKILL.md`. Nothing from a plugin runs until the user enables
//! it. Enabling writes a marker holding a hash of each file that is run, loaded
//! or read by the model ([`parts`]); if one of them changes afterwards, or
//! another one comes beside them, the plugin is disabled again until the user
//! re-enables it. What a server writes for itself is no change.

use base64::Engine;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

pub const PLUGIN_SCHEMA: &str = "https://agent-plugins.org/schemas/1.0.0/plugin.schema.json";
pub const MCP_SCHEMA: &str = "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json";
const MAX_LOGO_BYTES: usize = 256 * 1024;
const MCP_SERVER_FIELDS: [&str; 5] = ["type", "command", "args", "env", "cwd"];
/// Files that say what is run, and the endings of what can be run or loaded.
const SAY_WHAT_RUNS: [&str; 4] = ["plugin.json", "mcp.json", "package.json", "pyproject.toml"];
const PROGRAMS: &[&str] = &[
    "exe", "com", "dll", "so", "dylib", "node", "pyd", "wasm", "jar", "class", "js", "cjs", "mjs", "jsx", "ts", "cts", "mts", "tsx", "py", "pyw", "pyc", "pyz", "cmd", "bat",
    "ps1", "psm1", "psd1", "vbs", "wsf", "hta", "sh", "bash", "zsh", "fish", "rb", "pl", "php", "lua", "r", "jl", "kts", "exs", "go", "rs", "cs", "csproj", "pth", "scr", "msi",
];
/// What package managers fill for a server while it runs.
const INSTALLED: [&str; 4] = [".venv", "venv", "node_modules", "__pycache__"];
/// What programs write to be faster the next time.
const CACHES: [&str; 2] = ["__pycache__", ".cache"];
/// The texts of a skill.
const TEXTS: [&str; 4] = ["md", "markdown", "mdx", "txt"];
/// What a program keeps, also when its command says where.
const KEPT: [&str; 8] = ["log", "db", "db3", "sqlite", "sqlite3", "lock", "pid", "tmp"];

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

/// SHA-256 over every path in the package (sorted), its kind and its bytes: what the
/// marker held up to version 0.7.2.
fn package_fingerprint(root: &Path) -> Option<String> {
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
            ctx.update(b"\0file\0");
            ctx.update(&std::fs::read(path).ok()?);
        } else if ft.is_dir() {
            ctx.update(b"\0dir\0");
        } else {
            return None;
        }
        ctx.update(b"\0");
    }
    Some(hex(ctx.finish().as_ref()))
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

/// What it means when a file is there that was not when its plugin was approved.
#[derive(Debug, Clone, Copy, PartialEq)]
enum IfNew {
    /// The plugin is another one: a server names it, or it is a skill.
    Changed,
    /// The same where it lies beside something approved: it can be loaded in place of
    /// another without anybody naming it, as `json.py`, or `json/__init__.py`, goes before
    /// Python's own json. In a folder of its own nothing approved asks for it.
    ChangedBeside,
    /// A server has made it.
    Written,
}

fn ending(name: &OsStr) -> String {
    let name = name.to_string_lossy().to_ascii_lowercase();
    name.rsplit_once('.').map(|(_, ending)| ending.to_string()).unwrap_or_default()
}

fn is_program(name: &OsStr) -> bool {
    SAY_WHAT_RUNS.iter().any(|n| name.eq_ignore_ascii_case(n)) || PROGRAMS.contains(&ending(name).as_str())
}

fn is_one_of(name: &OsStr, names: &[&str]) -> bool {
    names.iter().any(|n| name.eq_ignore_ascii_case(n))
}

/// The files of a plugin that its owner approves with it: what can be run or loaded, what
/// the commands of its servers name, and the texts of its skills. All else is data.
/// `installed`: also what package managers have put there. `None`: something cannot be
/// read just now.
fn parts(root: &Path, installed: bool) -> Option<BTreeMap<PathBuf, IfNew>> {
    let left_out = |e: &walkdir::DirEntry| is_one_of(e.file_name(), &CACHES) || !installed && is_one_of(e.file_name(), &INSTALLED);
    let in_skills = |path: &Path| path.strip_prefix(root).ok().and_then(|p| p.components().next()).is_some_and(|c| c.as_os_str().eq_ignore_ascii_case("skills"));
    let mut out = BTreeMap::new();
    for entry in walkdir::WalkDir::new(root).min_depth(1).into_iter().filter_entry(|e| !left_out(e)) {
        let entry = entry.ok()?;
        let (name, path, kind) = (entry.file_name(), entry.path(), entry.file_type());
        let counts = is_program(name) || in_skills(path) && TEXTS.contains(&ending(name).as_str()) || kind.is_symlink() && path.is_dir();
        if counts && !kind.is_dir() {
            out.insert(path.to_path_buf(), IfNew::ChangedBeside);
        }
    }
    for file in named(root)? {
        let name = file.file_name().unwrap_or_default();
        let new = if is_program(name) || ending(name).is_empty() { IfNew::Changed } else { IfNew::Written };
        out.insert(file, new);
    }
    out.extend(skill_files(root).into_iter().map(|(_, file)| (file, IfNew::Changed)));
    Some(out)
}

/// The files in a plugin's folder that the commands of its servers name: `./bin/server`,
/// `${PLUGIN_ROOT}/main`, `--config=settings.yaml`. `None`: see [`parts`].
fn named(root: &Path) -> Option<Vec<PathBuf>> {
    let text = match std::fs::read(root.join("mcp.json")) {
        Ok(text) => String::from_utf8_lossy(&text).into_owned(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(Vec::new()),
        Err(_) => return None,
    };
    let v: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).unwrap_or_default();
    let here = |s: &str| s.replace("${PLUGIN_ROOT}", &root.to_string_lossy());
    let mut out = Vec::new();
    for (_, server) in v.get("mcpServers").and_then(Value::as_object).into_iter().flatten() {
        let cwd = root.join(here(server.get("cwd").and_then(Value::as_str).unwrap_or("")));
        let args = server.get("args").and_then(Value::as_array).into_iter().flatten();
        for word in server.get("command").into_iter().chain(args).filter_map(Value::as_str) {
            let words = [Some(word), word.split_once('=').map(|(_, value)| value)];
            for word in words.into_iter().flatten().map(here) {
                out.extend([root, cwd.as_path()].into_iter().filter_map(|from| file_at(root, &from.join(&word))));
            }
        }
    }
    out.retain(|f| f.file_name().is_some_and(|name| !KEPT.contains(&ending(name).as_str())));
    Some(out)
}

/// The file at a path that a command gives, if it lies in the plugin. Looked up name by
/// name in the lists of the folders: opening an argument like `COM3` or `con` would reach
/// for a device.
fn file_at(root: &Path, path: &Path) -> Option<PathBuf> {
    let mut at = root.to_path_buf();
    for part in path.strip_prefix(root).ok()?.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir if at != root => {
                at.pop();
            }
            Component::Normal(name) => at = children(&at).into_iter().find(|p| p.file_name().is_some_and(|n| n.eq_ignore_ascii_case(name)))?,
            _ => return None,
        }
    }
    contained(&at, root, false)
}

/// The hash of a file, or of where a link to a folder leads.
fn hash_of(file: &Path) -> std::io::Result<String> {
    let bytes = std::fs::read(file).or_else(|e| std::fs::read_link(file).map(|to| to.to_string_lossy().into_owned().into_bytes()).map_err(|_| e))?;
    Ok(sha256_hex(&bytes))
}

fn hashes(root: &Path) -> Option<BTreeMap<PathBuf, String>> {
    parts(root, true)?.into_keys().map(|file| hash_of(&file).ok().map(|hash| (file, hash))).collect()
}

/// Asks again when something cannot be read: an antivirus or a backup holds a file for a
/// moment only.
fn patiently<T>(ask: impl Fn() -> Option<T>) -> Option<T> {
    for _ in 0..3 {
        if let Some(found) = ask() {
            return Some(found);
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    ask()
}

/// A plugin as its owner approved it: the hash of each of its [`parts`].
#[derive(Debug)]
pub struct Approved {
    pub name: String,
    root: PathBuf,
    files: BTreeMap<PathBuf, String>,
}

impl Approved {
    /// Whether a server of the plugin would still run what was approved. Asked right
    /// before one starts. Many write into their own folder while they run (a log, a
    /// database, what they install, build or make): that is no change of the plugin,
    /// and they are started again. (What package managers have put there is looked at
    /// with the settings: it can be a lot.) `None`: a file cannot be read just now.
    pub fn stands(&self) -> Option<bool> {
        self.holds(false)
    }

    fn holds(&self, installed: bool) -> Option<bool> {
        let now = parts(&self.root, installed)?;
        let left_out = |file: &Path| !installed && !now.contains_key(file) && file.strip_prefix(&self.root).is_ok_and(|f| f.iter().any(|name| is_one_of(name, &INSTALLED)));
        for (file, approved) in self.files.iter().filter(|(file, _)| !left_out(file)) {
            match hash_of(file) {
                Ok(hash) if hash == *approved => {}
                Ok(_) => return Some(false),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(false),
                Err(_) => return None,
            }
        }
        let folders: BTreeSet<&Path> = self.files.keys().filter_map(|f| f.parent()).collect();
        let beside = |file: &Path| {
            let up = if file.ends_with("__init__.py") { 2 } else { 1 };
            file.ancestors().nth(up).is_some_and(|d| d == self.root || folders.contains(d))
        };
        let another = |(file, new): (&PathBuf, &IfNew)| !self.files.contains_key(file) && (*new == IfNew::Changed || *new == IfNew::ChangedBeside && beside(file));
        Some(!now.iter().any(another))
    }

    /// The marker of a plugin that is switched on. Written in one go: another thread
    /// may be reading it.
    fn keep(&self, marker: &Path) -> std::io::Result<()> {
        let inside = |file: &Path| Some(file.strip_prefix(&self.root).ok()?.to_string_lossy().replace('\\', "/"));
        let files: BTreeMap<String, &String> = self.files.iter().filter_map(|(file, hash)| Some((inside(file)?, hash))).collect();
        let text = json!({ "files": files, "root": self.root.to_string_lossy() }).to_string();
        crate::remote::tls::atomic_write(marker, text.as_bytes())
    }
}

/// What the owner approved with a plugin, if it is switched on and still that. One that
/// has changed is switched off. One whose files cannot be read just now is not: its
/// servers are asked for again before they start ([`Approved::stands`]).
fn approved(workspace: &Path, p: &AgentPlugin) -> Option<Approved> {
    let marker = plugin_data_dir(workspace, &p.name, false).join("enabled");
    let kept = std::fs::read_to_string(&marker).ok()?;
    let v: Value = serde_json::from_str(&kept).unwrap_or_default();
    let root = p.root.to_string_lossy();
    let of = |files| Approved { name: p.name.clone(), root: p.root.clone(), files };
    if let Some(files) = v.get("files").and_then(Value::as_object) {
        let approved = of(files.iter().map(|(file, hash)| (p.root.join(file), string(Some(hash)))).collect());
        if v.get("root").and_then(Value::as_str) == Some(&*root) && patiently(|| approved.holds(true)) != Some(false) {
            return Some(approved);
        }
    } else {
        // Up to version 0.7.2 the marker held one hash over every file, and nanobot's
        // first one only the folder. (What changes between the two looks is in the second.)
        let (files, whole) = patiently(|| Some((hashes(&p.root)?, package_fingerprint(&p.root)?)))?;
        if kept == *root || kept == json!({ "fingerprint": whole, "root": root }).to_string() {
            let approved = of(files);
            let _ = approved.keep(&marker);
            return Some(approved);
        }
    }
    // The package changed since it was enabled.
    let _ = std::fs::remove_file(&marker);
    None
}

fn skill_files(root: &Path) -> Vec<(String, PathBuf)> {
    let Some(skills_root) = contained(&root.join("skills"), root, true) else { return Vec::new() };
    let mut out = Vec::new();
    for candidate in children(&skills_root) {
        let Some(dir) = contained(&candidate, &skills_root, true) else { continue };
        let Some(file) = contained(&dir.join("SKILL.md"), root, false) else { continue };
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
            p.skills = skill_files(&p.root).into_iter().map(|(n, _)| n).collect();
            p.enabled = approved(workspace, &p).is_some();
            p
        })
        .collect()
}

pub fn set_enabled(workspace: &Path, name: &str, enabled: bool) -> Result<(), String> {
    let p = installed(workspace).into_iter().find(|p| p.name == name).ok_or_else(|| format!("unknown Agent Plugin '{name}'"))?;
    let marker = plugin_data_dir(workspace, &p.name, true).join("enabled");
    if enabled {
        let files = patiently(|| hashes(&p.root)).ok_or_else(|| format!("Agent Plugin '{name}' could not be read"))?;
        Approved { name: p.name, root: p.root, files }.keep(&marker).map_err(|e| e.to_string())?;
    } else {
        let _ = std::fs::remove_file(&marker);
    }
    Ok(())
}

/// MCP servers of enabled plugins, keyed by host name. User config wins on
/// a name collision (the caller merges).
pub fn mcp_servers(workspace: &Path) -> BTreeMap<String, (Arc<Approved>, Value)> {
    let mut out = BTreeMap::new();
    for p in installed(workspace) {
        let Some(approved) = approved(workspace, &p).map(Arc::new) else { continue };
        let servers = plugin_mcp_servers(workspace, &p, true);
        let count = servers.len();
        for (name, srv) in servers {
            out.insert(mcp_server_name(&p.name, &name, count), (approved.clone(), srv));
        }
    }
    out
}

/// Skill documents of enabled plugins, each as it was approved.
pub fn enabled_skills(workspace: &Path) -> Vec<PluginSkill> {
    let mut out = Vec::new();
    for p in installed(workspace) {
        let files = skill_files(&p.root);
        if files.is_empty() {
            continue;
        }
        let Some(approved) = approved(workspace, &p) else { continue };
        for (name, file) in files {
            // (One that cannot be read just now, or was written anew this very moment, is
            // left out.)
            let Some(text) = std::fs::read(&file).ok().filter(|text| approved.files.get(&file) == Some(&sha256_hex(text))) else { continue };
            let content = String::from_utf8(text).unwrap_or_default().replace("\r\n", "\n").replace('\r', "\n");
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

    #[test]
    fn a_plugin_stands_while_its_programs_do() {
        let dir = std::env::temp_dir().join(format!("puni-plugin-stands-{}", uuid::Uuid::new_v4().simple()));
        let plugin = dir.join("plugins").join("diary");
        let put = |file: &str, text: &str| {
            let file = plugin.join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        };
        put("plugin.json", &json!({ "$schema": PLUGIN_SCHEMA, "name": "diary" }).to_string());
        put("mcp.json", &json!({ "$schema": MCP_SCHEMA, "mcpServers": { "main": { "type": "stdio", "command": "python", "args": ["src/server.py"] } } }).to_string());
        put("src/server.py", "1");
        put("data.db", "1");
        set_enabled(&dir, "diary", true).unwrap();
        let approved = mcp_servers(&dir)["diary"].0.clone();
        assert_eq!((approved.name.as_str(), approved.stands()), ("diary", Some(true)));
        // What it writes, installs, builds and makes while it runs.
        for file in [
            "server.log", "data.db", "data.db-wal", "src/cache.json", "uv.lock", ".venv/Scripts/python.exe", ".venv/Lib/site-packages/six.py", "node_modules/x/index.js",
            "src/__pycache__/server.pyc", "dist/index.js", "target/debug/diary.exe", "answers/plot.py",
        ] {
            put(file, "2");
            assert_eq!(approved.stands(), Some(true), "{file}");
        }
        // What was approved, and what would be loaded beside it.
        for file in ["src/server.py", "mcp.json", "plugin.json", "package.json", "src/json.py", "src/json/__init__.py", "python.cmd"] {
            let was = std::fs::read(plugin.join(file)).ok();
            put(file, "2");
            assert_eq!(approved.stands(), Some(false), "{file}");
            match was {
                Some(was) => std::fs::write(plugin.join(file), was).unwrap(),
                None => std::fs::remove_file(plugin.join(file)).unwrap(),
            }
            assert_eq!(approved.stands(), Some(true), "{file}");
        }
        std::fs::remove_file(plugin.join("src/server.py")).unwrap();
        assert_eq!(approved.stands(), Some(false));
        // Not there at all, as on a drive that is away: nobody can say.
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(approved.stands(), None);
    }

    /// What PUNI looks at when it starts, when settings are saved, when skills are
    /// collected and on Settings -> Plugins.
    #[test]
    fn a_plugin_stays_on_while_it_only_writes_data() {
        let dir = std::env::temp_dir().join(format!("puni-plugin-on-{}", uuid::Uuid::new_v4().simple()));
        let plugin = dir.join("plugins").join("diary");
        let put = |file: &str, text: &str| {
            let file = plugin.join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        };
        let manifest = |words: &str| json!({ "$schema": PLUGIN_SCHEMA, "name": "diary", "description": words }).to_string();
        let servers = |port: &str| {
            let main = json!({ "type": "stdio", "command": "python", "args": ["src/server.py", "--db=${PLUGIN_ROOT}/data.db", "--state", "${PLUGIN_ROOT}/state.json", "--port", port] });
            json!({ "$schema": MCP_SCHEMA, "mcpServers": { "main": main, "other": { "type": "stdio", "command": "./bin/start" } } }).to_string()
        };
        put("plugin.json", &manifest("a"));
        put("mcp.json", &servers("COM3"));
        for file in ["src/server.py", "bin/start", "data.db", "skills/notes/SKILL.md", "skills/notes/how.md", "node_modules/x/index.js"] {
            put(file, "1");
        }
        // As each of the callers sees it.
        let on = || {
            let on = discover(&dir)[0].enabled;
            assert_eq!((mcp_servers(&dir).len(), enabled_skills(&dir).len()), if on { (2, 1) } else { (0, 0) });
            on
        };
        assert!(!on());
        set_enabled(&dir, "diary", true).unwrap();
        for file in [
            "server.log", "data.db", "data.db-wal", "state.json", "src/cache.json", "uv.lock", "src/__pycache__/server.pyc", "node_modules/.cache/x.js", "node_modules/.package-lock.json",
            "node_modules/y/index.js", ".venv/Lib/site-packages/six.py", "dist/index.js", "answers/plot.py", "skills/notes/used.json",
        ] {
            for text in ["2", "3"] {
                put(file, text);
                assert!(on(), "{file}");
            }
        }
        // What was approved, and what would be loaded or read beside it.
        let changed: [(&str, String); 10] = [
            ("plugin.json", manifest("b")), ("mcp.json", servers("COM4")), ("src/server.py", "2".into()), ("bin/start", "2".into()), ("node_modules/x/index.js", "2".into()),
            ("skills/notes/SKILL.md", "2".into()), ("skills/notes/how.md", "2".into()), ("skills/other/SKILL.md", "2".into()), ("src/json.py", "2".into()), ("package.json", "{}".into()),
        ];
        for (file, text) in changed {
            let was = std::fs::read(plugin.join(file)).ok();
            put(file, &text);
            assert!(!on(), "{file}");
            match was {
                Some(was) => std::fs::write(plugin.join(file), was).unwrap(),
                None => std::fs::remove_file(plugin.join(file)).unwrap(),
            }
            // Until its owner switches it on again.
            assert!(!on(), "{file}");
            set_enabled(&dir, "diary", true).unwrap();
            assert!(on(), "{file}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The marker of 0.7.2 held one hash over every file.
    #[test]
    fn a_marker_of_072_stays_good() {
        let dir = std::env::temp_dir().join(format!("puni-plugin-072-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(dir.join("tree").join("b")).unwrap();
        std::fs::write(dir.join("tree").join("a.py"), "1").unwrap();
        std::fs::write(dir.join("tree").join("b").join("c.txt"), "2").unwrap();
        assert_eq!(package_fingerprint(&dir.join("tree")).as_deref(), Some("1fbb04dd66dee2f0dd466406eb384e27560d0157a41760c5c7cf8416c3577b6d"));

        let plugin = dir.join("plugins").join("diary");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(plugin.join("plugin.json"), json!({ "$schema": PLUGIN_SCHEMA, "name": "diary" }).to_string()).unwrap();
        std::fs::write(plugin.join("server.py"), "1").unwrap();
        let on = || discover(&dir)[0].enabled;
        let root = installed(&dir)[0].root.clone();
        let marker = plugin_data_dir(&dir, "diary", true).join("enabled");
        let old = || json!({ "fingerprint": package_fingerprint(&root).unwrap(), "root": root.to_string_lossy() }).to_string();
        for (word, kept) in [("changed", old()), ("changed again", root.to_string_lossy().into_owned())] {
            std::fs::write(&marker, kept).unwrap();
            assert!(on());
            // From now on it writes what it likes, and is what it was.
            std::fs::write(plugin.join("server.log"), "started").unwrap();
            assert!(on());
            std::fs::write(plugin.join("server.py"), word).unwrap();
            assert!(!on() && !marker.exists());
        }
        // Changed before this version looked at it.
        std::fs::write(&marker, old()).unwrap();
        std::fs::write(plugin.join("server.py"), "3").unwrap();
        assert!(!on() && !marker.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An antivirus holds a file, or the server its database: that is no change.
    #[cfg(windows)]
    #[test]
    fn a_file_that_is_held_switches_no_plugin_off() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = std::env::temp_dir().join(format!("puni-plugin-held-{}", uuid::Uuid::new_v4().simple()));
        let plugin = dir.join("plugins").join("diary");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(plugin.join("plugin.json"), json!({ "$schema": PLUGIN_SCHEMA, "name": "diary" }).to_string()).unwrap();
        std::fs::write(plugin.join("mcp.json"), json!({ "$schema": MCP_SCHEMA, "mcpServers": { "main": { "type": "stdio", "command": "python", "args": ["server.py"] } } }).to_string()).unwrap();
        for file in ["server.py", "data.db"] {
            std::fs::write(plugin.join(file), "1").unwrap();
        }
        set_enabled(&dir, "diary", true).unwrap();
        let hold = |file: &str| std::fs::OpenOptions::new().read(true).share_mode(0).open(plugin.join(file)).unwrap();
        for (file, stands) in [("server.py", None), ("data.db", Some(true))] {
            let held = hold(file);
            assert!(discover(&dir)[0].enabled, "{file}");
            assert_eq!(mcp_servers(&dir)["diary"].0.stands(), stands, "{file}");
            drop(held);
            assert_eq!(mcp_servers(&dir)["diary"].0.stands(), Some(true), "{file}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
