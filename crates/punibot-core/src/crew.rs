//! PUNI Crew: native built-in multi-agent orchestrator supporting Aizen and
//! 12 coding CLIs, Crew Blueprints (`build-review`, `parallel-worktree`),
//! Arena / Consensus mode, remote SSH nodes, and `/crew` slash commands.

use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use crate::config::{data_dir, save_config, Config};
use crate::state::{AppState, WorkspaceScope};

pub const KEY: &str = "crew";
pub const ENGINE_VERSION: &str = "0.1.1";

/// SHA-256 of the runtimes PUNI knows (0.1.1 for Windows x64, as it is shipped
/// beside PUNI.exe). A program of this name that lies anywhere else than where
/// PUNI or the user put it is started only when it is one of these.
const KNOWN_RUNTIMES: &[&str] =
    &["5032ba5500127a6ef9ece9ae7f2546d0117fda1ea2fa12a5b25304be52b65216"];

const RELEASE_BASE_URL: &str =
    "https://github.com/y5ez3g/facadecode/releases/download/framework%2F0.1.1";
const AIZEN_LATEST_RELEASE_API: &str =
    "https://api.github.com/repos/talmetis-labs/aizen/releases/latest";
const READ_TIMEOUT: Duration = Duration::from_secs(15);
const ACTION_TIMEOUT: Duration = Duration::from_secs(45);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(180);

pub const CREW_CLIS: &[(&str, &str)] = &[
    ("aizen", "Aizen"),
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Blueprint {
    BuildReview,
    ParallelWorktree,
    Arena,
}

impl Blueprint {
    pub fn id(self) -> &'static str {
        match self {
            Blueprint::BuildReview => "build-review",
            Blueprint::ParallelWorktree => "parallel-worktree",
            Blueprint::Arena => "arena",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "build-review" | "build_review" | "buildreview" | "review" => {
                Some(Blueprint::BuildReview)
            }
            "parallel-worktree" | "parallel_worktree" | "parallel" | "worktree" => {
                Some(Blueprint::ParallelWorktree)
            }
            "arena" | "consensus" => Some(Blueprint::Arena),
            _ => None,
        }
    }
}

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
        let enabled = obj
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(d.enabled);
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
pub struct RuntimeInfo {
    pub binary: Option<PathBuf>,
    pub source: String,
    pub version: Option<String>,
    /// A program of that name which was found, but is not started: PUNI does
    /// not know it.
    pub refused: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct CliPresence {
    pub id: String,
    pub label: String,
    pub installed: bool,
    pub path: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct CrewStatus {
    pub installed: bool,
    pub enabled: bool,
    pub binary_path: Option<PathBuf>,
    pub version: String,
    pub engine_running: bool,
    pub home: String,
    pub member_count: usize,
    pub raw: String,
    /// See [`RuntimeInfo::refused`]; only while none is installed.
    pub refused: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct CrewMember {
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
pub struct RemoteNode {
    pub name: String,
    pub host: String,
    pub state: String,
    pub raw: String,
}

// ---------------------------------------------------------------------------
// Runtime & CLI discovery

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

pub fn managed_runtime_dir() -> PathBuf {
    data_dir().join("crew").join("bin")
}

/// Ordered candidate directories searched by [`detect_runtime`].
pub fn candidate_dirs(cfg: &Config) -> Vec<(PathBuf, &'static str)> {
    let settings = Settings::from_config(cfg);
    let mut dirs = Vec::new();
    if !settings.custom_dir.is_empty() {
        dirs.push((PathBuf::from(&settings.custom_dir), "custom"));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            // (Never the folder itself: it may be Downloads, where any page can
            // put a file.)
            dirs.push((parent.join("crew-runtime"), "bundled"));
            dirs.push((parent.join("facade"), "bundled"));
        }
    }
    dirs.push((managed_runtime_dir(), "managed"));
    dirs.push((data_dir().join("facade").join("bin"), "managed"));
    if let Some(home) = dirs::home_dir() {
        dirs.push((home.join(".facade").join("bin"), "home"));
        dirs.push((home.join(".local").join("bin"), "local_bin"));
    }
    dirs
}

/// Pure helper allowing deterministic tests of runtime discovery precedence.
/// What `trusted` turns down is passed over.
pub fn detect_runtime_from(
    dirs: &[(PathBuf, &'static str)],
    path_lookup: impl Fn(&str) -> Option<PathBuf>,
    trusted: impl Fn(&Path, &str) -> bool,
) -> RuntimeInfo {
    let mut refused = None;
    let found = dirs
        .iter()
        .filter_map(|(dir, label)| Some((find_in_dir(dir, "facade")?, *label)));
    let on_path = std::iter::once_with(|| path_lookup("facade")).flatten();
    for (p, label) in found.chain(on_path.map(|p| (p, "path"))) {
        if trusted(&p, label) {
            return RuntimeInfo {
                binary: Some(p),
                source: label.to_string(),
                version: None,
                refused: None,
            };
        }
        refused = refused.or(Some(p));
    }
    RuntimeInfo {
        refused,
        ..Default::default()
    }
}

/// Where the hash of the runtime PUNI installed is kept, beside it.
fn installed_hash_file(binary: &Path) -> PathBuf {
    binary.with_file_name("facade.sha256")
}

/// Whether a runtime found in a folder of this kind may be started. A folder the
/// user named is his choice. What PUNI installed has to be what it was then.
/// Everything else has to be a runtime PUNI knows.
pub fn runtime_is_trusted(binary: &Path, source: &str) -> bool {
    match source {
        "custom" => true,
        "managed" => match std::fs::read_to_string(installed_hash_file(binary)) {
            Ok(hash) => hash_of(binary).is_some_and(|h| h.eq_ignore_ascii_case(hash.trim())),
            // Installed by a version that kept none.
            Err(_) => true,
        },
        _ => hash_of(binary).is_some_and(|h| KNOWN_RUNTIMES.contains(&h.as_str())),
    }
}

/// Why Crew does not run although there is a runtime at `found`, for whoever put
/// it there.
pub fn refused_text(found: &str, vi: bool) -> String {
    if vi {
        format!("Có một runtime ở {found}, nhưng PUNI không biết bản này nên không chạy nó. Hãy cài bản của PUNI; hoặc nếu bạn muốn dùng đúng bản đó, ghi thư mục của nó vào mục crew.customDir trong config.json rồi gõ /restart trong chat.")
    } else {
        format!("There is a runtime at {found}, but PUNI does not know this version, so it does not start it. Install PUNI's own; or, to use exactly that one, put its folder into crew.customDir in config.json and type /restart in a chat.")
    }
}

/// SHA-256 of a file, read once for each size and time it has.
fn hash_of(path: &Path) -> Option<String> {
    type Known = HashMap<PathBuf, (u64, SystemTime, String)>;
    static HASHES: Mutex<Option<Known>> = Mutex::new(None);
    let meta = std::fs::metadata(path).ok()?;
    let (len, at) = (meta.len(), meta.modified().ok()?);
    let mut hashes = HASHES.lock().unwrap_or_else(|p| p.into_inner());
    let hashes = hashes.get_or_insert_with(HashMap::new);
    if let Some((_, _, h)) = hashes.get(path).filter(|(l, t, _)| (*l, *t) == (len, at)) {
        return Some(h.clone());
    }
    let hash = sha256_hex(&std::fs::read(path).ok()?);
    hashes.insert(path.to_path_buf(), (len, at, hash.clone()));
    Some(hash)
}

/// Looks for the runtime. The first look may read its 24 MB, so async code
/// takes [`runtime`].
pub fn detect_runtime(cfg: &Config) -> RuntimeInfo {
    let dirs = candidate_dirs(cfg);
    detect_runtime_from(&dirs, crate::coding::cli_agents::which, runtime_is_trusted)
}

/// [`detect_runtime`] for async code.
pub async fn runtime(cfg: &Config) -> RuntimeInfo {
    let cfg = cfg.clone();
    tokio::task::spawn_blocking(move || detect_runtime(&cfg))
        .await
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Whether anybody uses Crew

/// When Crew was last used: a member started, its page open.
static LAST_USE: Mutex<Option<Instant>> = Mutex::new(None);

fn use_mark() -> PathBuf {
    data_dir().join("crew").join("used")
}

/// Somebody uses Crew now: its page is open, or a member is being started.
pub fn note_use() {
    let before = LAST_USE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .replace(Instant::now());
    if before.is_none() && !use_mark().exists() {
        let _ = std::fs::create_dir_all(data_dir().join("crew"));
        let _ = std::fs::write(use_mark(), "");
    }
}

/// Whether it is worth asking the runtime for running members, which starts a
/// program. `last`: whether there were any the last time (`None`: not asked yet).
pub fn worth_asking(last: Option<bool>) -> bool {
    static BEFORE: OnceLock<bool> = OnceLock::new();
    let used = LAST_USE.lock().unwrap_or_else(|p| p.into_inner()).map(|t| t.elapsed());
    worth(last, used, || *BEFORE.get_or_init(|| use_mark().exists()))
}

/// Members go on without PUNI: whoever has used Crew before is asked once, and
/// again as long as some are running. A new one shows within a moment.
fn worth(last: Option<bool>, used: Option<Duration>, before: impl Fn() -> bool) -> bool {
    match last {
        Some(true) => true,
        _ if used.is_some_and(|t| t < Duration::from_secs(60)) => true,
        Some(false) => false,
        None => before(),
    }
}

fn aizen_fallback_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if cfg!(windows) {
        if let Some(local) = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .or_else(dirs::data_local_dir)
        {
            paths.push(local.join("Aizen").join("aizen.exe"));
        }
        if let Some(profile) = std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .or_else(dirs::home_dir)
        {
            paths.push(profile.join(".aizen").join("bin").join("aizen.exe"));
        }
    } else if let Some(home) = dirs::home_dir() {
        paths.push(home.join(".aizen").join("bin").join("aizen"));
    }
    paths
}

fn find_aizen_binary() -> Option<PathBuf> {
    if let Some(p) = crate::coding::cli_agents::which("aizen") {
        return Some(p);
    }
    aizen_fallback_paths().into_iter().find(|p| p.is_file())
}

pub fn detect_clis() -> Vec<CliPresence> {
    CREW_CLIS
        .iter()
        .map(|(id, label)| {
            let path = if *id == "aizen" {
                find_aizen_binary()
            } else {
                crate::coding::cli_agents::which(id)
            };
            CliPresence {
                id: (*id).to_string(),
                label: (*label).to_string(),
                installed: path.is_some(),
                path,
            }
        })
        .collect()
}

/// Recommends member `(role, cli_id)` assignments using only installed CLIs.
pub fn recommend_for_blueprint(bp: Blueprint, clis: &[CliPresence]) -> Vec<(String, String)> {
    let mut installed: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    for c in clis {
        if c.installed {
            let id = c.id.trim().to_ascii_lowercase();
            if !id.is_empty() && seen.insert(id.clone()) {
                installed.push(c.id.trim().to_string());
            }
        }
    }
    if installed.is_empty() {
        return Vec::new();
    }

    let pick = |prefs: &[&str], exclude: &[&str]| -> Option<String> {
        for pref in prefs {
            if let Some(found) = installed.iter().find(|c| {
                c.eq_ignore_ascii_case(pref)
                    && !exclude.iter().any(|ex| c.eq_ignore_ascii_case(ex))
            }) {
                return Some(found.clone());
            }
        }
        installed
            .iter()
            .find(|c| !exclude.iter().any(|ex| c.eq_ignore_ascii_case(ex)))
            .cloned()
    };

    match bp {
        Blueprint::BuildReview => {
            let mut out = Vec::new();
            if let Some(builder) = pick(&["claude", "aizen", "codex", "opencode"], &[]) {
                let reviewer = pick(
                    &["aizen", "codex", "opencode", "claude", "grok"],
                    &[builder.as_str()],
                );
                out.push(("builder".to_string(), builder));
                if let Some(rev) = reviewer {
                    out.push(("reviewer".to_string(), rev));
                }
            }
            out
        }
        Blueprint::ParallelWorktree => {
            let first = pick(&["claude", "aizen", "codex", "opencode", "grok", "pi", "agy"], &[])
                .unwrap_or_else(|| installed[0].clone());
            let second = pick(
                &["aizen", "codex", "opencode", "claude", "grok", "pi", "agy"],
                &[first.as_str()],
            )
            .unwrap_or_else(|| first.clone());
            vec![
                ("worker-a".to_string(), first),
                ("worker-b".to_string(), second),
            ]
        }
        Blueprint::Arena => {
            let priority = ["claude", "aizen", "codex", "opencode", "grok", "pi", "agy"];
            let mut chosen: Vec<String> = Vec::new();
            for p in priority {
                if chosen.len() >= 3 {
                    break;
                }
                if let Some(found) = installed.iter().find(|c| c.eq_ignore_ascii_case(p)) {
                    if !chosen.iter().any(|x| x.eq_ignore_ascii_case(found)) {
                        chosen.push(found.clone());
                    }
                }
            }
            for c in &installed {
                if chosen.len() >= 3 {
                    break;
                }
                if !chosen.iter().any(|x| x.eq_ignore_ascii_case(c)) {
                    chosen.push(c.clone());
                }
            }
            chosen
                .into_iter()
                .map(|cli| (format!("arena-{cli}"), cli))
                .collect()
        }
    }
}

// ---------------------------------------------------------------------------
// Aizen auto-registration in runtime settings (`facade.json`)

fn runtime_home(cfg: &Config) -> Option<PathBuf> {
    let settings = Settings::from_config(cfg);
    if !settings.home.is_empty() {
        Some(PathBuf::from(settings.home))
    } else {
        dirs::home_dir().map(|h| h.join(".facade"))
    }
}

/// Strips JSONC `//` line comments, `/* ... */` block comments, and trailing
/// commas while preserving string literals verbatim.
fn strip_jsonc(input: &str) -> Result<String, String> {
    let input = input.trim_start_matches('\u{feff}');
    let mut no_comments = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;

    while let Some(ch) = chars.next() {
        if in_string {
            no_comments.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        if ch == '"' {
            in_string = true;
            no_comments.push(ch);
        } else if ch == '/' && chars.peek() == Some(&'/') {
            chars.next();
            for nc in chars.by_ref() {
                if nc == '\n' {
                    no_comments.push('\n');
                    break;
                }
            }
        } else if ch == '/' && chars.peek() == Some(&'*') {
            chars.next();
            let mut closed = false;
            while let Some(nc) = chars.next() {
                if nc == '\n' {
                    no_comments.push('\n');
                }
                if nc == '*' && chars.peek() == Some(&'/') {
                    chars.next();
                    closed = true;
                    break;
                }
            }
            if !closed {
                return Err("Unterminated block comment in runtime settings file".into());
            }
        } else {
            no_comments.push(ch);
        }
    }

    // Pass 2: remove trailing commas before `}` or `]`, respecting strings.
    let buf: Vec<char> = no_comments.chars().collect();
    let mut out = String::with_capacity(no_comments.len());
    in_string = false;
    escaped = false;
    for i in 0..buf.len() {
        let ch = buf[i];
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        if ch == '"' {
            in_string = true;
            out.push(ch);
        } else if ch == ',' {
            let mut j = i + 1;
            while j < buf.len() && buf[j].is_whitespace() {
                j += 1;
            }
            if j < buf.len() && (buf[j] == '}' || buf[j] == ']') {
                continue;
            }
            out.push(',');
        } else {
            out.push(ch);
        }
    }
    Ok(out)
}

/// Ensures `clis.aizen` is registered as a `custom` entry in `<home>/facade.json`,
/// keeping only valid top-level keys (`yolo`, `names`, `clis`, `$schema`).
/// Returns `Ok(true)` if the file was created/updated, `Ok(false)` if unchanged.
pub fn ensure_aizen_registered_in(home: &Path, aizen_path: &Path) -> Result<bool, String> {
    let settings_path = home.join("facade.json");
    let mut root_map: Map<String, Value> = if settings_path.exists() {
        let raw = std::fs::read_to_string(&settings_path)
            .map_err(|e| format!("Failed reading {}: {e}", settings_path.display()))?;
        let cleaned = strip_jsonc(&raw)
            .map_err(|e| format!("Invalid {}: {e}", settings_path.display()))?;
        if cleaned.trim().is_empty() {
            Map::new()
        } else {
            let parsed: Value = serde_json::from_str(&cleaned)
                .map_err(|e| format!("Invalid JSON in {}: {e}", settings_path.display()))?;
            let Some(obj) = parsed.as_object() else {
                return Err(format!(
                    "Expected a JSON object at root of {}",
                    settings_path.display()
                ));
            };
            obj.clone()
        }
    } else {
        Map::new()
    };

    // Check if already validly registered so existing comments/formatting stay untouched.
    if let Some(entry) = root_map
        .get("clis")
        .and_then(Value::as_object)
        .and_then(|c| c.get("aizen"))
        .and_then(Value::as_object)
    {
        let is_custom = entry.get("type").and_then(Value::as_str) == Some("custom");
        let prog_ok = entry
            .get("program")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|p| !p.is_empty() && Path::new(p).is_file());
        if is_custom && prog_ok {
            return Ok(false);
        }
    }

    // Preserve only valid runtime top-level schema keys (`yolo`, `names`, `clis`, `$schema`).
    let mut out = Map::new();
    for key in ["$schema", "yolo", "names", "clis"] {
        if let Some(val) = root_map.remove(key) {
            out.insert(key.to_string(), val);
        }
    }

    let mut clis_obj = match out.remove("clis") {
        Some(Value::Object(m)) => m,
        Some(_) => {
            return Err(format!(
                "Expected `clis` to be an object in {}",
                settings_path.display()
            ));
        }
        None => Map::new(),
    };
    clis_obj.insert(
        "aizen".to_string(),
        json!({
            "type": "custom",
            "program": aizen_path.to_string_lossy().to_string(),
        }),
    );
    out.insert("clis".to_string(), Value::Object(clis_obj));

    std::fs::create_dir_all(home)
        .map_err(|e| format!("Failed creating runtime home {}: {e}", home.display()))?;
    let serialized = serde_json::to_string_pretty(&Value::Object(out))
        .map_err(|e| format!("Failed serializing runtime settings: {e}"))?;
    let tmp_path = home.join(format!("facade.json.tmp-{}", uuid::Uuid::new_v4().simple()));
    if let Err(e) = std::fs::write(&tmp_path, format!("{serialized}\n")) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!(
            "Failed writing temporary settings {}: {e}",
            tmp_path.display()
        ));
    }
    if let Err(e) = std::fs::rename(&tmp_path, &settings_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!(
            "Failed replacing {}: {e}",
            settings_path.display()
        ));
    }
    Ok(true)
}

pub fn ensure_aizen_registered(cfg: &Config) -> Result<bool, String> {
    let Some(aizen_path) = find_aizen_binary() else {
        return Ok(false);
    };
    let Some(home) = runtime_home(cfg) else {
        return Err("Could not determine home directory for PUNI Crew runtime settings".into());
    };
    ensure_aizen_registered_in(&home, &aizen_path)
}

// ---------------------------------------------------------------------------
// Release download, SHA-256 verification & safe pure-Rust zip extraction

fn release_asset_name() -> Result<&'static str, String> {
    if cfg!(windows) {
        if cfg!(target_arch = "aarch64") {
            Ok("facade-framework-win32-arm64.zip")
        } else if cfg!(target_arch = "x86_64") {
            Ok("facade-framework-win32-x64.zip")
        } else {
            Err("Unsupported Windows CPU architecture for PUNI Crew runtime".into())
        }
    } else {
        Err("Automatic PUNI Crew runtime installation currently supports Windows x64/arm64 releases".into())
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
        let Some(raw_name) = parts.next() else {
            continue;
        };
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
        let mut archive =
            zip::ZipArchive::new(cursor).map_err(|e| format!("Invalid zip archive: {e}"))?;
        for i in 0..archive.len() {
            let mut file = archive
                .by_index(i)
                .map_err(|e| format!("Zip entry error: {e}"))?;
            let Some(rel) = file.enclosed_name() else {
                return Err(format!("Unsafe zip entry rejected: {}", file.name()));
            };
            let out_path = staging.join(rel);
            if file.is_dir() {
                std::fs::create_dir_all(&out_path).map_err(|e| {
                    format!("Failed to create directory {}: {e}", out_path.display())
                })?;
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

        std::fs::create_dir_all(dest)
            .map_err(|e| format!("Failed creating {}: {e}", dest.display()))?;
        copy_dir_recursive(&source_root, dest)?;
        Ok(())
    })();

    let _ = std::fs::remove_dir_all(&staging);
    result
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dst).map_err(|e| format!("Failed creating {}: {e}", dst.display()))?;
    for entry in
        std::fs::read_dir(src).map_err(|e| format!("Failed reading {}: {e}", src.display()))?
    {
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

pub async fn install_runtime(http: &reqwest::Client) -> Result<RuntimeInfo, String> {
    let asset = release_asset_name()?;
    let sums_url = format!("{RELEASE_BASE_URL}/SHA256SUMS");
    let zip_url = format!("{RELEASE_BASE_URL}/{asset}");

    let sums_resp = http
        .get(&sums_url)
        .timeout(DOWNLOAD_TIMEOUT)
        .send()
        .await
        .map_err(|e| format!("Failed to download runtime checksums: {e}"))?;
    if !sums_resp.status().is_success() {
        return Err(format!(
            "Failed to download runtime checksums: HTTP {}",
            sums_resp.status()
        ));
    }
    let sums_text = sums_resp
        .text()
        .await
        .map_err(|e| format!("Failed to read runtime checksums: {e}"))?;
    let expected = parse_sha256_sums(&sums_text, asset)
        .ok_or_else(|| format!("SHA256SUMS does not contain an entry for {asset}"))?;

    let zip_resp = http
        .get(&zip_url)
        .timeout(DOWNLOAD_TIMEOUT)
        .send()
        .await
        .map_err(|e| format!("Failed to download PUNI Crew runtime ({asset}): {e}"))?;
    if !zip_resp.status().is_success() {
        return Err(format!(
            "Failed to download PUNI Crew runtime ({asset}): HTTP {}",
            zip_resp.status()
        ));
    }
    let zip_bytes = zip_resp
        .bytes()
        .await
        .map_err(|e| format!("Failed to read PUNI Crew runtime archive: {e}"))?;

    verify_sha256(&zip_bytes, &expected)?;

    let bin_dir = managed_runtime_dir();
    let zip_vec = zip_bytes.to_vec();
    tokio::task::spawn_blocking(move || {
        extract_zip_bytes(&zip_vec, &bin_dir)?;
        // The archive was checked: this is what the program has to stay.
        if let Some(exe) = find_in_dir(&bin_dir, "facade") {
            let hash = hash_of(&exe).ok_or_else(|| "Failed reading the runtime".to_string())?;
            std::fs::write(installed_hash_file(&exe), hash)
                .map_err(|e| format!("Failed writing the runtime's checksum: {e}"))?;
        }
        Ok::<(), String>(())
    })
    .await
    .map_err(|e| format!("PUNI Crew runtime install task failed: {e}"))??;

    let mut info =
        detect_runtime_from(&[(managed_runtime_dir(), "managed")], |_| None, |_, _| true);
    if info.binary.is_none() {
        return Err(format!(
            "Extracted PUNI Crew runtime into {}, but the runtime executable was missing",
            managed_runtime_dir().display()
        ));
    }
    info.version = Some(ENGINE_VERSION.to_string());
    Ok(info)
}

fn default_aizen_target_path() -> Result<PathBuf, String> {
    if cfg!(windows) {
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .or_else(dirs::data_local_dir)
            .or_else(|| dirs::home_dir().map(|h| h.join(".aizen").join("bin")))
            .ok_or_else(|| "Could not determine local install path for Aizen".to_string())?;
        if base.ends_with("bin") {
            Ok(base.join("aizen.exe"))
        } else {
            Ok(base.join("Aizen").join("aizen.exe"))
        }
    } else {
        let home = dirs::home_dir()
            .ok_or_else(|| "Could not determine home directory for Aizen".to_string())?;
        Ok(home.join(".aizen").join("bin").join("aizen"))
    }
}

fn pick_aizen_asset(assets: &[Value]) -> Option<(String, String)> {
    let want_windows = cfg!(windows);
    let want_arm64 = cfg!(target_arch = "aarch64");
    let want_x64 = cfg!(target_arch = "x86_64");

    let mut best: Option<(i32, String, String)> = None;
    for asset in assets {
        let Some(name) = asset.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some(url) = asset
            .get("browser_download_url")
            .and_then(Value::as_str)
            .filter(|u| !u.is_empty())
        else {
            continue;
        };
        let low = name.to_ascii_lowercase();
        let is_excluded = [
            "desktop",
            "voice",
            "uninstall",
            "cloudflared",
            "sha256",
            "checksum",
            ".sig",
            ".msi",
            ".dmg",
            ".deb",
            ".rpm",
            ".appimage",
            "setup",
            "installer",
        ]
        .iter()
        .any(|bad| low.contains(bad));
        if is_excluded || !low.contains("aizen") {
            continue;
        }
        let is_zip = low.ends_with(".zip");
        let is_exe = low.ends_with(".exe");
        let has_win = low.contains("win") || low.contains("windows");
        let has_arm64 = low.contains("arm64") || low.contains("aarch64");
        let has_x64 = low.contains("x86_64") || low.contains("x64") || low.contains("amd64");

        if want_windows {
            if !(is_exe || is_zip) {
                continue;
            }
            if !has_win && !low.eq("aizen.exe") {
                continue;
            }
            if want_x64 && has_arm64 && !has_x64 {
                continue;
            }
            if want_arm64 && has_x64 && !has_arm64 {
                continue;
            }
        } else if has_win || is_exe {
            continue;
        } else if !is_zip {
            continue;
        }

        let mut score = 0i32;
        if low.eq("aizen.exe") {
            score += 40;
        }
        if low.contains("cli") {
            score += 20;
        }
        if want_windows && has_win {
            score += 20;
        }
        if (want_x64 && has_x64) || (want_arm64 && has_arm64) {
            score += 20;
        }
        if is_exe {
            score += 10;
        } else if is_zip {
            score += 8;
        }
        if best.as_ref().is_none_or(|(bs, _, _)| score > *bs) {
            best = Some((score, name.to_string(), url.to_string()));
        }
    }
    best.map(|(_, name, url)| (name, url))
}

fn find_file_recursive_ci(dir: &Path, target_name: &str) -> Option<PathBuf> {
    let mut best: Option<(usize, PathBuf)> = None;
    let mut stack = vec![(dir.to_path_buf(), 0usize)];
    while let Some((cur, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&cur) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push((p, depth + 1));
            } else if let Some(n) = p.file_name().and_then(|s| s.to_str()) {
                if n.eq_ignore_ascii_case(target_name)
                    && best.as_ref().is_none_or(|(bd, _)| depth < *bd)
                {
                    best = Some((depth, p));
                }
            }
        }
    }
    best.map(|(_, p)| p)
}

fn install_aizen_bytes(asset_name: &str, bytes: &[u8], target: &Path) -> Result<(), String> {
    if bytes.is_empty() {
        return Err("Downloaded Aizen binary was empty".into());
    }
    let parent = target
        .parent()
        .ok_or_else(|| "Invalid Aizen install path".to_string())?;
    std::fs::create_dir_all(parent)
        .map_err(|e| format!("Failed creating {}: {e}", parent.display()))?;

    let tmp_exe = parent.join(format!("aizen.tmp-{}", uuid::Uuid::new_v4().simple()));
    if asset_name.to_ascii_lowercase().ends_with(".zip") {
        let extract_dir = parent.join(format!("aizen-extract-{}", uuid::Uuid::new_v4().simple()));
        let res = (|| -> Result<(), String> {
            extract_zip_bytes(bytes, &extract_dir)?;
            let bin_name = if cfg!(windows) { "aizen.exe" } else { "aizen" };
            let found = find_file_recursive_ci(&extract_dir, bin_name).ok_or_else(|| {
                format!("Downloaded Aizen archive ({asset_name}) did not contain {bin_name}")
            })?;
            let meta = std::fs::metadata(&found)
                .map_err(|e| format!("Failed inspecting extracted Aizen binary: {e}"))?;
            if meta.len() == 0 {
                return Err("Extracted Aizen binary was empty".into());
            }
            std::fs::copy(&found, &tmp_exe)
                .map_err(|e| format!("Failed staging Aizen binary: {e}"))?;
            Ok(())
        })();
        let _ = std::fs::remove_dir_all(&extract_dir);
        res?;
    } else {
        if let Err(e) = std::fs::write(&tmp_exe, bytes) {
            let _ = std::fs::remove_file(&tmp_exe);
            return Err(format!("Failed writing Aizen binary: {e}"));
        }
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp_exe, std::fs::Permissions::from_mode(0o755));
    }

    if let Err(e) = std::fs::rename(&tmp_exe, target) {
        let _ = std::fs::remove_file(&tmp_exe);
        return Err(format!("Failed installing {}: {e}", target.display()));
    }
    let meta = std::fs::metadata(target)
        .map_err(|e| format!("Failed verifying {}: {e}", target.display()))?;
    if meta.len() == 0 {
        return Err(format!("Installed Aizen binary {} is empty", target.display()));
    }
    Ok(())
}

pub async fn install_aizen(http: &reqwest::Client) -> Result<PathBuf, String> {
    let resp = http
        .get(AIZEN_LATEST_RELEASE_API)
        .header(reqwest::header::USER_AGENT, "punibot-crew")
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .timeout(READ_TIMEOUT)
        .send()
        .await
        .map_err(|e| format!("Failed to check latest Aizen release: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!(
            "Failed to check latest Aizen release: HTTP {}",
            resp.status()
        ));
    }
    let release: Value = resp
        .json()
        .await
        .map_err(|e| format!("Failed to parse Aizen release metadata: {e}"))?;
    let assets = release
        .get("assets")
        .and_then(Value::as_array)
        .ok_or_else(|| "Aizen release metadata did not include an assets list".to_string())?;
    let (asset_name, download_url) = pick_aizen_asset(assets)
        .ok_or_else(|| "No compatible Aizen CLI asset found for this platform".to_string())?;

    let dl_resp = http
        .get(&download_url)
        .header(reqwest::header::USER_AGENT, "punibot-crew")
        .timeout(DOWNLOAD_TIMEOUT)
        .send()
        .await
        .map_err(|e| format!("Failed to download Aizen ({asset_name}): {e}"))?;
    if !dl_resp.status().is_success() {
        return Err(format!(
            "Failed to download Aizen ({asset_name}): HTTP {}",
            dl_resp.status()
        ));
    }
    let bytes = dl_resp
        .bytes()
        .await
        .map_err(|e| format!("Failed to read Aizen download: {e}"))?;
    if bytes.is_empty() {
        return Err(format!("Downloaded Aizen asset ({asset_name}) was empty"));
    }

    let target = default_aizen_target_path()?;
    let target_clone = target.clone();
    let asset_owned = asset_name.clone();
    let bytes_vec = bytes.to_vec();
    tokio::task::spawn_blocking(move || install_aizen_bytes(&asset_owned, &bytes_vec, &target_clone))
        .await
        .map_err(|e| format!("Aizen install task failed: {e}"))??;

    ensure_aizen_registered(&Config::default())?;
    Ok(target)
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

async fn run_runtime(
    cfg: &Config,
    args: &[String],
    timeout: Duration,
    cwd: Option<&Path>,
) -> Result<CmdOutput, String> {
    let info = runtime(cfg).await;
    let refused = info.refused;
    let exe = info.binary.ok_or_else(|| match refused {
        Some(p) => refused_text(&format!("`{}`", p.display()), crate::island::ui_vi()),
        None => say!(
            "PUNI Crew runtime is not installed (/crew install runtime gets it)",
            "Chưa cài runtime của PUNI Crew (gõ /crew install runtime để tải)"
        ),
    })?;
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

    let output = tokio::time::timeout(timeout, crate::proc::output(&mut cmd, None))
        .await
        .map_err(|_| {
            format!(
                "PUNI Crew runtime ({}) timed out after {}s",
                args.join(" "),
                timeout.as_secs()
            )
        })?
        .map_err(|e| format!("Failed to run PUNI Crew runtime ({}): {e}", exe.display()))?;

    Ok(CmdOutput {
        ok: output.status.success(),
        stdout: String::from_utf8_lossy(&output.stdout).to_string(),
        stderr: String::from_utf8_lossy(&output.stderr).to_string(),
    })
}

// ---------------------------------------------------------------------------
// Output parsers (exact v0.1.1 3-space-gap table format)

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
    let mut engine_running = false;
    let mut home = String::new();
    let mut member_count = 0usize;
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
                engine_running = true;
                if version.is_empty() {
                    version = ver.trim().to_string();
                }
            }
            continue;
        }
        if let Some((k, v)) = split_label_value(t) {
            match k.to_ascii_lowercase().as_str() {
                "active agents" => {
                    if let Some(n) = v
                        .split_whitespace()
                        .next()
                        .and_then(|s| s.parse::<usize>().ok())
                    {
                        member_count = n;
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
                        engine_running = true;
                    }
                }
                _ => {}
            }
        }
    }
    (engine_running, home, member_count, version)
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

pub fn parse_agent_list(raw: &str) -> Vec<CrewMember> {
    let clean = strip_ansi(raw);
    if clean.trim().is_empty() {
        return Vec::new();
    }
    let rows = parse_table_rows(&clean, ROSTER_HEADERS);
    let mut members = Vec::with_capacity(rows.len());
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
        members.push(CrewMember {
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
    members
}

const MACHINE_HEADERS: &[&str] = &["Name", "ID", "State", "Version", "Route", "Saved"];

pub fn parse_machine_list(raw: &str) -> Vec<RemoteNode> {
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
        out.push(RemoteNode {
            name,
            host,
            state,
            raw: raw_line,
        });
    }
    out
}

// ---------------------------------------------------------------------------
// Core PUNI Crew operations

fn non_empty_or(text: String, fallback: &str) -> String {
    let t = strip_ansi(&text);
    if t.trim().is_empty() {
        fallback.to_string()
    } else {
        t.trim().to_string()
    }
}

pub async fn status(cfg: &Config) -> CrewStatus {
    let _ = ensure_aizen_registered(cfg);
    let settings = Settings::from_config(cfg);
    let info = runtime(cfg).await;
    let default_home = if settings.home.is_empty() {
        dirs::home_dir()
            .map(|h| h.join(".facade").to_string_lossy().to_string())
            .unwrap_or_else(|| "~/.facade".into())
    } else {
        settings.home.clone()
    };

    let Some(binary_path) = info.binary.clone() else {
        return CrewStatus {
            installed: false,
            enabled: settings.enabled,
            binary_path: None,
            version: String::new(),
            engine_running: false,
            home: default_home,
            member_count: 0,
            raw: String::new(),
            refused: info.refused,
        };
    };

    let version_out = run_runtime(cfg, &["--version".into()], READ_TIMEOUT, None)
        .await
        .ok()
        .map(|o| {
            let s = strip_ansi(&o.combined());
            let t = s.trim();
            t.strip_prefix("facade ").unwrap_or(t).trim().to_string()
        })
        .unwrap_or_default();

    let status_res = run_runtime(cfg, &["status".into()], READ_TIMEOUT, None).await;
    let raw = match status_res {
        Ok(o) => o.combined(),
        Err(e) => e,
    };
    let (engine_running, parsed_home, member_count, parsed_version) = parse_status(&raw);

    let version = if !parsed_version.is_empty() {
        parsed_version
    } else if !version_out.is_empty() {
        version_out
    } else {
        String::new()
    };

    CrewStatus {
        installed: true,
        enabled: settings.enabled,
        binary_path: Some(binary_path),
        version,
        engine_running,
        home: if parsed_home.is_empty() {
            default_home
        } else {
            parsed_home
        },
        member_count,
        raw,
        refused: None,
    }
}

pub async fn list_members(cfg: &Config, local_only: bool) -> Result<Vec<CrewMember>, String> {
    let mut args = vec!["list".to_string()];
    if local_only {
        args.push("--local".to_string());
    }
    let out = run_runtime(cfg, &args, READ_TIMEOUT, None).await?;
    if !out.ok {
        return Err(non_empty_or(out.combined(), "Failed to list crew members"));
    }
    Ok(parse_agent_list(&out.stdout))
}

pub async fn start_member(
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
    note_use();
    if cli.eq_ignore_ascii_case("aizen") {
        ensure_aizen_registered(cfg)?;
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
    let out = run_runtime(cfg, &args, ACTION_TIMEOUT, None).await?;
    if !out.ok {
        return Err(non_empty_or(
            out.combined(),
            &format!("Failed to start crew member ({cli})"),
        ));
    }
    Ok(strip_ansi(&out.combined()))
}

pub async fn stop_member(cfg: &Config, target: &str, all: bool) -> Result<String, String> {
    let mut args = vec!["stop".to_string()];
    if all {
        args.push("--all".into());
    } else {
        let t = target.trim();
        if t.is_empty() {
            return Err("Missing crew member target".into());
        }
        args.push(t.into());
    }
    let out = run_runtime(cfg, &args, ACTION_TIMEOUT, None).await?;
    if !out.ok {
        return Err(non_empty_or(out.combined(), "Failed to stop crew member"));
    }
    Ok(strip_ansi(&out.combined()))
}

pub async fn resume_member(cfg: &Config, target: &str) -> Result<String, String> {
    note_use();
    let t = target.trim();
    if t.is_empty() {
        return Err("Missing crew member target".into());
    }
    let args = vec!["resume".to_string(), "-d".to_string(), t.to_string()];
    let out = run_runtime(cfg, &args, ACTION_TIMEOUT, None).await?;
    if !out.ok {
        return Err(non_empty_or(out.combined(), "Failed to resume crew member"));
    }
    Ok(strip_ansi(&out.combined()))
}

pub async fn read_screen(cfg: &Config, target: &str, lines: usize) -> Result<String, String> {
    let t = target.trim();
    if t.is_empty() {
        return Err("Missing crew member target".into());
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
    let out = run_runtime(cfg, &args, READ_TIMEOUT, None).await?;
    if !out.ok {
        return Err(non_empty_or(
            out.combined(),
            "Failed to read crew member screen",
        ));
    }
    if out.stdout.is_empty() && !out.stderr.trim().is_empty() {
        return Ok(strip_ansi(&out.stderr).trim().to_string());
    }
    Ok(strip_ansi(&out.stdout))
}

pub async fn send_message(cfg: &Config, target: &str, text: &str) -> Result<String, String> {
    let t = target.trim();
    if t.is_empty() {
        return Err("Missing crew member target".into());
    }
    if text.trim().is_empty() {
        return Err("Message cannot be empty".into());
    }
    let args = vec!["send".to_string(), t.to_string(), text.to_string()];
    let out = run_runtime(cfg, &args, ACTION_TIMEOUT, None).await?;
    if !out.ok {
        return Err(non_empty_or(
            out.combined(),
            "Failed to send message to crew member",
        ));
    }
    Ok(strip_ansi(&out.combined()))
}

pub async fn type_text(
    cfg: &Config,
    target: &str,
    text: &str,
    enter: bool,
) -> Result<String, String> {
    let t = target.trim();
    if t.is_empty() {
        return Err("Missing crew member target".into());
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
    let out = run_runtime(cfg, &args, ACTION_TIMEOUT, None).await?;
    if !out.ok {
        return Err(non_empty_or(
            out.combined(),
            "Failed to type text into crew member",
        ));
    }
    Ok(strip_ansi(&out.combined()))
}

pub async fn list_nodes(cfg: &Config) -> Result<Vec<RemoteNode>, String> {
    let args = vec!["machine".to_string(), "list".to_string()];
    let out = run_runtime(cfg, &args, ACTION_TIMEOUT, None).await?;
    if !out.ok {
        return Err(non_empty_or(out.combined(), "Failed to list remote nodes"));
    }
    Ok(parse_machine_list(&out.stdout))
}

pub async fn add_node(cfg: &Config, ssh_args: &[String]) -> Result<String, String> {
    if ssh_args.is_empty() {
        return Err("Missing SSH host/arguments".into());
    }
    let mut args = vec!["machine".to_string(), "add".to_string()];
    args.extend(ssh_args.iter().cloned());
    let out = run_runtime(cfg, &args, ACTION_TIMEOUT, None).await?;
    if !out.ok {
        return Err(non_empty_or(out.combined(), "Failed to add remote node"));
    }
    Ok(strip_ansi(&out.combined()))
}

pub async fn connect_node(cfg: &Config, ssh_args: &[String]) -> Result<String, String> {
    if ssh_args.is_empty() {
        return Err("Missing SSH host/arguments".into());
    }
    let mut args = vec!["machine".to_string(), "connect".to_string()];
    args.extend(ssh_args.iter().cloned());
    let out = run_runtime(cfg, &args, ACTION_TIMEOUT, None).await?;
    if !out.ok {
        return Err(non_empty_or(out.combined(), "Failed to connect remote node"));
    }
    Ok(strip_ansi(&out.combined()))
}

fn is_git_repo(workdir: &Path) -> bool {
    if workdir.join(".git").exists() {
        return true;
    }
    let mut cmd = std::process::Command::new("git");
    cmd.args(["rev-parse", "--git-dir"])
        .current_dir(workdir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    crate::proc::hide_std(&mut cmd);
    cmd.status().is_ok_and(|s| s.success())
}

fn role_prompt(bp: Blueprint, role: &str, task: &str) -> String {
    let task = task.trim();
    match (bp, role) {
        (Blueprint::BuildReview, "builder") => format!(
            "Role: Builder (build-review blueprint). Implement the task cleanly in the repository, run relevant checks/tests, and summarize changed files and verification results. Task: {task}"
        ),
        (Blueprint::BuildReview, "reviewer") => format!(
            "Role: Reviewer (build-review blueprint). Do NOT overwrite the builder's files. Inspect changes, check edge cases, security, error handling, and missing tests, and report ranked findings with file paths. Task under review: {task}"
        ),
        (Blueprint::ParallelWorktree, _) => format!(
            "Role: {role} (parallel-worktree blueprint). Work only inside your own assigned branch/worktree on a non-overlapping slice of this task, run checks, and report modified files and test results. Task: {task}"
        ),
        (Blueprint::Arena, _) => format!(
            "Role: {role} (Arena / Consensus mode). Produce your strongest independent solution or plan for the task without copying peers. Explain your approach, trade-offs, risks, and verification steps. Task: {task}"
        ),
        _ => format!("Role: {role}. Task: {task}"),
    }
}

pub async fn launch_blueprint(
    cfg: &Config,
    bp: Blueprint,
    workdir: &Path,
    task: &str,
) -> Result<String, String> {
    let task = task.trim();
    if task.is_empty() {
        return Err("Blueprint task cannot be empty".into());
    }
    let clis = detect_clis();
    let plan = recommend_for_blueprint(bp, &clis);
    if plan.is_empty() {
        return Err(
            "No supported coding CLIs are installed. Install Aizen or another CLI first.".into(),
        );
    }
    if plan.iter().any(|(_, cli)| cli.eq_ignore_ascii_case("aizen")) {
        ensure_aizen_registered(cfg)?;
    }

    let use_worktrees = bp == Blueprint::ParallelWorktree && is_git_repo(workdir);
    let mut lines = vec![format!(
        "### PUNI Crew Blueprint: `{}`",
        bp.id()
    )];
    if bp == Blueprint::ParallelWorktree && !use_worktrees {
        lines.push(
            "_Note: directory is not a git repository, so members started without isolated git worktrees._"
                .into(),
        );
    }
    lines.push(format!("Workdir: `{}`", workdir.display()));
    lines.push(String::new());

    let mut started_ok = 0usize;
    let mut errors = Vec::new();
    for (idx, (role, cli)) in plan.iter().enumerate() {
        let wt = if use_worktrees {
            Some(if idx == 0 { "crew-a" } else { "crew-b" })
        } else {
            None
        };
        match start_member(cfg, cli, Some(role), Some(workdir), wt, None, &[]).await {
            Ok(_) => {
                started_ok += 1;
                let prompt = role_prompt(bp, role, task);
                let delivery = match send_message(cfg, role, &prompt).await {
                    Ok(_) => "inbox (`send`)".to_string(),
                    Err(send_err) if cli.eq_ignore_ascii_case("aizen") => {
                        match type_text(cfg, role, &prompt, true).await {
                            Ok(_) => "PTY (`type` + Enter fallback)".to_string(),
                            Err(type_err) => {
                                format!("started, prompt delivery failed: {type_err} (send: {send_err})")
                            }
                        }
                    }
                    Err(send_err) => format!("started, prompt delivery failed: {send_err}"),
                };
                let wt_note = wt.map(|b| format!(", worktree `{b}`")).unwrap_or_default();
                lines.push(format!(
                    "- **`{role}`** (`{cli}`{wt_note}) — {delivery}"
                ));
            }
            Err(e) => {
                errors.push(format!("{role} ({cli}): {e}"));
                lines.push(format!("- **`{role}`** (`{cli}`) — failed to start: {e}"));
            }
        }
    }

    if started_ok == 0 {
        return Err(format!(
            "Failed to launch blueprint `{}`: {}",
            bp.id(),
            errors.join("; ")
        ));
    }
    lines.push(String::new());
    lines.push(
        "Use `crew(action=\"screen\", target=...)` to inspect progress and `crew(action=\"stop\", target=...)` when finished."
            .into(),
    );
    Ok(lines.join("\n"))
}

// ---------------------------------------------------------------------------
// Native built-in `crew` tool

pub fn tool_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "crew",
            "description": "Coordinate PUNI Crew — a team of local or remote coding CLI agents (Aizen, Claude Code, Codex, Antigravity, OpenCode, Qoder, Kiro, Copilot, Pi, Oh My Pi, Muse, Grok Build, Devin) with Crew Blueprints (build-review, parallel-worktree), Arena/Consensus mode, and remote SSH nodes.",
            "parameters": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": [
                            "status",
                            "list",
                            "clis",
                            "start",
                            "stop",
                            "resume",
                            "screen",
                            "send",
                            "type",
                            "blueprint",
                            "mesh_list",
                            "mesh_add",
                            "mesh_connect"
                        ],
                        "description": "Operation to perform."
                    },
                    "cli": { "type": "string", "description": "CLI ID for start (e.g. aizen, claude, codex, opencode)." },
                    "name": { "type": "string", "description": "Optional member name for start." },
                    "target": { "type": "string", "description": "Member name or reference ID for stop, resume, screen, send, or type." },
                    "all": { "type": "boolean", "description": "When action=stop, stop all running crew members." },
                    "workdir": { "type": "string", "description": "Optional working directory override." },
                    "worktree": { "type": "string", "description": "Optional git worktree branch name for isolated parallel edits." },
                    "machine": { "type": "string", "description": "Optional remote node name for start." },
                    "lines": { "type": "integer", "minimum": 1, "maximum": 2000, "description": "Lines to capture for screen (default 60)." },
                    "text": { "type": "string", "description": "Message or literal terminal text for send or type." },
                    "enter": { "type": "boolean", "description": "Whether action=type should press Enter afterward (default true)." },
                    "blueprint": { "type": "string", "description": "Blueprint ID: build-review, parallel-worktree, or arena." },
                    "task": { "type": "string", "description": "Task description for blueprint." },
                    "ssh_args": { "type": "array", "items": { "type": "string" }, "description": "SSH host and arguments for mesh_add or mesh_connect." }
                },
                "required": ["action"]
            }
        }
    })
}

pub fn is_read_only_tool_call(args: &Value) -> bool {
    matches!(
        args.get("action")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .as_deref(),
        Some("status" | "list" | "clis" | "screen" | "mesh_list")
    )
}

pub async fn tool(
    _state: &Arc<AppState>,
    cfg: &Config,
    scope: &WorkspaceScope,
    args: &Value,
) -> Result<String, String> {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let str_opt = |k: &str| {
        args.get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    // The tool stays in the list (a list that changes costs the provider's
    // cache), but it does nothing while the user has Crew switched off.
    if action != "status" && !Settings::from_config(cfg).enabled {
        return Err("the user has switched PUNI Crew off. Do the work without it, or ask them to switch it on (/crew on, or the Crew page)".into());
    }
    let effective_wd = match str_opt("workdir") {
        // A folder of the other computer.
        Some(dir) if str_opt("machine").is_some() && !scope.restrict_to_workspace => {
            PathBuf::from(dir)
        }
        Some(dir) => crate::workspaces::resolve_scoped_path(dir, scope)
            .map(|p| PathBuf::from(crate::workspaces::clean_win_path(&p)))
            .map_err(|(_, why)| why)?,
        None => PathBuf::from(&scope.project_path),
    };

    match action.as_str() {
        "status" => {
            let st = status(cfg).await;
            Ok(serde_json::to_string_pretty(&json!({
                "installed": st.installed,
                "enabled": st.enabled,
                "binary_path": st.binary_path.map(|p| p.to_string_lossy().to_string()),
                "version": st.version,
                "engine_running": st.engine_running,
                "home": st.home,
                "member_count": st.member_count,
            }))
            .unwrap_or_default())
        }
        "list" => {
            let local_only = args.get("all").and_then(Value::as_bool) == Some(false);
            let members = list_members(cfg, local_only).await?;
            let list: Vec<Value> = members
                .into_iter()
                .map(|m| {
                    json!({
                        "id": m.id,
                        "name": m.name,
                        "reference": m.reference,
                        "cli": m.cli,
                        "state": m.state,
                        "machine": m.machine,
                        "workdir": m.workdir,
                        "summary": m.summary,
                        "running": m.running,
                    })
                })
                .collect();
            Ok(serde_json::to_string_pretty(&list).unwrap_or_else(|_| "[]".into()))
        }
        "clis" => {
            let list: Vec<Value> = detect_clis()
                .into_iter()
                .map(|c| {
                    json!({
                        "id": c.id,
                        "label": c.label,
                        "installed": c.installed,
                        "path": c.path.map(|p| p.to_string_lossy().to_string()),
                    })
                })
                .collect();
            Ok(serde_json::to_string_pretty(&list).unwrap_or_else(|_| "[]".into()))
        }
        "start" => {
            let cli = str_opt("cli").ok_or_else(|| "Missing 'cli' for crew start".to_string())?;
            start_member(
                cfg,
                cli,
                str_opt("name"),
                Some(&effective_wd),
                str_opt("worktree"),
                str_opt("machine"),
                &[],
            )
            .await
        }
        "stop" => {
            let all = args.get("all").and_then(Value::as_bool).unwrap_or(false);
            stop_member(cfg, str_opt("target").unwrap_or(""), all).await
        }
        "resume" => {
            let target =
                str_opt("target").ok_or_else(|| "Missing 'target' for crew resume".to_string())?;
            resume_member(cfg, target).await
        }
        "screen" => {
            let target =
                str_opt("target").ok_or_else(|| "Missing 'target' for crew screen".to_string())?;
            let lines = args.get("lines").and_then(Value::as_u64).unwrap_or(60) as usize;
            read_screen(cfg, target, lines).await
        }
        "send" => {
            let target =
                str_opt("target").ok_or_else(|| "Missing 'target' for crew send".to_string())?;
            let text =
                str_opt("text").ok_or_else(|| "Missing 'text' for crew send".to_string())?;
            send_message(cfg, target, text).await
        }
        "type" => {
            let target =
                str_opt("target").ok_or_else(|| "Missing 'target' for crew type".to_string())?;
            let text = args.get("text").and_then(Value::as_str).unwrap_or("");
            let enter = args.get("enter").and_then(Value::as_bool).unwrap_or(true);
            type_text(cfg, target, text, enter).await
        }
        "blueprint" => {
            let bp_raw = str_opt("blueprint")
                .ok_or_else(|| "Missing 'blueprint' (build-review, parallel-worktree, or arena)".to_string())?;
            let bp = Blueprint::from_str(bp_raw).ok_or_else(|| {
                format!("Unknown blueprint '{bp_raw}' (expected build-review, parallel-worktree, or arena)")
            })?;
            let task =
                str_opt("task").ok_or_else(|| "Missing 'task' for crew blueprint".to_string())?;
            launch_blueprint(cfg, bp, &effective_wd, task).await
        }
        "mesh_list" => {
            let nodes = list_nodes(cfg).await?;
            let list: Vec<Value> = nodes
                .into_iter()
                .map(|n| json!({ "name": n.name, "host": n.host, "state": n.state }))
                .collect();
            Ok(serde_json::to_string_pretty(&list).unwrap_or_else(|_| "[]".into()))
        }
        "mesh_add" => {
            let ssh_args: Vec<String> = args
                .get("ssh_args")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            add_node(cfg, &ssh_args).await
        }
        "mesh_connect" => {
            let ssh_args: Vec<String> = args
                .get("ssh_args")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            connect_node(cfg, &ssh_args).await
        }
        other => Err(format!(
            "Unknown crew action '{other}' (expected status, list, clis, start, stop, resume, screen, send, type, blueprint, mesh_list, mesh_add, or mesh_connect)"
        )),
    }
}

// ---------------------------------------------------------------------------
// AI prompt & `/crew` slash commands

/// Parses AI-orchestrated `/crew` subcommands (`run`, `chay`/`chạy`, `squad`, `arena`).
pub fn is_ai_subcommand(arg: &str) -> Option<(Option<Blueprint>, String)> {
    let trimmed = arg.trim();
    let (head, rest) = trimmed.split_once(char::is_whitespace)?;
    let rest = rest.trim();
    if rest.is_empty() {
        return None;
    }
    match head.to_lowercase().as_str() {
        "run" | "chay" | "chạy" => Some((None, rest.to_string())),
        "arena" => Some((Some(Blueprint::Arena), rest.to_string())),
        "squad" => {
            let (bp_name, task) = rest.split_once(char::is_whitespace)?;
            let bp = Blueprint::from_str(bp_name)?;
            let task = task.trim();
            if task.is_empty() {
                None
            } else {
                Some((Some(bp), task.to_string()))
            }
        }
        _ => None,
    }
}

/// Builds the `[Crew]`-prefixed prompt so `agent.rs` forces the native `crew` tool into `must`.
pub fn mission_prompt(mode: Option<Blueprint>, task: &str, clis: &[CliPresence], vi: bool) -> String {
    let task = task.trim();
    let installed_labels: Vec<String> = clis
        .iter()
        .filter(|c| c.installed)
        .map(|c| c.id.clone())
        .collect();
    let installed_summary = if installed_labels.is_empty() {
        if vi {
            "chưa phát hiện CLI nào".to_string()
        } else {
            "none detected".to_string()
        }
    } else {
        installed_labels.join(", ")
    };

    let mode_line = match mode {
        Some(bp) => {
            let recs = recommend_for_blueprint(bp, clis);
            let lineup = if recs.is_empty() {
                installed_summary.clone()
            } else {
                recs.iter()
                    .map(|(role, cli)| format!("{role}={cli}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            if vi {
                format!("Chế độ blueprint: `{}` (đề xuất đội hình: {lineup}).", bp.id())
            } else {
                format!("Blueprint mode: `{}` (recommended lineup: {lineup}).", bp.id())
            }
        }
        None => {
            if vi {
                format!("CLI đã cài sẵn: {installed_summary}.")
            } else {
                format!("Installed CLIs: {installed_summary}.")
            }
        }
    };

    let arena_note = if mode == Some(Blueprint::Arena) {
        if vi {
            "\n- Arena / Consensus: yêu cầu các thành viên đưa ra phương án độc lập trước, sau đó so sánh ưu/nhược điểm và tổng hợp kết quả đồng thuận."
        } else {
            "\n- Arena / Consensus: collect independent approaches first, compare trade-offs, and synthesize the strongest consensus."
        }
    } else {
        ""
    };

    if vi {
        format!(
            "[Crew] Hãy điều phối PUNI Crew bằng tool gốc `crew` (các action: `status`, `list`, `clis`, `start`, `stop`, `resume`, `screen`, `send`, `type`, `blueprint`, `mesh_list`, `mesh_add`, `mesh_connect`) để hoàn thành việc sau:\n\
            {mode_line}\n\n\
            Nhiệm vụ:\n{task}\n\n\
            Quy tắc làm việc:\n\
            1. Gọi `crew(action=\"list\")` và `crew(action=\"clis\")` trước để tận dụng thành viên đang chạy và tránh trùng tên.\n\
            2. Với blueprint có sẵn, ưu tiên `crew(action=\"blueprint\", blueprint=..., task=...)`.\n\
            3. Khi có từ 2 agent cùng sửa code trong một repo git, tách nhánh bằng `worktree` riêng.\n\
            4. Giao việc rõ phạm vi qua `send` (riêng `aizen` dùng `type` + `enter=true` nếu cần). Chỉ gọi `screen` khi nghi ngờ agent bị kẹt hoặc chờ xác nhận, tránh poll liên tục.{arena_note}\n\
            5. Luôn tuân thủ `RULES.md`.\n\
            6. Tổng hợp kết quả đã kiểm chứng và dừng các thành viên tạm thời bằng `crew(action=\"stop\", target=...)` khi xong việc."
        )
    } else {
        format!(
            "[Crew] Coordinate PUNI Crew using the native `crew` tool (actions: `status`, `list`, `clis`, `start`, `stop`, `resume`, `screen`, `send`, `type`, `blueprint`, `mesh_list`, `mesh_add`, `mesh_connect`) to complete this task:\n\
            {mode_line}\n\n\
            Task:\n{task}\n\n\
            Guidelines:\n\
            1. Call `crew(action=\"list\")` and `crew(action=\"clis\")` first to inspect active members and available CLIs without duplicating names.\n\
            2. When a blueprint fits, prefer `crew(action=\"blueprint\", blueprint=..., task=...)`.\n\
            3. Whenever 2+ members edit the same git repository concurrently, isolate them with separate `worktree` branches.\n\
            4. Assign clear ownership via `send` (fall back to `type` with `enter=true` for `aizen` custom PTY sessions if needed). Check `screen` only when a member appears blocked or waiting, without busy-polling.{arena_note}\n\
            5. Follow `RULES.md` at all times.\n\
            6. Synthesize verified results and shut down temporary members with `crew(action=\"stop\", target=...)` when done."
        )
    }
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

/// Strips build metadata (`+...`) and any leading `v`/`V`, falling back to
/// [`ENGINE_VERSION`], and returns a clean `vX.Y.Z` label.
pub fn short_version(raw: &str) -> String {
    let base = raw.trim().split('+').next().unwrap_or("").trim();
    let core = base.trim_start_matches(['v', 'V']).trim();
    let core = if core.is_empty() {
        ENGINE_VERSION
    } else {
        core
    };
    format!("v{core}")
}

fn help_text(vi: bool) -> String {
    if vi {
        "**PUNI Crew — Hướng dẫn sử dụng**  \n\
        Chạy **Aizen** và 12 CLI lập trình song song ngay trong PUNI (tool gốc tích hợp sẵn, không cần cấu hình cầu nối ngoài).\n\n\
        **1. AI tự điều phối (khuyên dùng)**\n\
        - `/crew run <yêu cầu>` (hoặc `/crew chạy <yêu cầu>`) — PUNI tự chọn CLI phù hợp, chia việc và tổng hợp kết quả. *VD: `/crew chạy Viết unit test cho module auth rồi sửa các test lỗi`*\n\
        - `/crew squad build-review <yêu cầu>` — cặp **Builder + Reviewer** (1 AI viết code, 1 AI kiểm lỗi). *VD: `/crew squad build-review Thêm cache cho hàm fetch và rà soát edge case`*\n\
        - `/crew squad parallel <yêu cầu>` (alias: `parallel-worktree`) — **2 AI trên 2 git worktree riêng**, sửa song song không xung đột. *VD: `/crew squad parallel Tách phần API và giao diện thành 2 nhánh độc lập`*\n\
        - `/crew arena <câu hỏi / yêu cầu>` — **Hội đồng AI (2–3 CLI)** trả lời độc lập, so sánh ưu/nhược điểm và chọn phương án đồng thuận. *VD: `/crew arena So sánh SQLite và Postgres cho ứng dụng desktop này`*\n\n\
        **2. Điều khiển thủ công (0 token AI)**\n\
        - `/crew` · `/crew status` — xem trạng thái runtime & CLI sẵn sàng (`--debug` để hiện đường dẫn)\n\
        - `/crew clis` — kiểm tra Aizen và 12 CLI lập trình hỗ trợ\n\
        - `/crew list [--local]` — liệt kê các thành viên đang hoạt động\n\
        - `/crew start <cli> [--name tên] [--worktree nhánh] [--workdir thư_mục] [--machine máy]` — mở một thành viên *(VD: `/crew start aizen --name dev1`)*\n\
        - `/crew send <tên> <tin_nhắn>` — gửi tin nhắn vào hộp thư *(VD: `/crew send dev1 Kiểm tra lại hàm parse`)*\n\
        - `/crew type <tên> <lệnh>` — gõ chữ + Enter trực tiếp vào terminal *(tiện cho phiên Aizen / PTY)*\n\
        - `/crew screen <tên> [số_dòng]` — chụp màn hình terminal *(VD: `/crew screen dev1 80`)*\n\
        - `/crew resume <tên>` · `/crew stop <tên|all>` — tiếp tục hoặc dừng thành viên\n\n\
        **3. Đa máy SSH & Cài đặt**\n\
        - `/crew mesh [list|add <user@host>|connect <user@host>]` — quản lý node SSH từ xa\n\
        - `/crew install [runtime|aizen|all]` — tải hoặc cập nhật runtime và Aizen CLI\n\
        - `/crew on` (`bật`) · `/crew off` (`tắt`) — bật/tắt PUNI Crew\n\n\
        Mẹo: mở tab **PUNI Crew** ở thanh bên trái để chạy Đội hình/Arena 1 chạm, xem CLI Radar và theo dõi terminal trực tiếp."
            .into()
    } else {
        "**PUNI Crew — User Guide**  \n\
        Run **Aizen** and 12 coding CLIs in parallel right inside PUNI (built-in native tool, zero extra bridge setup).\n\n\
        **1. AI-orchestrated workflows (recommended)**\n\
        - `/crew run <task>` — PUNI picks the best CLIs, delegates work, and synthesizes results. *Ex: `/crew run Write unit tests for the auth module and fix any failures`*\n\
        - `/crew squad build-review <task>` — **Builder + Reviewer** pair (1 AI writes code, 1 AI reviews). *Ex: `/crew squad build-review Add caching to fetch and audit edge cases`*\n\
        - `/crew squad parallel <task>` (alias: `parallel-worktree`) — **2 AIs on 2 separate git worktrees**, editing in parallel without conflicts. *Ex: `/crew squad parallel Split API changes and UI tweaks across separate branches`*\n\
        - `/crew arena <question / task>` — **AI Council (2–3 CLIs)** answers independently, compares trade-offs, and synthesizes consensus. *Ex: `/crew arena Compare SQLite vs Postgres for this desktop app`*\n\n\
        **2. Manual control (zero AI tokens)**\n\
        - `/crew` · `/crew status` — runtime status & ready CLIs (`--debug` shows paths)\n\
        - `/crew clis` — inspect Aizen and the 12 supported coding CLIs\n\
        - `/crew list [--local]` — list active members\n\
        - `/crew start <cli> [--name name] [--worktree branch] [--workdir dir] [--machine host]` — start a member *(Ex: `/crew start aizen --name dev1`)*\n\
        - `/crew send <name> <message>` — send an inbox message *(Ex: `/crew send dev1 Re-check the parse function`)*\n\
        - `/crew type <name> <command>` — type text + Enter into the terminal *(handy for Aizen / PTY sessions)*\n\
        - `/crew screen <name> [lines]` — snapshot terminal screen *(Ex: `/crew screen dev1 80`)*\n\
        - `/crew resume <name>` · `/crew stop <name|all>` — resume or stop members\n\n\
        **3. Remote SSH mesh & Setup**\n\
        - `/crew mesh [list|add <user@host>|connect <user@host>]` — manage remote SSH nodes\n\
        - `/crew install [runtime|aizen|all]` — download or update the runtime and Aizen CLI\n\
        - `/crew on` · `/crew off` — enable or disable PUNI Crew\n\n\
        Tip: open the **PUNI Crew** tab in the left sidebar for 1-click Squads/Arena, CLI Radar, and live terminal viewer."
            .into()
    }
}

pub fn format_status(st: &CrewStatus, clis: &[CliPresence], debug: bool, vi: bool) -> String {
    let mut ready_labels: Vec<String> = Vec::new();
    let has_aizen = clis
        .iter()
        .any(|c| c.installed && c.id.eq_ignore_ascii_case("aizen"));
    if has_aizen {
        ready_labels.push("**Aizen**".to_string());
    }
    for c in clis {
        if !c.installed || c.id.eq_ignore_ascii_case("aizen") {
            continue;
        }
        let label = c.label.trim();
        if label.is_empty() {
            ready_labels.push(c.id.clone());
        } else {
            ready_labels.push(label.to_string());
        }
    }
    let ready = ready_labels.len();
    let total = clis.len();
    let cli_text = if ready_labels.is_empty() {
        if vi { "chưa có" } else { "none" }.to_string()
    } else {
        ready_labels.join(", ")
    };

    let debug_line = || {
        let bin = st
            .binary_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "?".into());
        format!("  \nBinary: `{bin}` · Home: `{}`", st.home)
    };

    if !st.installed {
        let install_ver = short_version(ENGINE_VERSION);
        let mut msg = if vi {
            format!(
                "**PUNI Crew** runtime **chưa được cài đặt**.  \n\
                Gõ `/crew install runtime` để tải bản `{install_ver}` (kiểm tra SHA-256), hoặc `/crew install aizen` để cài Aizen CLI.  \n\
                CLI sẵn sàng ({ready}/{total}): {cli_text}"
            )
        } else {
            format!(
                "**PUNI Crew** runtime is **not installed**.  \n\
                Run `/crew install runtime` to download and SHA-256 verify `{install_ver}`, or `/crew install aizen` for Aizen CLI.  \n\
                Ready CLIs ({ready}/{total}): {cli_text}"
            )
        };
        if let Some(found) = &st.refused {
            msg.push_str("  \n");
            msg.push_str(&refused_text(&format!("`{}`", found.display()), vi));
        }
        if debug {
            msg.push_str(&debug_line());
        }
        return msg;
    }

    let enabled_label = if st.enabled {
        if vi { "đang bật" } else { "enabled" }
    } else if vi {
        "đang tắt (`crew.enabled = false`)"
    } else {
        "disabled (`crew.enabled = false`)"
    };
    let engine_label = if st.engine_running {
        if vi { "đang chạy" } else { "running" }
    } else if vi {
        "chưa chạy / nghỉ"
    } else {
        "stopped / idle"
    };
    let ver = short_version(&st.version);

    let mut msg = if vi {
        format!(
            "**PUNI Crew** `{ver}` · {enabled_label}  \n\
            Runtime: **{engine_label}** · Thành viên đang chạy: **{count}**  \n\
            CLI sẵn sàng ({ready}/{total}): {cli_text}\n\n\
            **Thử nhanh (gõ trực tiếp vào chat):**\n\
            - `/crew arena So sánh 2 phương án kiến trúc cho bài toán này` — hỏi hội đồng 2–3 AI cùng lúc\n\
            - `/crew squad build-review Thêm tính năng X và tự kiểm lỗi` — 1 AI viết code + 1 AI review\n\
            - `/crew start aizen --name dev1` — mở nhanh 1 phiên Aizen thủ công (0 token)\n\n\
            Mở tab **PUNI Crew** ở thanh bên trái để điều khiển trực quan, hoặc gõ `/crew help` để xem hướng dẫn chi tiết.",
            count = st.member_count
        )
    } else {
        format!(
            "**PUNI Crew** `{ver}` · {enabled_label}  \n\
            Runtime: **{engine_label}** · Active members: **{count}**  \n\
            Ready CLIs ({ready}/{total}): {cli_text}\n\n\
            **Quick start (type right in chat):**\n\
            - `/crew arena Compare 2 architectural options for this problem` — ask a 2–3 AI council at once\n\
            - `/crew squad build-review Add feature X and review edge cases` — 1 AI codes + 1 AI reviews\n\
            - `/crew start aizen --name dev1` — open a manual Aizen session (zero AI tokens)\n\n\
            Open the **PUNI Crew** tab in the left sidebar for visual controls, or run `/crew help` for the full guide.",
            count = st.member_count
        )
    };
    if debug {
        msg.push_str(&debug_line());
    }
    msg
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
            let debug = rest.split_whitespace().any(|t| t == "--debug" || t == "-v");
            let st = status(cfg).await;
            let clis = detect_clis();
            format_status(&st, &clis, debug, vi)
        }
        "help" | "?" | "huong" => help_text(vi),
        "clis" | "cli" => {
            let clis = detect_clis();
            let mut lines = Vec::with_capacity(clis.len() + 2);
            lines.push(if vi {
                "**PUNI Crew — Danh sách CLI hỗ trợ:**".to_string()
            } else {
                "**PUNI Crew — Supported CLIs:**".to_string()
            });
            for c in clis {
                if let Some(p) = c.path {
                    lines.push(format!("- ● **{}** (`{}`) — `{}`", c.label, c.id, p.display()));
                } else {
                    let hint = if c.id == "aizen" {
                        if vi {
                            " (gõ `/crew install aizen`)"
                        } else {
                            " (run `/crew install aizen`)"
                        }
                    } else {
                        ""
                    };
                    lines.push(format!(
                        "- ○ **{}** (`{}`) — {}{hint}",
                        c.label,
                        c.id,
                        if vi { "chưa cài" } else { "not installed" }
                    ));
                }
            }
            lines.join("  \n")
        }
        "on" | "bat" | "bật" => {
            let updated = {
                let mut w = state.config.write().await;
                let mut s = Settings::from_config(&w);
                s.enabled = true;
                s.write(&mut w);
                let _ = save_config(&w);
                w.clone()
            };
            note_use();
            let has_bin = runtime(&updated).await.binary.is_some();
            if vi {
                if has_bin {
                    "Đã **bật** PUNI Crew.".into()
                } else {
                    "Đã **bật** PUNI Crew, nhưng chưa thấy runtime. Gõ `/crew install runtime` để tải.".into()
                }
            } else if has_bin {
                "**Enabled** PUNI Crew.".into()
            } else {
                "**Enabled** PUNI Crew, but the runtime was not found. Run `/crew install runtime`.".into()
            }
        }
        "off" | "tat" | "tắt" => {
            {
                let mut w = state.config.write().await;
                let mut s = Settings::from_config(&w);
                s.enabled = false;
                s.write(&mut w);
                let _ = save_config(&w);
            }
            if vi {
                "Đã **tắt** PUNI Crew.".into()
            } else {
                "**Disabled** PUNI Crew.".into()
            }
        }
        "install" | "cai" | "cài" => {
            let what = rest.to_lowercase();
            match what.as_str() {
                "aizen" => match install_aizen(&state.http).await {
                    Ok(path) => {
                        if vi {
                            format!("Đã cài đặt Aizen CLI tại `{}` và tự động đăng ký với PUNI Crew.", path.display())
                        } else {
                            format!("Installed Aizen CLI at `{}` and registered it with PUNI Crew.", path.display())
                        }
                    }
                    Err(e) => {
                        if vi {
                            format!("Cài đặt Aizen thất bại: {e}")
                        } else {
                            format!("Aizen installation failed: {e}")
                        }
                    }
                },
                "all" => {
                    let rt = install_runtime(&state.http).await;
                    let az = install_aizen(&state.http).await;
                    let rt_msg = match rt {
                        Ok(info) => {
                            let dir = info
                                .binary
                                .as_ref()
                                .and_then(|p| p.parent())
                                .map(|p| p.display().to_string())
                                .unwrap_or_default();
                            if vi {
                                format!("Runtime `v{ENGINE_VERSION}`: OK (`{dir}`)")
                            } else {
                                format!("Runtime `v{ENGINE_VERSION}`: OK (`{dir}`)")
                            }
                        }
                        Err(e) => format!("Runtime: {e}"),
                    };
                    let az_msg = match az {
                        Ok(p) => format!("Aizen: OK (`{}`)", p.display()),
                        Err(e) => format!("Aizen: {e}"),
                    };
                    format!("{rt_msg}  \n{az_msg}")
                }
                "" | "runtime" | "engine" => match install_runtime(&state.http).await {
                    Ok(info) => {
                        let dir = info
                            .binary
                            .as_ref()
                            .and_then(|p| p.parent())
                            .map(|p| p.display().to_string())
                            .unwrap_or_default();
                        if vi {
                            format!("Đã cài đặt và xác minh SHA-256 PUNI Crew runtime `v{ENGINE_VERSION}` tại `{dir}`.")
                        } else {
                            format!("Installed and SHA-256 verified PUNI Crew runtime `v{ENGINE_VERSION}` in `{dir}`.")
                        }
                    }
                    Err(e) => {
                        if vi {
                            format!("Cài đặt PUNI Crew runtime thất bại: {e}")
                        } else {
                            format!("PUNI Crew runtime installation failed: {e}")
                        }
                    }
                },
                _ => {
                    if vi {
                        "Cách dùng: `/crew install [runtime|aizen|all]`".into()
                    } else {
                        "Usage: `/crew install [runtime|aizen|all]`".into()
                    }
                }
            }
        }
        "list" | "ls" | "ds" => {
            let local_only = rest.split_whitespace().any(|t| t == "--local" || t == "local");
            match list_members(cfg, local_only).await {
                Ok(members) if members.is_empty() => {
                    if vi {
                        "Chưa có thành viên nào.".into()
                    } else {
                        "No crew members found.".into()
                    }
                }
                Ok(members) => {
                    let mut lines = Vec::with_capacity(members.len());
                    for m in members {
                        let dot = if m.running { "●" } else { "○" };
                        let label = if !m.reference.is_empty() {
                            &m.reference
                        } else {
                            &m.name
                        };
                        let node = if m.machine.is_empty() {
                            String::new()
                        } else {
                            format!(" @{}", m.machine)
                        };
                        let dir = if m.workdir.is_empty() {
                            String::new()
                        } else {
                            format!(" · `{}`", m.workdir)
                        };
                        lines.push(format!("{dot} `{label}` ({}, {}){node}{dir}", m.cli, m.state));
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
                    "Cách dùng: `/crew start <cli> [--name N] [--workdir W] [--worktree B] [--machine M]`".into()
                } else {
                    "Usage: `/crew start <cli> [--name N] [--workdir W] [--worktree B] [--machine M]`".into()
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
            match start_member(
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
                Ok(_) => {
                    if vi {
                        format!("Đã khởi chạy `{cli}`.")
                    } else {
                        format!("Started `{cli}`.")
                    }
                }
                Err(e) => format!("Error: {e}"),
            }
        }
        "stop" | "dung" | "dừng" => {
            let all = rest == "all" || rest == "--all";
            if !all && rest.is_empty() {
                return if vi {
                    "Cách dùng: `/crew stop <id|all>`".into()
                } else {
                    "Usage: `/crew stop <id|all>`".into()
                };
            }
            match stop_member(cfg, rest, all).await {
                Ok(out) if !out.trim().is_empty() => out.trim().to_string(),
                Ok(_) => {
                    if vi {
                        "Đã dừng thành viên.".into()
                    } else {
                        "Stopped.".into()
                    }
                }
                Err(e) => format!("Error: {e}"),
            }
        }
        "resume" => {
            if rest.is_empty() {
                return if vi {
                    "Cách dùng: `/crew resume <id>`".into()
                } else {
                    "Usage: `/crew resume <id>`".into()
                };
            }
            match resume_member(cfg, rest).await {
                Ok(out) if !out.trim().is_empty() => out.trim().to_string(),
                Ok(_) => {
                    if vi {
                        format!("Đã tiếp tục `{rest}`.")
                    } else {
                        format!("Resumed `{rest}`.")
                    }
                }
                Err(e) => format!("Error: {e}"),
            }
        }
        "screen" => {
            let mut parts = rest.split_whitespace();
            let Some(target) = parts.next() else {
                return if vi {
                    "Cách dùng: `/crew screen <id> [số_dòng]`".into()
                } else {
                    "Usage: `/crew screen <id> [lines]`".into()
                };
            };
            let lines = parts
                .next()
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(60);
            match read_screen(cfg, target, lines).await {
                Ok(text) => format!("```\n{}\n```", text.trim_end()),
                Err(e) => format!("Error: {e}"),
            }
        }
        "send" | "gui" | "gửi" => {
            let Some((target, msg)) = rest.split_once(char::is_whitespace) else {
                return if vi {
                    "Cách dùng: `/crew send <id> <tin_nhắn>`".into()
                } else {
                    "Usage: `/crew send <id> <message>`".into()
                };
            };
            match send_message(cfg, target, msg.trim()).await {
                Ok(out) if !out.trim().is_empty() => out.trim().to_string(),
                Ok(_) => {
                    if vi {
                        format!("Đã gửi tin nhắn tới `{target}`.")
                    } else {
                        format!("Sent message to `{target}`.")
                    }
                }
                Err(e) => format!("Error: {e}"),
            }
        }
        "type" | "go" | "gõ" => {
            let Some((target, text)) = rest.split_once(char::is_whitespace) else {
                return if vi {
                    "Cách dùng: `/crew type <id> <lệnh>`".into()
                } else {
                    "Usage: `/crew type <id> <text>`".into()
                };
            };
            match type_text(cfg, target, text.trim(), true).await {
                Ok(out) if !out.trim().is_empty() => out.trim().to_string(),
                Ok(_) => {
                    if vi {
                        format!("Đã gõ lệnh vào `{target}`.")
                    } else {
                        format!("Typed into `{target}`.")
                    }
                }
                Err(e) => format!("Error: {e}"),
            }
        }
        "mesh" | "nodes" | "node" | "machines" | "machine" | "may" | "máy" => {
            let toks = split_tokens(rest);
            match toks.first().map(|s| s.to_ascii_lowercase()).as_deref() {
                None | Some("list") | Some("ls") => match list_nodes(cfg).await {
                    Ok(list) if list.is_empty() => {
                        if vi {
                            "Chưa có node SSH nào.".into()
                        } else {
                            "No remote SSH nodes configured.".into()
                        }
                    }
                    Ok(list) => list
                        .iter()
                        .map(|n| {
                            let host = if n.host.is_empty() {
                                String::new()
                            } else {
                                format!(" ({})", n.host)
                            };
                            let state = if n.state.is_empty() {
                                String::new()
                            } else {
                                format!(" — {}", n.state)
                            };
                            format!("- `{}`{host}{state}", n.name)
                        })
                        .collect::<Vec<_>>()
                        .join("  \n"),
                    Err(e) => format!("Error: {e}"),
                },
                Some("add") if toks.len() >= 2 => match add_node(cfg, &toks[1..]).await {
                    Ok(out) if !out.trim().is_empty() => out.trim().to_string(),
                    Ok(_) => {
                        if vi {
                            format!("Đã thêm node `{}`.", toks[1..].join(" "))
                        } else {
                            format!("Added node `{}`.", toks[1..].join(" "))
                        }
                    }
                    Err(e) => format!("Error: {e}"),
                },
                Some("connect") if toks.len() >= 2 => match connect_node(cfg, &toks[1..]).await {
                    Ok(out) if !out.trim().is_empty() => out.trim().to_string(),
                    Ok(_) => {
                        if vi {
                            format!("Đã kết nối `{}`.", toks[1..].join(" "))
                        } else {
                            format!("Connected `{}`.", toks[1..].join(" "))
                        }
                    }
                    Err(e) => format!("Error: {e}"),
                },
                _ => {
                    if vi {
                        "Cách dùng: `/crew mesh [list|add <ssh_args...>|connect <ssh_args...>]`".into()
                    } else {
                        "Usage: `/crew mesh [list|add <ssh_args...>|connect <ssh_args...>]`".into()
                    }
                }
            }
        }
        "run" | "chay" | "chạy" => {
            if vi {
                "Cách dùng: `/crew run <việc cần giao cho PUNI Crew>`".into()
            } else {
                "Usage: `/crew run <task for PUNI Crew>`".into()
            }
        }
        "squad" => {
            if vi {
                "Cách dùng: `/crew squad <build-review|parallel-worktree|arena> <việc>`".into()
            } else {
                "Usage: `/crew squad <build-review|parallel-worktree|arena> <task>`".into()
            }
        }
        "arena" => {
            if vi {
                "Cách dùng: `/crew arena <việc>`".into()
            } else {
                "Usage: `/crew arena <task>`".into()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn who_does_not_use_crew_has_no_program_started() {
        let sec = Duration::from_secs;
        assert!(!worth(None, None, || false), "never used");
        assert!(worth(None, None, || true), "members of an earlier day may still run");
        assert!(!worth(Some(false), None, || true), "asked once, nobody runs");
        assert!(worth(Some(true), None, || true) && worth(Some(false), Some(sec(5)), || false));
        assert!(!worth(Some(false), Some(sec(120)), || true));
    }
}
