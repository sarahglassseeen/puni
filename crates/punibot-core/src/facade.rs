//! Facade Code sidecar integration: binary discovery, verified v0.1.1 release
//! installer, automatic `facade-mcp` registration, typed CLI wrappers, and
//! `/facade` / `/team` slash commands.

use serde_json::{json, Value};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use crate::config::{data_dir, save_config, Config};
use crate::state::AppState;

pub const KEY: &str = "facade";
pub const MCP_SERVER_NAME: &str = "facade";
pub const RELEASE_VERSION: &str = "0.1.1";

const RELEASE_BASE_URL: &str =
    "https://github.com/y5ez3g/facadecode/releases/download/framework%2F0.1.1";
const READ_TIMEOUT: Duration = Duration::from_secs(15);
const ACTION_TIMEOUT: Duration = Duration::from_secs(45);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(180);

pub const BUILTIN_CLIS: &[(&str, &str)] = &[
    ("claude", "Claude Code"),
    ("codex", "Codex"),
    ("agy", "Antigravity CLI"),
    ("opencode", "OpenCode"),
    ("qoder", "Qoder CLI"),
    ("kiro-cli", "Kiro CLI"),
    ("copilot", "GitHub Copilot CLI"),
    ("pi", "Pi"),
    ("omp", "Oh My Pi"),
    ("muse", "Muse Code"),
    ("grok", "Grok Build"),
    ("devin", "Devin CLI"),
];

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub enabled: bool,
    pub home: String,
    pub custom_dir: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: true,
            home: String::new(),
            custom_dir: String::new(),
        }
    }
}

impl Settings {
    pub fn from_config(cfg: &Config) -> Self {
        let d = Self::default();
        let Some(obj) = cfg.extra.get(KEY).and_then(Value::as_object) else {
            return d;
        };
        let enabled = obj.get("enabled").and_then(Value::as_bool).unwrap_or(d.enabled);
        let home = obj
            .get("home")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        let custom_dir = obj
            .get("customDir")
            .or_else(|| obj.get("custom_dir"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        Self {
            enabled,
            home,
            custom_dir,
        }
    }

    pub fn write(&self, cfg: &mut Config) {
        let mut obj = cfg
            .extra
            .get(KEY)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        obj.insert("enabled".into(), json!(self.enabled));
        obj.insert("home".into(), json!(self.home.trim()));
        obj.insert("customDir".into(), json!(self.custom_dir.trim()));
        obj.remove("custom_dir");
        cfg.extra.insert(KEY.into(), Value::Object(obj));
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct BinaryInfo {
    pub facade: Option<PathBuf>,
    pub facade_mcp: Option<PathBuf>,
    pub source: String,
    pub version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct FacadeStatus {
    pub installed: bool,
    pub enabled: bool,
    pub facade_path: Option<PathBuf>,
    pub mcp_path: Option<PathBuf>,
    pub version: String,
    pub daemon_running: bool,
    pub home: String,
    pub agent_count: usize,
    pub raw: String,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct FacadeAgent {
    pub id: String,
    pub name: String,
    pub reference: String,
    pub cli: String,
    pub state: String,
    pub machine: String,
    pub workdir: String,
    pub summary: String,
    pub running: bool,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct FacadeMachine {
    pub name: String,
    pub host: String,
    pub state: String,
    pub raw: String,
}

// ---------------------------------------------------------------------------
// Binary discovery & MCP auto-registration

fn exe_names(base: &str) -> Vec<String> {
    if cfg!(windows) {
        vec![format!("{base}.exe"), base.to_string()]
    } else {
        vec![base.to_string(), format!("{base}.exe")]
    }
}

fn find_in_dir(dir: &Path, base: &str) -> Option<PathBuf> {
    for name in exe_names(base) {
        let p = dir.join(name);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

pub fn managed_bin_dir() -> PathBuf {
    data_dir().join("facade").join("bin")
}

/// Ordered candidate directories used by [`detect_binaries`].
pub fn candidate_dirs(cfg: &Config) -> Vec<(PathBuf, &'static str)> {
    let settings = Settings::from_config(cfg);
    let mut dirs = Vec::new();
    if !settings.custom_dir.is_empty() {
        dirs.push((PathBuf::from(&settings.custom_dir), "custom"));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            dirs.push((parent.join("facade"), "bundled"));
            dirs.push((parent.to_path_buf(), "adjacent"));
        }
    }
    dirs.push((managed_bin_dir(), "managed"));
    if let Some(home) = dirs::home_dir() {
        dirs.push((home.join(".facade").join("bin"), "home"));
        dirs.push((home.join(".local").join("bin"), "local_bin"));
    }
    dirs
}

/// Pure helper allowing deterministic tests of discovery precedence.
pub fn detect_binaries_from(
    dirs: &[(PathBuf, &'static str)],
    path_lookup: impl Fn(&str) -> Option<PathBuf>,
) -> BinaryInfo {
    let mut facade: Option<(PathBuf, &'static str)> = None;
    let mut facade_mcp: Option<(PathBuf, &'static str)> = None;
    for (dir, label) in dirs {
        if facade.is_none() {
            if let Some(p) = find_in_dir(dir, "facade") {
                facade = Some((p, *label));
            }
        }
        if facade_mcp.is_none() {
            if let Some(p) = find_in_dir(dir, "facade-mcp") {
                facade_mcp = Some((p, *label));
            }
        }
        if facade.is_some() && facade_mcp.is_some() {
            break;
        }
    }
    if facade.is_none() {
        if let Some(p) = path_lookup("facade") {
            facade = Some((p, "path"));
        }
    }
    if facade_mcp.is_none() {
        if let Some(p) = path_lookup("facade-mcp") {
            facade_mcp = Some((p, "path"));
        }
    }
    let source = facade
        .as_ref()
        .or(facade_mcp.as_ref())
        .map(|(_, s)| (*s).to_string())
        .unwrap_or_default();
    BinaryInfo {
        facade: facade.map(|(p, _)| p),
        facade_mcp: facade_mcp.map(|(p, _)| p),
        source,
        version: None,
    }
}

pub fn detect_binaries(cfg: &Config) -> BinaryInfo {
    let dirs = candidate_dirs(cfg);
    detect_binaries_from(&dirs, crate::coding::cli_agents::which)
}

/// Returns the auto-registered stdio MCP server entry for `facade-mcp`,
/// or `None` when disabled or when `facade-mcp` is not installed.
pub fn mcp_server_entry(cfg: &Config) -> Option<Value> {
    let settings = Settings::from_config(cfg);
    if !settings.enabled {
        return None;
    }
    let mcp_path = detect_binaries(cfg).facade_mcp?;
    let mut entry = json!({
        "command": mcp_path.to_string_lossy().to_string(),
        "args": [],
    });
    if !settings.home.is_empty() {
        entry["env"] = json!({ "FACADE_HOME": settings.home });
    }
    Some(entry)
}

// ---------------------------------------------------------------------------
// Release download & SHA-256 verified extraction

fn release_asset_name() -> Result<&'static str, String> {
    if cfg!(windows) {
        if cfg!(target_arch = "aarch64") {
            Ok("facade-framework-win32-arm64.zip")
        } else if cfg!(target_arch = "x86_64") {
            Ok("facade-framework-win32-x64.zip")
        } else {
            Err("Unsupported Windows CPU architecture for Facade Code release".into())
        }
    } else {
        Err("Automatic Facade Code installation currently supports Windows x64/arm64 releases".into())
    }
}

/// Parses a `SHA256SUMS` file and returns the expected lowercase hex digest for `asset`.
pub fn parse_sha256_sums(sums: &str, asset: &str) -> Option<String> {
    let asset_lc = asset.to_ascii_lowercase();
    for line in sums.lines() {
        let line = line.trim().trim_start_matches('\u{feff}');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else { continue };
        let Some(raw_name) = parts.next() else { continue };
        if hash.len() != 64 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
            continue;
        }
        let name = raw_name.trim_start_matches('*').trim_start_matches("./");
        let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
        if name.eq_ignore_ascii_case(&asset_lc) || base.eq_ignore_ascii_case(&asset_lc) {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn verify_sha256(bytes: &[u8], expected_hex: &str) -> Result<(), String> {
    let actual = sha256_hex(bytes);
    if actual.eq_ignore_ascii_case(expected_hex.trim()) {
        Ok(())
    } else {
        Err(format!(
            "SHA-256 mismatch: expected {}, got {}",
            expected_hex.trim().to_ascii_lowercase(),
            actual
        ))
    }
}

/// Extracts a zip archive into `dest`, rejecting path traversal entries and
/// flattening a single top-level wrapper folder when present.
pub fn extract_zip_bytes(zip_bytes: &[u8], dest: &Path) -> Result<(), String> {
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|e| format!("Failed to create parent dir: {e}"))?;
    let staging = parent.join(format!("bin.tmp-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&staging).map_err(|e| format!("Failed to create staging dir: {e}"))?;

    let result = (|| -> Result<(), String> {
        let cursor = std::io::Cursor::new(zip_bytes);
        let mut archive = zip::ZipArchive::new(cursor).map_err(|e| format!("Invalid zip archive: {e}"))?;
        for i in 0..archive.len() {
            let mut file = archive.by_index(i).map_err(|e| format!("Zip entry error: {e}"))?;
            let Some(rel) = file.enclosed_name() else {
                return Err(format!("Unsafe zip entry rejected: {}", file.name()));
            };
            let out_path = staging.join(rel);
            if file.is_dir() {
                std::fs::create_dir_all(&out_path)
                    .map_err(|e| format!("Failed to create directory {}: {e}", out_path.display()))?;
                continue;
            }
            if let Some(p) = out_path.parent() {
                std::fs::create_dir_all(p)
                    .map_err(|e| format!("Failed to create directory {}: {e}", p.display()))?;
            }
            let mut buf = Vec::new();
            file.read_to_end(&mut buf)
                .map_err(|e| format!("Failed reading zip entry {}: {e}", file.name()))?;
            std::fs::write(&out_path, &buf)
                .map_err(|e| format!("Failed writing {}: {e}", out_path.display()))?;
            #[cfg(unix)]
            if let Some(mode) = file.unix_mode() {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&out_path, std::fs::Permissions::from_mode(mode));
            }
        }

        let entries: Vec<PathBuf> = std::fs::read_dir(&staging)
            .map_err(|e| format!("Failed reading staging dir: {e}"))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .collect();
        let source_root = if entries.len() == 1 && entries[0].is_dir() {
            entries[0].clone()
        } else {
            staging.clone()
        };

        std::fs::create_dir_all(dest).map_err(|e| format!("Failed creating {}: {e}", dest.display()))?;
        copy_dir_recursive(&source_root, dest)?;
        Ok(())
    })();

    let _ = std::fs::remove_dir_all(&staging);
    result
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dst).map_err(|e| format!("Failed creating {}: {e}", dst.display()))?;
    for entry in std::fs::read_dir(src).map_err(|e| format!("Failed reading {}: {e}", src.display()))? {
        let entry = entry.map_err(|e| format!("Directory entry error: {e}"))?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else {
            if to.exists() {
                let _ = std::fs::remove_file(&to);
            }
            std::fs::copy(&from, &to)
                .map_err(|e| format!("Failed installing {}: {e}", to.display()))?;
        }
    }
    Ok(())
}

pub async fn install_latest(http: &reqwest::Client) -> Result<BinaryInfo, String> {
    let asset = release_asset_name()?;
    let sums_url = format!("{RELEASE_BASE_URL}/SHA256SUMS");
    let zip_url = format!("{RELEASE_BASE_URL}/{asset}");

    let sums_resp = http
        .get(&sums_url)
        .timeout(DOWNLOAD_TIMEOUT)
        .send()
        .await
        .map_err(|e| format!("Failed to download SHA256SUMS: {e}"))?;
    if !sums_resp.status().is_success() {
        return Err(format!("Failed to download SHA256SUMS: HTTP {}", sums_resp.status()));
    }
    let sums_text = sums_resp
        .text()
        .await
        .map_err(|e| format!("Failed to read SHA256SUMS: {e}"))?;
    let expected = parse_sha256_sums(&sums_text, asset)
        .ok_or_else(|| format!("SHA256SUMS does not contain an entry for {asset}"))?;

    let zip_resp = http
        .get(&zip_url)
        .timeout(DOWNLOAD_TIMEOUT)
        .send()
        .await
        .map_err(|e| format!("Failed to download {asset}: {e}"))?;
    if !zip_resp.status().is_success() {
        return Err(format!("Failed to download {asset}: HTTP {}", zip_resp.status()));
    }
    let zip_bytes = zip_resp
        .bytes()
        .await
        .map_err(|e| format!("Failed to read {asset}: {e}"))?;

    verify_sha256(&zip_bytes, &expected)?;

    let bin_dir = managed_bin_dir();
    let zip_vec = zip_bytes.to_vec();
    tokio::task::spawn_blocking(move || extract_zip_bytes(&zip_vec, &bin_dir))
        .await
        .map_err(|e| format!("Install task failed: {e}"))??;

    let info = detect_binaries_from(&[(managed_bin_dir(), "managed")], |_| None);
    if info.facade.is_none() || info.facade_mcp.is_none() {
        return Err(format!(
            "Extracted Facade archive into {}, but facade or facade-mcp executable was missing",
            managed_bin_dir().display()
        ));
    }
    Ok(info)
}

// ---------------------------------------------------------------------------
// Subprocess helper

struct CmdOutput {
    ok: bool,
    stdout: String,
    stderr: String,
}

impl CmdOutput {
    fn combined(&self) -> String {
        let out = self.stdout.trim();
        let err = self.stderr.trim();
        match (out.is_empty(), err.is_empty()) {
            (false, true) => out.to_string(),
            (true, false) => err.to_string(),
            (false, false) => format!("{out}\n{err}"),
            (true, true) => String::new(),
        }
    }
}

fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                while let Some(nc) = chars.next() {
                    if ('@'..='~').contains(&nc) {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

async fn run_facade(
    cfg: &Config,
    args: &[String],
    timeout: Duration,
    cwd: Option<&Path>,
) -> Result<CmdOutput, String> {
    let info = detect_binaries(cfg);
    let exe = info
        .facade
        .ok_or_else(|| "Facade Code (facade.exe) is not installed".to_string())?;
    let settings = Settings::from_config(cfg);

    let mut cmd = tokio::process::Command::new(&exe);
    crate::proc::hide(&mut cmd);
    // Never inherit FACADE_AGENT so PUNI acts as the host, not a managed child agent.
    cmd.env_remove("FACADE_AGENT");
    if !settings.home.is_empty() {
        cmd.env("FACADE_HOME", &settings.home);
    }
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let output = tokio::time::timeout(timeout, cmd.output())
        .await
        .map_err(|_| format!("facade {} timed out after {}s", args.join(" "), timeout.as_secs()))?
        .map_err(|e| format!("Failed to run {}: {e}", exe.display()))?;

    Ok(CmdOutput {
        ok: output.status.success(),
        stdout: String::from_utf8_lossy(&output.stdout).to_string(),
        stderr: String::from_utf8_lossy(&output.stderr).to_string(),
    })
}

// ---------------------------------------------------------------------------
// Output parsers (matched verbatim against Facade Framework v0.1.1 CLI output)

fn split_label_value(line: &str) -> Option<(&str, &str)> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == b' ' && bytes[i + 1] == b' ' {
            let key = trimmed[..i].trim();
            let val = trimmed[i..].trim();
            if !key.is_empty() && !val.is_empty() {
                return Some((key, val));
            }
            return None;
        }
        i += 1;
    }
    None
}

fn split_gap_3(line: &str) -> Vec<String> {
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut spaces = 0usize;
    for ch in line.chars() {
        if ch == ' ' {
            spaces += 1;
        } else {
            if spaces >= 3 {
                cells.push(cur.trim().to_string());
                cur.clear();
            } else if spaces > 0 && !cur.is_empty() {
                for _ in 0..spaces {
                    cur.push(' ');
                }
            }
            spaces = 0;
            cur.push(ch);
        }
    }
    let tail = cur.trim();
    if !tail.is_empty() || !cells.is_empty() {
        cells.push(tail.to_string());
    }
    cells
}

fn parse_table_rows(clean: &str, expected_headers: &[&str]) -> Vec<(String, Vec<String>)> {
    let mut lines = clean.lines().filter(|l| !l.trim().is_empty());
    let Some(header_line) = lines.next() else {
        return Vec::new();
    };
    // Locate exact char offsets of each column header in the rendered header line.
    let mut col_starts: Vec<usize> = Vec::with_capacity(expected_headers.len());
    let mut search_from_byte = 0usize;
    let mut header_ok = true;
    for name in expected_headers {
        let Some(rel) = header_line[search_from_byte..].find(name) else {
            header_ok = false;
            break;
        };
        let byte_idx = search_from_byte + rel;
        let char_idx = header_line[..byte_idx].chars().count();
        col_starts.push(char_idx);
        search_from_byte = byte_idx + name.len();
    }
    if !header_ok {
        return Vec::new();
    }

    let mut out = Vec::new();
    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let chars: Vec<char> = line.chars().collect();
        // Verify fixed-width offsets land cleanly on a space boundary (guards against wide CJK/emoji drift).
        let aligned = col_starts.iter().enumerate().skip(1).all(|(_, &start)| {
            start >= chars.len() || (start > 0 && chars[start - 1] == ' ')
        });
        let cols: Vec<String> = if aligned {
            let mut row = Vec::with_capacity(col_starts.len());
            for i in 0..col_starts.len() {
                let s = col_starts[i];
                let e = col_starts.get(i + 1).copied().unwrap_or(chars.len());
                if s >= chars.len() {
                    row.push(String::new());
                } else {
                    let end = e.min(chars.len());
                    row.push(chars[s..end].iter().collect::<String>().trim().to_string());
                }
            }
            row
        } else {
            split_gap_3(trimmed)
        };
        if cols.iter().all(|c| c.is_empty()) {
            continue;
        }
        out.push((trimmed.to_string(), cols));
    }
    out
}

fn cell_opt(cols: &[String], idx: usize) -> String {
    match cols.get(idx).map(|s| s.trim()) {
        Some("") | Some("-") | None => String::new(),
        Some(v) => v.to_string(),
    }
}

pub fn parse_status(raw: &str) -> (bool, String, usize, String) {
    let clean = strip_ansi(raw);
    let mut daemon_running = false;
    let mut home = String::new();
    let mut agent_count = 0usize;
    let mut version = String::new();
    let mut in_available_clis = false;

    for line in clean.lines() {
        let t = line.trim();
        if t.is_empty() {
            in_available_clis = false;
            continue;
        }
        if t.eq_ignore_ascii_case("available clis") {
            in_available_clis = true;
            continue;
        }
        if in_available_clis {
            continue;
        }
        if let Some(rest) = t.strip_prefix("Facade Framework ") {
            if let Some((ver, _machine)) = rest.split_once(" is running on ") {
                daemon_running = true;
                if version.is_empty() {
                    version = ver.trim().to_string();
                }
            }
            continue;
        }
        if let Some((k, v)) = split_label_value(t) {
            match k.to_ascii_lowercase().as_str() {
                "active agents" => {
                    if let Some(n) = v.split_whitespace().next().and_then(|s| s.parse::<usize>().ok()) {
                        agent_count = n;
                    }
                }
                "cli version" => {
                    version = v.to_string();
                }
                "home" => {
                    home = v.to_string();
                }
                "daemon pid" => {
                    if v != "-" && v.parse::<u64>().is_ok() {
                        daemon_running = true;
                    }
                }
                _ => {}
            }
        }
    }
    (daemon_running, home, agent_count, version)
}

fn is_running_state(state: &str) -> bool {
    let s = state.trim().to_ascii_lowercase();
    matches!(
        s.as_str(),
        "starting"
            | "working"
            | "waiting for you"
            | "just finished"
            | "idle"
            | "online"
            | "running"
            | "active"
            | "alive"
            | "busy"
            | "up"
    )
}

const ROSTER_HEADERS: &[&str] = &[
    "Name",
    "Reference",
    "State",
    "CLI",
    "Type",
    "Working directory",
    "Started",
    "Session",
];

pub fn parse_agent_list(raw: &str) -> Vec<FacadeAgent> {
    let clean = strip_ansi(raw);
    if clean.trim().is_empty() {
        return Vec::new();
    }
    let rows = parse_table_rows(&clean, ROSTER_HEADERS);
    let mut agents = Vec::with_capacity(rows.len());
    for (_raw_line, cols) in rows {
        let name = cell_opt(&cols, 0);
        let reference = cell_opt(&cols, 1);
        if name.is_empty() && reference.is_empty() {
            continue;
        }
        let state = cell_opt(&cols, 2);
        let cli = cell_opt(&cols, 3);
        let kind = cell_opt(&cols, 4);
        let workdir = cell_opt(&cols, 5);
        let started = cell_opt(&cols, 6);
        let session = cell_opt(&cols, 7);
        let (id, machine) = match reference.split_once('@') {
            Some((a, m)) => (a.to_string(), m.to_string()),
            None => (reference.clone(), String::new()),
        };
        let summary_parts: Vec<&str> = [kind.as_str(), started.as_str(), session.as_str()]
            .into_iter()
            .filter(|p| !p.is_empty())
            .collect();
        agents.push(FacadeAgent {
            id,
            name,
            reference,
            cli,
            running: is_running_state(&state),
            state,
            machine,
            workdir,
            summary: summary_parts.join(" · "),
        });
    }
    agents
}

const MACHINE_HEADERS: &[&str] = &["Name", "ID", "State", "Version", "Route", "Saved"];

pub fn parse_machine_list(raw: &str) -> Vec<FacadeMachine> {
    let clean = strip_ansi(raw);
    if clean.trim().is_empty() {
        return Vec::new();
    }
    let rows = parse_table_rows(&clean, MACHINE_HEADERS);
    let mut out = Vec::with_capacity(rows.len());
    for (raw_line, cols) in rows {
        let name = cell_opt(&cols, 0);
        if name.is_empty() {
            continue;
        }
        let id = cell_opt(&cols, 1);
        let state = cell_opt(&cols, 2);
        let route = cell_opt(&cols, 4);
        let host = match (id.is_empty(), route.is_empty()) {
            (false, false) => format!("{id} · {route}"),
            (false, true) => id,
            (true, false) => route,
            (true, true) => String::new(),
        };
        out.push(FacadeMachine {
            name,
            host,
            state,
            raw: raw_line,
        });
    }
    out
}

// ---------------------------------------------------------------------------
// Typed CLI operations

pub async fn status(cfg: &Config) -> FacadeStatus {
    let settings = Settings::from_config(cfg);
    let info = detect_binaries(cfg);
    let default_home = if settings.home.is_empty() {
        dirs::home_dir()
            .map(|h| h.join(".facade").to_string_lossy().to_string())
            .unwrap_or_else(|| "~/.facade".into())
    } else {
        settings.home.clone()
    };

    let Some(facade_path) = info.facade.clone() else {
        return FacadeStatus {
            installed: false,
            enabled: settings.enabled,
            facade_path: None,
            mcp_path: info.facade_mcp,
            version: String::new(),
            daemon_running: false,
            home: default_home,
            agent_count: 0,
            raw: String::new(),
        };
    };

    let version_out = run_facade(cfg, &["--version".into()], READ_TIMEOUT, None)
        .await
        .ok()
        .map(|o| {
            let s = strip_ansi(&o.combined());
            let t = s.trim();
            t.strip_prefix("facade ").unwrap_or(t).trim().to_string()
        })
        .unwrap_or_default();

    let status_res = run_facade(cfg, &["status".into()], READ_TIMEOUT, None).await;
    let raw = match status_res {
        Ok(o) => o.combined(),
        Err(e) => e,
    };
    let (daemon_running, parsed_home, agent_count, parsed_version) = parse_status(&raw);

    let version = if !parsed_version.is_empty() {
        parsed_version
    } else if !version_out.is_empty() {
        version_out
    } else {
        String::new()
    };

    FacadeStatus {
        installed: true,
        enabled: settings.enabled,
        facade_path: Some(facade_path),
        mcp_path: info.facade_mcp,
        version,
        daemon_running,
        home: if parsed_home.is_empty() {
            default_home
        } else {
            parsed_home
        },
        agent_count,
        raw,
    }
}

pub async fn list_agents(cfg: &Config, local_only: bool) -> Result<Vec<FacadeAgent>, String> {
    let mut args = vec!["list".to_string()];
    if local_only {
        args.push("--local".to_string());
    }
    let out = run_facade(cfg, &args, READ_TIMEOUT, None).await?;
    if !out.ok {
        return Err(non_empty_or(out.combined(), "facade list failed"));
    }
    Ok(parse_agent_list(&out.stdout))
}

pub async fn start_agent(
    cfg: &Config,
    cli: &str,
    name: Option<&str>,
    workdir: Option<&Path>,
    worktree: Option<&str>,
    machine: Option<&str>,
    extra_args: &[String],
) -> Result<String, String> {
    let cli = cli.trim();
    if cli.is_empty() {
        return Err("Missing CLI name".into());
    }
    let mut args = vec!["start".to_string(), "-d".to_string()];
    if let Some(n) = name.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--name".into());
        args.push(n.into());
    }
    if let Some(w) = workdir.filter(|p| !p.as_os_str().is_empty()) {
        args.push("--workdir".into());
        args.push(w.to_string_lossy().to_string());
    }
    if let Some(wt) = worktree.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--worktree".into());
        args.push(wt.into());
    }
    if let Some(m) = machine.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--machine".into());
        args.push(m.into());
    }
    args.push(cli.into());
    args.extend(extra_args.iter().cloned());
    let out = run_facade(cfg, &args, ACTION_TIMEOUT, None).await?;
    if !out.ok {
        return Err(non_empty_or(out.combined(), "facade start failed"));
    }
    Ok(strip_ansi(&out.combined()))
}

pub async fn stop_agent(cfg: &Config, target: &str, all: bool) -> Result<String, String> {
    let mut args = vec!["stop".to_string()];
    if all {
        args.push("--all".into());
    } else {
        let t = target.trim();
        if t.is_empty() {
            return Err("Missing agent target".into());
        }
        args.push(t.into());
    }
    let out = run_facade(cfg, &args, ACTION_TIMEOUT, None).await?;
    if !out.ok {
        return Err(non_empty_or(out.combined(), "facade stop failed"));
    }
    Ok(strip_ansi(&out.combined()))
}

pub async fn resume_agent(cfg: &Config, target: &str) -> Result<String, String> {
    let t = target.trim();
    if t.is_empty() {
        return Err("Missing agent target".into());
    }
    let args = vec!["resume".to_string(), "-d".to_string(), t.to_string()];
    let out = run_facade(cfg, &args, ACTION_TIMEOUT, None).await?;
    if !out.ok {
        return Err(non_empty_or(out.combined(), "facade resume failed"));
    }
    Ok(strip_ansi(&out.combined()))
}

pub async fn read_screen(cfg: &Config, target: &str, lines: usize) -> Result<String, String> {
    let t = target.trim();
    if t.is_empty() {
        return Err("Missing agent target".into());
    }
    let args = if lines > 0 {
        vec![
            "screen".to_string(),
            "-n".to_string(),
            lines.clamp(1, 2000).to_string(),
            t.to_string(),
        ]
    } else {
        vec!["screen".to_string(), t.to_string()]
    };
    let out = run_facade(cfg, &args, READ_TIMEOUT, None).await?;
    if !out.ok {
        return Err(non_empty_or(out.combined(), "facade screen failed"));
    }
    if out.stdout.is_empty() && !out.stderr.trim().is_empty() {
        return Ok(strip_ansi(&out.stderr).trim().to_string());
    }
    Ok(strip_ansi(&out.stdout))
}

pub async fn send_message(cfg: &Config, target: &str, text: &str) -> Result<String, String> {
    let t = target.trim();
    if t.is_empty() {
        return Err("Missing agent target".into());
    }
    if text.trim().is_empty() {
        return Err("Message cannot be empty".into());
    }
    let args = vec!["send".to_string(), t.to_string(), text.to_string()];
    let out = run_facade(cfg, &args, ACTION_TIMEOUT, None).await?;
    if !out.ok {
        return Err(non_empty_or(out.combined(), "facade send failed"));
    }
    Ok(strip_ansi(&out.combined()))
}

pub async fn type_text(cfg: &Config, target: &str, text: &str, enter: bool) -> Result<String, String> {
    let t = target.trim();
    if t.is_empty() {
        return Err("Missing agent target".into());
    }
    let mut args = vec!["type".to_string(), t.to_string()];
    if !text.is_empty() {
        args.push(text.to_string());
    }
    if enter {
        args.push("-k".into());
        args.push("Enter".into());
    } else if text.is_empty() {
        return Err("Text cannot be empty when enter is false".into());
    }
    let out = run_facade(cfg, &args, ACTION_TIMEOUT, None).await?;
    if !out.ok {
        return Err(non_empty_or(out.combined(), "facade type failed"));
    }
    Ok(strip_ansi(&out.combined()))
}

pub async fn list_machines(cfg: &Config) -> Result<Vec<FacadeMachine>, String> {
    let args = vec!["machine".to_string(), "list".to_string()];
    let out = run_facade(cfg, &args, ACTION_TIMEOUT, None).await?;
    if !out.ok {
        return Err(non_empty_or(out.combined(), "facade machine list failed"));
    }
    Ok(parse_machine_list(&out.stdout))
}

pub async fn add_machine(cfg: &Config, name: &str, ssh_args: &[String]) -> Result<String, String> {
    let mut args = vec!["machine".to_string(), "add".to_string()];
    if !ssh_args.is_empty() {
        args.extend(ssh_args.iter().cloned());
    } else {
        let n = name.trim();
        if n.is_empty() {
            return Err("Missing SSH host/arguments".into());
        }
        args.push(n.to_string());
    }
    let out = run_facade(cfg, &args, ACTION_TIMEOUT, None).await?;
    if !out.ok {
        return Err(non_empty_or(out.combined(), "facade machine add failed"));
    }
    Ok(strip_ansi(&out.combined()))
}

pub async fn connect_machine(cfg: &Config, name: &str) -> Result<String, String> {
    let parts = split_tokens(name);
    if parts.is_empty() {
        return Err("Missing machine host/arguments".into());
    }
    let mut args = vec!["machine".to_string(), "connect".to_string()];
    args.extend(parts);
    let out = run_facade(cfg, &args, ACTION_TIMEOUT, None).await?;
    if !out.ok {
        return Err(non_empty_or(out.combined(), "facade machine connect failed"));
    }
    Ok(strip_ansi(&out.combined()))
}

fn non_empty_or(text: String, fallback: &str) -> String {
    let t = strip_ansi(&text);
    if t.trim().is_empty() {
        fallback.to_string()
    } else {
        t.trim().to_string()
    }
}

// ---------------------------------------------------------------------------
// Slash commands (`/facade` and `/team`)

/// If `arg` starts with `run`, `chay`, or `chạy` followed by a non-empty task,
/// returns that task string so `/facade run <task>` becomes an agent turn.
pub fn is_run_subcommand(arg: &str) -> Option<&str> {
    let trimmed = arg.trim();
    let (head, rest) = trimmed.split_once(char::is_whitespace)?;
    let low = head.to_lowercase();
    if matches!(low.as_str(), "run" | "chay" | "chạy") {
        let task = rest.trim();
        if !task.is_empty() {
            return Some(task);
        }
    }
    None
}

fn split_tokens(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for ch in input.chars() {
        match (quote, ch) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => cur.push(c),
            (None, '"' | '\'') => quote = Some(ch),
            (None, c) if c.is_whitespace() => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            (None, c) => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn help_text(vi: bool) -> String {
    if vi {
        "**Facade Code (`/facade`, `/team`)**\n\
        - `/facade` hoặc `/facade status`: xem trạng thái, phiên bản, MCP\n\
        - `/facade list [--local]`: liệt kê các agent\n\
        - `/facade start <cli> [--name N] [--workdir W] [--worktree B] [--machine M]`: khởi chạy agent\n\
        - `/facade stop <id|all>`: dừng một hoặc tất cả agent\n\
        - `/facade resume <id>`: tiếp tục agent đã dừng\n\
        - `/facade screen <id> [số_dòng]`: xem màn hình terminal\n\
        - `/facade send <id> <tin_nhắn>`: gửi tin nhắn vào hộp thư agent\n\
        - `/facade type <id> <lệnh>`: gõ chữ + Enter vào agent\n\
        - `/facade machines` | `machine add <tên> <ssh...>` | `machine connect <tên>`\n\
        - `/facade on` (`bật`) | `/facade off` (`tắt`) | `/facade install` (`cài đặt`)\n\
        - `/facade run <việc>` (`chạy <việc>`): giao AI điều phối đội agent bằng 8 tool MCP"
            .into()
    } else {
        "**Facade Code (`/facade`, `/team`)**\n\
        - `/facade` or `/facade status`: show installation, daemon, and MCP status\n\
        - `/facade list [--local]`: list agents\n\
        - `/facade start <cli> [--name N] [--workdir W] [--worktree B] [--machine M]`: start an agent\n\
        - `/facade stop <id|all>`: stop one or all agents\n\
        - `/facade resume <id>`: resume a stopped agent\n\
        - `/facade screen <id> [lines]`: snapshot an agent's terminal screen\n\
        - `/facade send <id> <message>`: send an inbox message to an agent\n\
        - `/facade type <id> <text>`: type text + Enter into an agent PTY\n\
        - `/facade machines` | `machine add <name> <ssh...>` | `machine connect <name>`\n\
        - `/facade on` | `/facade off` | `/facade install`\n\
        - `/facade run <task>`: ask PUNI to orchestrate the task with the 8 Facade MCP tools"
            .into()
    }
}

fn format_status(st: &FacadeStatus, mcp_state: Option<&str>, vi: bool) -> String {
    if !st.installed {
        return if vi {
            "Facade Code **chưa được cài đặt**.\n\
            Gõ `/facade install` để tải và cài bản chính thức `v0.1.1` (có kiểm tra SHA-256), hoặc mở mục **Đội Agent** ở thanh bên."
                .into()
        } else {
            "Facade Code is **not installed**.\n\
            Run `/facade install` to download and SHA-256 verify official `v0.1.1`, or open **Agent Team** in the sidebar."
                .into()
        };
    }
    let mcp_label = match (st.enabled, mcp_state) {
        (false, _) => if vi { "đang tắt (`facade.enabled = false`)" } else { "disabled (`facade.enabled = false`)" },
        (true, Some("connected")) => if vi { "đã kết nối (8 tool)" } else { "connected (8 tools)" },
        (true, Some(other)) => other,
        (true, None) => if vi { "chưa kết nối" } else { "not connected" },
    };
    let daemon_label = if st.daemon_running {
        if vi { "đang chạy" } else { "running" }
    } else {
        if vi { "chưa chạy / nghỉ" } else { "stopped / idle" }
    };
    let ver = if st.version.is_empty() { "unknown" } else { st.version.as_str() };
    let bin = st
        .facade_path
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "?".into());
    let mcp_bin = st
        .mcp_path
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| if vi { "chưa thấy" } else { "missing" }.into());
    if vi {
        format!(
            "**Facade Code** `{ver}`  \n\
            Daemon: **{daemon_label}** · Agent: **{}** · MCP: **{mcp_label}**  \n\
            Binary: `{bin}`  \n\
            MCP binary: `{mcp_bin}`  \n\
            Home: `{}`  \n\
            Gõ `/facade help` để xem các lệnh con.",
            st.agent_count, st.home
        )
    } else {
        format!(
            "**Facade Code** `{ver}`  \n\
            Daemon: **{daemon_label}** · Agents: **{}** · MCP: **{mcp_label}**  \n\
            Binary: `{bin}`  \n\
            MCP binary: `{mcp_bin}`  \n\
            Home: `{}`  \n\
            Run `/facade help` for subcommands.",
            st.agent_count, st.home
        )
    }
}

pub async fn slash_command(
    state: &Arc<AppState>,
    cfg: &Config,
    workdir: &Path,
    arg: &str,
    vi: bool,
) -> String {
    let trimmed = arg.trim();
    let (head, rest) = trimmed
        .split_once(char::is_whitespace)
        .unwrap_or((trimmed, ""));
    let sub = head.to_lowercase();
    let rest = rest.trim();

    match sub.as_str() {
        "" | "status" | "tt" => {
            let st = status(cfg).await;
            let mcp_state = state.mcp.try_snapshot().and_then(|list| {
                list.into_iter()
                    .find(|s| s.name == MCP_SERVER_NAME)
                    .map(|s| s.status.as_str().to_string())
            });
            format_status(&st, mcp_state.as_deref(), vi)
        }
        "help" | "?" | "huong" => help_text(vi),
        "on" | "bat" | "bật" => {
            let updated = {
                let mut w = state.config.write().await;
                let mut s = Settings::from_config(&w);
                s.enabled = true;
                s.write(&mut w);
                let _ = save_config(&w);
                w.clone()
            };
            state.mcp.sync_from_config(&state.http, &updated).await;
            let has_mcp = detect_binaries(&updated).facade_mcp.is_some();
            if vi {
                if has_mcp {
                    "Đã **bật** Facade Code và đồng bộ kết nối MCP `facade`.".into()
                } else {
                    "Đã **bật** Facade Code, nhưng chưa tìm thấy `facade-mcp.exe`. Gõ `/facade install` để cài.".into()
                }
            } else if has_mcp {
                "**Enabled** Facade Code and synced the `facade` MCP connection.".into()
            } else {
                "**Enabled** Facade Code, but `facade-mcp` was not found. Run `/facade install`.".into()
            }
        }
        "off" | "tat" | "tắt" => {
            let updated = {
                let mut w = state.config.write().await;
                let mut s = Settings::from_config(&w);
                s.enabled = false;
                s.write(&mut w);
                let _ = save_config(&w);
                w.clone()
            };
            state.mcp.sync_from_config(&state.http, &updated).await;
            if vi {
                "Đã **tắt** tự động kết nối MCP Facade Code.".into()
            } else {
                "**Disabled** automatic Facade Code MCP registration.".into()
            }
        }
        "install" | "cai" | "cài" => match install_latest(&state.http).await {
            Ok(info) => {
                let updated = state.config.read().await.clone();
                state.mcp.sync_from_config(&state.http, &updated).await;
                let dir = info
                    .facade
                    .as_ref()
                    .and_then(|p| p.parent())
                    .map(|p| p.display().to_string())
                    .unwrap_or_default();
                if vi {
                    format!("Đã cài đặt và xác minh SHA-256 Facade Code `v{RELEASE_VERSION}` tại `{dir}`. Đã đồng bộ MCP.")
                } else {
                    format!("Installed and SHA-256 verified Facade Code `v{RELEASE_VERSION}` in `{dir}`. MCP synced.")
                }
            }
            Err(e) => {
                if vi {
                    format!("Cài đặt Facade Code thất bại: {e}")
                } else {
                    format!("Facade Code installation failed: {e}")
                }
            }
        },
        "list" | "ls" | "ds" => {
            let local_only = rest.split_whitespace().any(|t| t == "--local" || t == "local");
            match list_agents(cfg, local_only).await {
                Ok(agents) if agents.is_empty() => {
                    if vi { "Chưa có agent nào.".into() } else { "No agents found.".into() }
                }
                Ok(agents) => {
                    let mut lines = Vec::with_capacity(agents.len());
                    for a in agents {
                        let dot = if a.running { "●" } else { "○" };
                        let label = if !a.reference.is_empty() { &a.reference } else { &a.name };
                        let machine = if a.machine.is_empty() { String::new() } else { format!(" @{}", a.machine) };
                        let dir = if a.workdir.is_empty() { String::new() } else { format!(" · `{}`", a.workdir) };
                        lines.push(format!("{dot} `{label}` ({}, {}){machine}{dir}", a.cli, a.state));
                    }
                    lines.join("  \n")
                }
                Err(e) => format!("Error: {e}"),
            }
        }
        "start" | "mo" | "mở" => {
            let toks = split_tokens(rest);
            if toks.is_empty() {
                return if vi {
                    "Cách dùng: `/facade start <cli> [--name N] [--workdir W] [--worktree B] [--machine M]`".into()
                } else {
                    "Usage: `/facade start <cli> [--name N] [--workdir W] [--worktree B] [--machine M]`".into()
                };
            }
            let mut cli = String::new();
            let mut name: Option<String> = None;
            let mut wd: Option<PathBuf> = Some(workdir.to_path_buf());
            let mut worktree: Option<String> = None;
            let mut machine: Option<String> = None;
            let mut extra: Vec<String> = Vec::new();
            let mut i = 0;
            while i < toks.len() {
                match toks[i].as_str() {
                    "--" => {
                        extra.extend(toks[i + 1..].iter().cloned());
                        break;
                    }
                    "--name" | "-n" if i + 1 < toks.len() => {
                        name = Some(toks[i + 1].clone());
                        i += 2;
                    }
                    "--workdir" | "-w" if i + 1 < toks.len() => {
                        wd = Some(PathBuf::from(&toks[i + 1]));
                        i += 2;
                    }
                    "--worktree" | "--wt" if i + 1 < toks.len() => {
                        worktree = Some(toks[i + 1].clone());
                        i += 2;
                    }
                    "--machine" | "-m" if i + 1 < toks.len() => {
                        machine = Some(toks[i + 1].clone());
                        i += 2;
                    }
                    other if cli.is_empty() => {
                        cli = other.to_string();
                        i += 1;
                    }
                    other => {
                        extra.push(other.to_string());
                        i += 1;
                    }
                }
            }
            match start_agent(
                cfg,
                &cli,
                name.as_deref(),
                wd.as_deref(),
                worktree.as_deref(),
                machine.as_deref(),
                &extra,
            )
            .await
            {
                Ok(out) if !out.trim().is_empty() => format!("```\n{}\n```", out.trim()),
                Ok(_) => if vi { format!("Đã khởi chạy `{cli}`.") } else { format!("Started `{cli}`.") },
                Err(e) => format!("Error: {e}"),
            }
        }
        "stop" | "dung" | "dừng" => {
            let all = rest == "all" || rest == "--all";
            if !all && rest.is_empty() {
                return if vi {
                    "Cách dùng: `/facade stop <id|all>`".into()
                } else {
                    "Usage: `/facade stop <id|all>`".into()
                };
            }
            match stop_agent(cfg, rest, all).await {
                Ok(out) if !out.trim().is_empty() => out.trim().to_string(),
                Ok(_) => if vi { "Đã dừng agent.".into() } else { "Stopped.".into() },
                Err(e) => format!("Error: {e}"),
            }
        }
        "resume" => {
            if rest.is_empty() {
                return if vi {
                    "Cách dùng: `/facade resume <id>`".into()
                } else {
                    "Usage: `/facade resume <id>`".into()
                };
            }
            match resume_agent(cfg, rest).await {
                Ok(out) if !out.trim().is_empty() => out.trim().to_string(),
                Ok(_) => if vi { format!("Đã tiếp tục `{rest}`.") } else { format!("Resumed `{rest}`.") },
                Err(e) => format!("Error: {e}"),
            }
        }
        "screen" => {
            let mut parts = rest.split_whitespace();
            let Some(target) = parts.next() else {
                return if vi {
                    "Cách dùng: `/facade screen <id> [số_dòng]`".into()
                } else {
                    "Usage: `/facade screen <id> [lines]`".into()
                };
            };
            let lines = parts.next().and_then(|s| s.parse::<usize>().ok()).unwrap_or(60);
            match read_screen(cfg, target, lines).await {
                Ok(text) => format!("```\n{}\n```", text.trim_end()),
                Err(e) => format!("Error: {e}"),
            }
        }
        "send" | "gui" | "gửi" => {
            let Some((target, msg)) = rest.split_once(char::is_whitespace) else {
                return if vi {
                    "Cách dùng: `/facade send <id> <tin_nhắn>`".into()
                } else {
                    "Usage: `/facade send <id> <message>`".into()
                };
            };
            match send_message(cfg, target, msg.trim()).await {
                Ok(out) if !out.trim().is_empty() => out.trim().to_string(),
                Ok(_) => if vi { format!("Đã gửi tin nhắn tới `{target}`.") } else { format!("Sent message to `{target}`.") },
                Err(e) => format!("Error: {e}"),
            }
        }
        "type" | "go" | "gõ" => {
            let Some((target, text)) = rest.split_once(char::is_whitespace) else {
                return if vi {
                    "Cách dùng: `/facade type <id> <lệnh>`".into()
                } else {
                    "Usage: `/facade type <id> <text>`".into()
                };
            };
            match type_text(cfg, target, text.trim(), true).await {
                Ok(out) if !out.trim().is_empty() => out.trim().to_string(),
                Ok(_) => if vi { format!("Đã gõ lệnh vào `{target}`.") } else { format!("Typed into `{target}`.") },
                Err(e) => format!("Error: {e}"),
            }
        }
        "machines" | "machine" | "may" | "máy" => {
            let toks = split_tokens(rest);
            match toks.first().map(|s| s.to_ascii_lowercase()).as_deref() {
                None | Some("list") | Some("ls") => match list_machines(cfg).await {
                    Ok(list) if list.is_empty() => {
                        if vi { "Chưa có máy SSH nào.".into() } else { "No SSH machines configured.".into() }
                    }
                    Ok(list) => list
                        .iter()
                        .map(|m| {
                            let host = if m.host.is_empty() { String::new() } else { format!(" ({})", m.host) };
                            let state = if m.state.is_empty() { String::new() } else { format!(" — {}", m.state) };
                            format!("- `{}`{host}{state}", m.name)
                        })
                        .collect::<Vec<_>>()
                        .join("  \n"),
                    Err(e) => format!("Error: {e}"),
                },
                Some("add") if toks.len() >= 2 => {
                    match add_machine(cfg, "", &toks[1..]).await {
                        Ok(out) if !out.trim().is_empty() => out.trim().to_string(),
                        Ok(_) => if vi { format!("Đã thêm máy `{}`.", toks[1..].join(" ")) } else { format!("Added machine `{}`.", toks[1..].join(" ")) },
                        Err(e) => format!("Error: {e}"),
                    }
                }
                Some("connect") if toks.len() >= 2 => {
                    let target = toks[1..].join(" ");
                    match connect_machine(cfg, &target).await {
                        Ok(out) if !out.trim().is_empty() => out.trim().to_string(),
                        Ok(_) => if vi { format!("Đã kết nối `{target}`.") } else { format!("Connected `{target}`.") },
                        Err(e) => format!("Error: {e}"),
                    }
                }
                _ => if vi {
                    "Cách dùng: `/facade machines` | `/facade machine add <ssh_args...>` | `/facade machine connect <ssh_args...>`".into()
                } else {
                    "Usage: `/facade machines` | `/facade machine add <ssh_args...>` | `/facade machine connect <ssh_args...>`".into()
                },
            }
        }
        "run" | "chay" | "chạy" => {
            if vi {
                "Cách dùng: `/facade run <việc cần giao cho đội agent>`".into()
            } else {
                "Usage: `/facade run <task for the agent team>`".into()
            }
        }
        _ => {
            if trimmed.starts_with("cài đặt") || trimmed.starts_with("cai dat") {
                return Box::pin(slash_command(state, cfg, workdir, "install", vi)).await;
            }
            help_text(vi)
        }
    }
}

pub fn run_prompt(task: &str, vi: bool) -> String {
    let task = task.trim();
    if vi {
        format!(
            "Hãy điều phối một đội agent thông qua Facade Code (đọc skill `facade` nếu cần và dùng các tool MCP `mcp_facade_*`: `start_agent`, `list_agents`, `stop_agent`, `send_message`, `read_messages`, `read_screen`, `type_text`, `press_keys`) để hoàn thành việc sau:\n\n\
            {task}\n\n\
            Quy tắc làm việc:\n\
            1. Gọi `mcp_facade_list_agents` trước để tránh trùng tên hoặc tận dụng agent đang sẵn sàng.\n\
            2. Nếu có từ 2 agent cùng sửa code trong một repo, tách nhánh bằng `worktree` riêng để tránh xung đột.\n\
            3. Giao việc rõ phạm vi file, lệnh kiểm thử, cách báo kết quả qua `mcp_facade_send_message`.\n\
            4. Không poll màn hình liên tục; ưu tiên `mcp_facade_read_messages`, chỉ dùng `mcp_facade_read_screen` khi nghi agent đang chờ nhập hoặc bị kẹt.\n\
            5. Tuân thủ nghiêm ngặt `RULES.md` (mọi lời gọi `mcp_facade_*` đều chịu kiểm soát).\n\
            6. Kiểm chứng kết quả và dừng các agent tạm thời do bạn khởi chạy bằng `mcp_facade_stop_agent` khi xong việc."
        )
    } else {
        format!(
            "Coordinate a team of coding agents via Facade Code (open the `facade` skill if helpful and use the `mcp_facade_*` MCP tools: `start_agent`, `list_agents`, `stop_agent`, `send_message`, `read_messages`, `read_screen`, `type_text`, `press_keys`) to complete this task:\n\n\
            {task}\n\n\
            Working guidelines:\n\
            1. Call `mcp_facade_list_agents` first to check existing agents and avoid duplicate names.\n\
            2. Whenever 2+ agents edit the same repo concurrently, isolate them with separate git `worktree` branches.\n\
            3. Give each agent clear file ownership, verification steps, and reporting instructions via `mcp_facade_send_message`.\n\
            4. Do not busy-poll terminal screens; prefer `mcp_facade_read_messages`, and only call `mcp_facade_read_screen` when an agent looks blocked or silent.\n\
            5. Respect `RULES.md` at all times (all `mcp_facade_*` calls are governed).\n\
            6. Verify the combined results and cleanly shut down temporary teammates with `mcp_facade_stop_agent` once done."
        )
    }
}
