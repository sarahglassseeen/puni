//! Installed coding CLIs: Claude Code, Codex, Gemini CLI, Qwen Code,
//! OpenCode, GitHub Copilot CLI, Cursor CLI and aizen. Each one keeps its own
//! sign-in (a Claude subscription, a ChatGPT plan, a Google account …), so
//! handing it a task uses that sign-in through the vendor's own client.
//!
//! - [`detect`]: which CLIs are installed and whether they are signed in
//!   (read from their files or their own status command; no secret leaves them).
//! - [`open_terminal`]: a console window running a CLI's sign-in or install command.
//! - [`run_task`]: the `coding_agent` tool, a headless run streaming the CLI's
//!   JSON events (`claude -p --output-format stream-json`, `codex exec --json` …).

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::state::{AppState, WorkspaceScope};

#[derive(Debug, Clone, Copy)]
pub struct CliAgent {
    pub id: &'static str,
    pub label: &'static str,
    /// Executable names, tried in order.
    pub exe: &'static [&'static str],
    /// `npm install -g` package, when it installs that way.
    pub npm: Option<&'static str>,
    /// Command a user runs to sign in.
    pub login: &'static str,
    pub homepage: &'static str,
    /// Arguments that start it as an Agent Client Protocol server; empty when
    /// PUNI drives its headless JSON mode instead.
    pub acp: &'static [&'static str],
}

pub const AGENTS: &[CliAgent] = &[
    CliAgent { id: "claude", label: "Claude Code", exe: &["claude"], npm: Some("@anthropic-ai/claude-code"), login: "claude auth login", homepage: "https://docs.claude.com/en/docs/claude-code", acp: &[] },
    CliAgent { id: "codex", label: "Codex CLI", exe: &["codex"], npm: Some("@openai/codex"), login: "codex login", homepage: "https://github.com/openai/codex", acp: &[] },
    CliAgent { id: "gemini", label: "Gemini CLI", exe: &["gemini"], npm: Some("@google/gemini-cli"), login: "gemini", homepage: "https://github.com/google-gemini/gemini-cli", acp: &[] },
    CliAgent { id: "qwen", label: "Qwen Code", exe: &["qwen"], npm: Some("@qwen-code/qwen-code"), login: "qwen", homepage: "https://github.com/QwenLM/qwen-code", acp: &[] },
    CliAgent { id: "opencode", label: "OpenCode", exe: &["opencode"], npm: Some("opencode-ai"), login: "opencode auth login", homepage: "https://opencode.ai", acp: &[] },
    CliAgent { id: "copilot", label: "GitHub Copilot CLI", exe: &["copilot"], npm: Some("@github/copilot"), login: "copilot", homepage: "https://github.com/github/copilot-cli", acp: &[] },
    CliAgent { id: "cursor", label: "Cursor CLI", exe: &["cursor-agent"], npm: None, login: "cursor-agent login", homepage: "https://cursor.com/cli", acp: &[] },
    CliAgent { id: "aizen", label: "Aizen", exe: &["aizen"], npm: None, login: "aizen account login", homepage: "https://github.com/talmetis-labs/aizen", acp: &[] },
    // Reached over ACP, the route their terms allow for other front ends.
    CliAgent { id: "antigravity", label: "Antigravity CLI", exe: &["agy", "antigravity"], npm: None, login: "agy", homepage: "https://antigravity.google/docs/cli", acp: &["acp"] },
    CliAgent { id: "kiro", label: "Kiro CLI", exe: &["kiro-cli"], npm: None, login: "kiro-cli login", homepage: "https://kiro.dev/cli", acp: &["acp"] },
    CliAgent { id: "kimi", label: "Kimi Code", exe: &["kimi", "kimi-code"], npm: None, login: "kimi", homepage: "https://www.kimi.com/code", acp: &["acp"] },
    CliAgent { id: "droid", label: "Factory Droid", exe: &["droid"], npm: None, login: "droid", homepage: "https://docs.factory.ai", acp: &["exec", "--output-format", "acp-daemon"] },
];

pub fn find_agent(id: &str) -> Option<&'static CliAgent> {
    let id = id.trim().to_ascii_lowercase();
    AGENTS.iter().find(|a| a.id == id || a.label.eq_ignore_ascii_case(&id) || (id == "claude-code" && a.id == "claude") || (id == "cursor-agent" && a.id == "cursor"))
}

/// Full path of an executable on PATH (`.exe` before `.cmd`/`.bat` shims).
pub fn which(name: &str) -> Option<PathBuf> {
    let wanted = name.to_lowercase();
    let index = programs();
    // An alias of the Store that leads nowhere is a file only by name.
    index.get(&wanted)?.iter().find(|p| p.is_file()).cloned()
}

type Programs = std::sync::Arc<std::collections::HashMap<String, Vec<PathBuf>>>;
static PROGRAMS: Mutex<Option<(Instant, Programs)>> = Mutex::new(None);

/// Every program on the PATH by its name without extension, in the order
/// Windows would find them. Asking for each name in each folder takes hundreds
/// of looks at the disk; listing the folders once takes one each.
fn programs() -> Programs {
    let mut cached = PROGRAMS.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((_, index)) = cached.as_ref().filter(|(at, _)| at.elapsed() < Duration::from_secs(20)) {
        return index.clone();
    }
    // With what was installed since PUNI started.
    let path = crate::tools::shell_env::current_path();
    let mut exts: Vec<String> = [".exe", ".cmd", ".bat", ".com"].map(String::from).to_vec();
    for e in std::env::var("PATHEXT").unwrap_or_default().split(';') {
        let e = e.trim().to_ascii_lowercase();
        if !e.is_empty() && !exts.contains(&e) && e != ".ps1" {
            exts.push(e);
        }
    }
    // (A `.` means another folder for everybody who starts what is found there.)
    let mut dirs: Vec<PathBuf> = std::env::split_paths(&path).filter(|d| d.is_absolute()).collect();
    // Installers that do not always reach PATH for GUI apps.
    if let Some(home) = dirs::home_dir() {
        dirs.push(home.join(".local").join("bin"));
        dirs.push(home.join("AppData").join("Roaming").join("npm"));
    }
    if let Some(local) = dirs::data_local_dir() {
        dirs.push(local.join("Programs").join("OpenAI").join("Codex").join("bin"));
        dirs.push(local.join("Aizen"));
    }
    let mut index: std::collections::HashMap<String, Vec<PathBuf>> = Default::default();
    for dir in dirs {
        let mut here: Vec<(usize, String, PathBuf)> = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().to_lowercase();
                if !cfg!(windows) {
                    return Some((0, name, e.path()));
                }
                let rank = exts.iter().position(|x| name.ends_with(x.as_str()))?;
                Some((rank, name[..name.len() - exts[rank].len()].to_string(), e.path()))
            })
            .collect();
        here.sort_by_key(|(rank, _, _)| *rank);
        for (_, name, path) in here {
            index.entry(name).or_default().push(path);
        }
    }
    let index = Programs::new(index);
    *cached = Some((Instant::now(), index.clone()));
    index
}

/// Looks up once, in the background, what the first turn would wait for.
pub fn warm_up() {
    std::thread::spawn(|| {
        let _ = (programs(), crate::coding::lsp::any_installed(), detect_cached());
    });
}

fn is_exe(p: &Path) -> bool {
    p.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe"))
}

pub(crate) fn is_batch(p: &Path) -> bool {
    p.extension().is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
}

/// The first program of this name on the PATH that is no batch file.
pub(crate) fn exe_on_path(name: &str) -> Option<PathBuf> {
    let index = programs();
    index.get(name)?.iter().find(|p| is_exe(p) && p.is_file()).cloned()
}

/// A command for a program [`which`] has found, fit for a folder somebody else
/// has filled. What npm and pnpm put on the PATH is a batch file that starts
/// `node` with a script, and cmd.exe looks for `node` in the folder it stands in
/// before the PATH: a `node.cmd` in an opened repository ran, unasked. So what
/// such a shim stands for is started itself.
///
/// Another batch file runs as it is, but looks there for nothing. All it starts
/// inherits that, and does not find a `gradlew` typed without `.\` any more: too
/// much for every program, for these few the lesser evil.
///
/// `project`: the folder that is not trusted.
pub(crate) fn command(exe: &Path, project: &Path) -> std::process::Command {
    if !is_batch(exe) {
        return std::process::Command::new(exe);
    }
    let real = Shim::read(exe).and_then(|s| Some((s.program.clone().or_else(|| node_for(exe, project))?, s)));
    let Some((program, shim)) = real else {
        let mut cmd = std::process::Command::new(exe);
        not_from_here(&mut cmd);
        return cmd;
    };
    let mut cmd = std::process::Command::new(program);
    cmd.args(shim.args);
    if let Some(more) = shim.node_path {
        let had = std::env::var("NODE_PATH").unwrap_or_default();
        cmd.env("NODE_PATH", if had.is_empty() { more } else { format!("{more};{had}") });
    }
    cmd
}

/// Has cmd.exe, and Node from version 22 on, look for programs on the PATH only,
/// not first in the folder they stand in, nor there because of a `.` on the PATH.
pub(crate) fn not_from_here(cmd: &mut std::process::Command) {
    cmd.env("NoDefaultCurrentDirectoryInExePath", "1");
    let path = std::env::var_os("PATH").unwrap_or_default();
    if let Ok(path) = std::env::join_paths(std::env::split_paths(&path).filter(|d| d.is_absolute())) {
        cmd.env("PATH", path);
    }
}

/// [`crate::proc::start`] for such a command. A warden judges the first process
/// by the words of the call alone, and by its name only what that one starts: it
/// hears of the shim as if it had run, or a rule against `gemini` would not see
/// it any more.
pub(crate) fn start(exe: &Path, cmd: &mut tokio::process::Command, warden: Option<std::sync::Arc<dyn crate::proc::Warden>>) -> std::io::Result<(tokio::process::Child, Option<crate::proc::Job>)> {
    let skipped = is_batch(exe) && !is_batch(Path::new(cmd.as_std().get_program()));
    if let Some(w) = warden.as_ref().filter(|_| skipped) {
        // (By the number of the process that starts the real one.)
        let shim = crate::proc::Born { pid: std::process::id(), program: "cmd.exe".into(), line: format!("cmd.exe /d /c \"{}\"", exe.display()), ..Default::default() };
        w.born(&shim, true);
    }
    crate::proc::start(cmd, warden)
}

/// What a shim of npm, pnpm or Yarn starts.
#[derive(Debug, PartialEq)]
struct Shim {
    /// `None`: Node, see [`node_for`].
    program: Option<PathBuf>,
    /// Flags for Node, and the script.
    args: Vec<String>,
    /// pnpm: where its packages find others.
    node_path: Option<String>,
}

impl Shim {
    /// `None` when there is anything in it that is not known here.
    fn read(file: &Path) -> Option<Self> {
        const TITLE: &str = "endlocal & goto #_undefined_# 2>nul || title %comspec% & ";
        const NO_JS: &str = "set pathext=%pathext:;.js;=;%";
        if std::fs::metadata(file).ok()?.len() > 64 * 1024 {
            return None;
        }
        let text = std::fs::read_to_string(file).ok()?;
        let dir = file.parent()?.to_str()?.trim_end_matches('\\');
        let (mut start, mut node_path) = (None, None);
        for line in text.lines() {
            let line = line.trim().trim_start_matches('@');
            let low = line.to_ascii_lowercase();
            match low.as_str() {
                "" | ")" | ") else (" | "echo off" | "setlocal" | "endlocal" | "goto start" | ":start" | "call :find_dp0" | ":find_dp0" | "set dp0=%~dp0" | "exit /b" | "exit /b %errorlevel%" | NO_JS => {}
                r#"if exist "%dp0%\node.exe" ("# | r#"if exist "%~dp0\node.exe" ("# | r#"set "_prog=%dp0%\node.exe""# | r#"set "_prog=node""# | "if not defined node_path (" => {}
                l if l.starts_with(r#"set "node_path="#) => {
                    // (The other branch puts the same in front of what is set.)
                    let value = line.split_once('=')?.1.trim_end_matches('"');
                    if !value.contains('%') {
                        node_path = Some(value.to_string());
                    }
                }
                // One line for each branch; the last one says it for both.
                l if l.ends_with("%*") => {
                    let rest = l.strip_prefix(TITLE).unwrap_or(l);
                    let rest = rest.strip_prefix(NO_JS).and_then(|r| r.strip_prefix(" & ")).unwrap_or(rest);
                    start = Some(&line[line.len() - rest.len()..line.len() - 2]);
                }
                _ => return None,
            }
        }
        let place = |w: String| match w.strip_prefix("%~dp0").or_else(|| w.strip_prefix("%dp0%")) {
            _ if w == "%_prog%" => Some("node".to_string()),
            Some(below) if !below.contains('%') => Some(format!("{dir}\\{}", below.trim_start_matches('\\'))),
            None if !w.contains('%') => Some(w.clone()),
            _ => None,
        };
        let mut said = words(start?)?.into_iter().map(place).collect::<Option<Vec<String>>>()?.into_iter();
        let first = said.next()?;
        let args: Vec<String> = said.collect();
        let is_node = first == "node" || Path::new(&first) == Path::new(dir).join("node.exe");
        let program = (!is_node).then(|| PathBuf::from(first));
        let files: Vec<&Path> = args.iter().map(Path::new).chain(program.as_deref()).filter(|p| p.is_absolute()).collect();
        let whole = files.iter().all(|p| p.is_file()) && program.as_deref().map_or(!files.is_empty(), |p| p.is_absolute() && is_exe(p));
        whole.then_some(Self { program, args, node_path })
    }
}

/// The words of a line for cmd.exe; `None` when it does more than start one
/// program.
fn words(line: &str) -> Option<Vec<String>> {
    let (mut out, mut word, mut quoted) = (Vec::new(), None::<String>, false);
    for c in line.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                word.get_or_insert_default();
            }
            ' ' | '\t' if !quoted => out.extend(word.take()),
            '&' | '|' | '<' | '>' | '^' | '(' | ')' if !quoted => return None,
            c => word.get_or_insert_default().push(c),
        }
    }
    out.extend(word);
    (!quoted).then_some(out)
}

/// The Node a shim takes: the one beside it, else the first on the PATH.
fn node_for(shim: &Path, project: &Path) -> Option<PathBuf> {
    let beside = shim.with_file_name("node.exe");
    if beside.is_file() {
        return Some(beside);
    }
    pick_node(programs().get("node")?, shim, project)
}

/// Not one in the project, though the PATH leads there; but a home folder or a
/// drive somebody works in holds all his programs.
fn pick_node(found: &[PathBuf], shim: &Path, project: &Path) -> Option<PathBuf> {
    use crate::workspaces::path_is_within;
    let strange = |p: &Path| path_is_within(project, p) && !path_is_within(project, shim) && project.parent().is_some();
    // (A `node.cmd` of a version manager is for cmd.exe again.)
    found.iter().find(|p| p.is_file() && !strange(p)).filter(|p| is_exe(p)).cloned()
}

pub fn executable(agent: &CliAgent) -> Option<PathBuf> {
    agent.exe.iter().find_map(|e| which(e))
}

#[derive(Debug, Clone, Default)]
pub struct CliStatus {
    pub id: &'static str,
    pub label: &'static str,
    pub path: Option<PathBuf>,
    pub version: String,
    /// `Some(true)` signed in, `Some(false)` not, `None` unknown.
    pub signed_in: Option<bool>,
    /// How it is signed in ("Claude Max", "ChatGPT", "API key" …), no secrets.
    pub account: String,
}

fn read_json(path: &Path) -> Option<Value> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(raw.trim_start_matches('\u{feff}')).ok()
}

/// The payload of a JWT, unverified (only to show an email).
pub fn jwt_claims(token: &str) -> Option<Value> {
    use base64::Engine;
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn env_set(k: &str) -> bool {
    std::env::var(k).map(|v| !v.trim().is_empty()).unwrap_or(false)
}

/// Runs a short command and returns its stdout, or `None` after `secs`.
fn quick_output(exe: &Path, args: &[&str], secs: u64) -> Option<String> {
    // (In the folder PUNI was started from, whichever that is.)
    let mut cmd = command(exe, Path::new(""));
    crate::proc::hide_std(&mut cmd).args(args).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().ok()?;
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                return None;
            }
        }
    }
    let out = child.wait_with_output().ok()?;
    let mut s = String::from_utf8_lossy(&out.stdout).to_string();
    if s.trim().is_empty() {
        s = String::from_utf8_lossy(&out.stderr).to_string();
    }
    Some(s)
}

fn sign_in_state(agent: &CliAgent, exe: &Path) -> (Option<bool>, String) {
    let home = dirs::home_dir().unwrap_or_default();
    match agent.id {
        "claude" => {
            if let Some(v) = quick_output(exe, &["auth", "status", "--json"], 20).and_then(|s| serde_json::from_str::<Value>(s.trim()).ok()) {
                let on = v.get("loggedIn").and_then(Value::as_bool).unwrap_or(false);
                let method = v.get("authMethod").and_then(Value::as_str).unwrap_or("");
                let sub = v.get("subscriptionType").and_then(Value::as_str).unwrap_or("");
                let email = v.get("email").and_then(Value::as_str).unwrap_or("");
                let mut acct = match (method, sub) {
                    (_, s) if !s.is_empty() => format!("Claude {s}"),
                    ("claude.ai" | "oauth", _) => "Claude account".to_string(),
                    ("api_key" | "apiKey", _) => "API key".to_string(),
                    (m, _) => m.to_string(),
                };
                if !email.is_empty() {
                    acct = format!("{acct} ({email})");
                }
                if !on && env_set("ANTHROPIC_API_KEY") {
                    return (Some(true), "ANTHROPIC_API_KEY".into());
                }
                return (Some(on), if on { acct } else { String::new() });
            }
            let creds = read_json(&home.join(".claude").join(".credentials.json"));
            let oauth = creds.as_ref().and_then(|c| c.get("claudeAiOauth"));
            match oauth {
                Some(o) => (Some(true), o.get("subscriptionType").and_then(Value::as_str).map(|s| format!("Claude {s}")).unwrap_or_else(|| "Claude account".into())),
                None if env_set("ANTHROPIC_API_KEY") => (Some(true), "ANTHROPIC_API_KEY".into()),
                None => (None, String::new()),
            }
        }
        "codex" => {
            let auth = read_json(&home.join(".codex").join("auth.json"));
            let Some(a) = auth else {
                return if env_set("OPENAI_API_KEY") { (Some(true), "OPENAI_API_KEY".into()) } else { (Some(false), String::new()) };
            };
            // `auth_mode` says which credential Codex uses when both are stored.
            let mode = a.get("auth_mode").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
            let has_key = a.get("OPENAI_API_KEY").and_then(Value::as_str).is_some_and(|k| !k.is_empty());
            if matches!(mode.as_str(), "apikey" | "api_key") && has_key {
                return (Some(true), "API key".into());
            }
            let id_token = a.pointer("/tokens/id_token").and_then(Value::as_str).unwrap_or("");
            if !id_token.is_empty() {
                let claims = jwt_claims(id_token).unwrap_or_default();
                let email = claims.get("email").and_then(Value::as_str).unwrap_or("");
                let plan = claims.pointer("/https:~1~1api.openai.com~1auth/chatgpt_plan_type").and_then(Value::as_str).unwrap_or("");
                let mut acct = if plan.is_empty() { "ChatGPT".to_string() } else { format!("ChatGPT {plan}") };
                if !email.is_empty() {
                    acct = format!("{acct} ({email})");
                }
                return (Some(true), acct);
            }
            if has_key {
                return (Some(true), "API key".into());
            }
            (Some(false), String::new())
        }
        "gemini" => {
            let dir = home.join(".gemini");
            if dir.join("oauth_creds.json").is_file() {
                let email = read_json(&dir.join("google_accounts.json")).and_then(|v| v.get("active").and_then(Value::as_str).map(str::to_string)).unwrap_or_default();
                return (Some(true), if email.is_empty() { "Google account".into() } else { format!("Google account ({email})") });
            }
            if env_set("GEMINI_API_KEY") || env_set("GOOGLE_API_KEY") {
                return (Some(true), "API key".into());
            }
            (Some(false), String::new())
        }
        "qwen" => {
            let creds = read_json(&home.join(".qwen").join("oauth_creds.json"));
            match creds.and_then(|c| c.get("expiry_date").and_then(Value::as_i64)) {
                Some(_) => (Some(true), "Qwen account".into()),
                None if env_set("OPENAI_API_KEY") || env_set("DASHSCOPE_API_KEY") => (Some(true), "API key".into()),
                None => (Some(false), String::new()),
            }
        }
        "opencode" => {
            let path = dirs::home_dir().unwrap_or_default().join(".local").join("share").join("opencode").join("auth.json");
            match read_json(&path).and_then(|v| v.as_object().map(|m| m.keys().cloned().collect::<Vec<_>>())) {
                Some(keys) if !keys.is_empty() => (Some(true), keys.join(", ")),
                _ => (None, "free models or provider keys".into()),
            }
        }
        "copilot" => {
            let cfg = read_json(&home.join(".copilot").join("config.json"));
            let user = cfg.as_ref().and_then(|c| c.pointer("/last_logged_in_user/login").or_else(|| c.pointer("/logged_in_users/0/login"))).and_then(Value::as_str);
            match user {
                Some(u) => (Some(true), format!("GitHub ({u})")),
                None if env_set("GH_TOKEN") || env_set("GITHUB_TOKEN") => (Some(true), "GitHub token".into()),
                None => (None, String::new()),
            }
        }
        "aizen" => {
            let dir = home.join(".aizen");
            let session = read_json(&dir.join("session.json"));
            if let Some(email) = session.as_ref().and_then(|s| s.get("email").and_then(Value::as_str)).filter(|e| !e.is_empty()) {
                return (Some(true), format!("Aizen account ({email})"));
            }
            let cfg = read_json(&dir.join("cli-config.json"));
            match cfg.as_ref().and_then(|c| c.get("api_key").and_then(Value::as_str)).filter(|k| !k.is_empty()) {
                Some(_) => (Some(true), cfg.as_ref().and_then(|c| c.get("base_url").and_then(Value::as_str)).map(|b| format!("endpoint {b}")).unwrap_or_else(|| "API key".into())),
                None => (Some(false), String::new()),
            }
        }
        _ => (None, String::new()),
    }
}

/// Installed coding CLIs with version and sign-in state. Blocking (runs
/// `--version` and a status command); call it off the UI thread.
pub fn detect() -> Vec<CliStatus> {
    let handles: Vec<_> = AGENTS
        .iter()
        .map(|a| {
            std::thread::spawn(move || {
                let path = executable(a);
                let mut st = CliStatus { id: a.id, label: a.label, path: path.clone(), ..Default::default() };
                if let Some(exe) = &path {
                    st.version = quick_output(exe, &["--version"], 15).map(|s| s.lines().next().unwrap_or("").trim().to_string()).unwrap_or_default();
                    let (on, acct) = sign_in_state(a, exe);
                    st.signed_in = on;
                    st.account = acct;
                }
                st
            })
        })
        .collect();
    handles.into_iter().filter_map(|h| h.join().ok()).collect()
}

static CACHE: Mutex<Option<(Instant, Vec<CliStatus>)>> = Mutex::new(None);

/// [`detect`] with a one-minute cache.
pub fn detect_cached() -> Vec<CliStatus> {
    if let Some((at, v)) = CACHE.lock().unwrap().as_ref() {
        if at.elapsed() < Duration::from_secs(60) {
            return v.clone();
        }
    }
    let v = detect();
    *CACHE.lock().unwrap() = Some((Instant::now(), v.clone()));
    v
}

pub fn forget_cache() {
    *CACHE.lock().unwrap() = None;
    *PROGRAMS.lock().unwrap_or_else(|p| p.into_inner()) = None;
}

/// Installed CLIs only (cached; runs the probes when the cache is old).
pub fn installed() -> Vec<CliStatus> {
    detect_cached().into_iter().filter(|s| s.path.is_some()).collect()
}

/// Installed CLIs without waiting: the cached probe results when there are
/// any, else a PATH lookup only (and the full probe starts in the background).
pub fn installed_fast() -> Vec<CliStatus> {
    if let Some((_, v)) = CACHE.lock().unwrap().as_ref() {
        return v.iter().filter(|s| s.path.is_some()).cloned().collect();
    }
    static ASKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !ASKED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        std::thread::spawn(|| {
            let _ = detect_cached();
            ASKED.store(false, std::sync::atomic::Ordering::Relaxed);
        });
    }
    AGENTS
        .iter()
        .filter_map(|a| executable(a).map(|p| CliStatus { id: a.id, label: a.label, path: Some(p), ..Default::default() }))
        .collect()
}

/// Opens a console window that runs `command` in `cwd` and stays open.
pub fn open_terminal(command: &str, cwd: Option<&Path>) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
        let mut c = std::process::Command::new("cmd.exe");
        c.args(["/K", command]).creation_flags(CREATE_NEW_CONSOLE);
        if let Some(d) = cwd {
            c.current_dir(d);
        }
        c.spawn().map(|_| ()).map_err(|e| e.to_string())
    }
    #[cfg(not(windows))]
    {
        let _ = (command, cwd);
        Err("Opening a terminal is only supported on Windows.".into())
    }
}

/// The sign-in command of a CLI, in a new console.
pub fn open_login(id: &str) -> Result<(), String> {
    let a = find_agent(id).ok_or_else(|| format!("unknown coding CLI '{id}'"))?;
    forget_cache();
    open_terminal(a.login, None)
}

/// Installs a CLI with npm in a new console.
pub fn open_install(id: &str) -> Result<(), String> {
    let a = find_agent(id).ok_or_else(|| format!("unknown coding CLI '{id}'"))?;
    let pkg = a.npm.ok_or_else(|| format!("{} is not installed through npm; see {}", a.label, a.homepage))?;
    forget_cache();
    open_terminal(&format!("npm install -g {pkg}"), None)
}

// ---------------------------------------------------------------------------
// Headless runs

pub fn tool_definition(installed: &[CliStatus]) -> Value {
    // Not whose account it is: that is nobody's business at the model's provider.
    let names: Vec<String> = installed.iter().map(|s| format!("{} ({})", s.id, s.label)).collect();
    json!({ "type": "function", "function": {
        "name": "coding_agent",
        "description": format!(
            "Hand a self-contained coding task to an installed coding CLI agent, which works in the working directory with its own tools and its own sign-in (for example a Claude or ChatGPT subscription), then returns its final report. Use it when the user asks for that CLI, or for large multi-file coding work. Give a complete brief: goal, files, constraints, how to verify. It can edit files and run commands. Installed: {}.",
            if names.is_empty() { "none".to_string() } else { names.join("; ") }
        ),
        "parameters": {
            "type": "object",
            "properties": {
                "agent": { "type": "string", "enum": installed.iter().map(|s| s.id).collect::<Vec<_>>(), "description": "Which CLI runs the task." },
                "task": { "type": "string", "minLength": 1, "description": "The full brief." },
                "resume": { "type": "boolean", "description": "Continue this chat's previous session with the same CLI instead of starting fresh." },
                "model": { "type": "string", "description": "Optional model name understood by that CLI." },
                "read_only": { "type": "boolean", "description": "Ask the CLI to only read and plan, not edit (where supported)." }
            },
            "required": ["agent", "task"]
        }
    }})
}

/// What a headless run returned.
#[derive(Debug, Default, Clone)]
pub struct RunOutcome {
    pub text: String,
    pub session_id: String,
    pub is_error: bool,
    /// Tools the CLI used, in order, e.g. "Edit src/a.rs".
    pub steps: Vec<String>,
    pub cost_usd: Option<f64>,
    /// It was to go on with a session and could not: it knew nothing of it.
    pub anew: bool,
    /// What is to be said of programs it had left running (or nothing).
    pub left: String,
}

/// Collects a CLI's JSON lines (Claude/aizen/Cursor stream-json, Codex
/// `exec --json`, Gemini/Qwen stream-json, OpenCode `--format json`) and its
/// plain output.
#[derive(Debug, Default)]
pub struct EventParser {
    pub out: RunOutcome,
    /// Text of the assistant message being built (deltas).
    current: String,
    /// Final answer candidates, last wins.
    answers: Vec<String>,
    /// Codex: which of them are errors, and those it got over (a connection that
    /// broke off and came back).
    errors: Vec<usize>,
    got_over: Vec<String>,
    result_text: Option<String>,
    plain: Vec<String>,
    /// Aizen: the name the conversation was saved by.
    saved: String,
}

fn short_args(v: &Value) -> String {
    for k in ["command", "file_path", "path", "pattern", "url", "query", "description", "filePath", "absolute_path"] {
        if let Some(s) = v.get(k) {
            let s = match s {
                Value::String(s) => s.clone(),
                Value::Array(a) => a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" "),
                _ => continue,
            };
            return s.chars().take(100).collect();
        }
    }
    String::new()
}

impl EventParser {
    /// Feeds one stdout line; returns a progress line to show, if any.
    pub fn feed(&mut self, line: &str) -> Option<String> {
        let line = line.trim_end();
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            if !line.trim().is_empty() {
                self.plain.push(line.to_string());
            }
            return None;
        };
        let ty = v.get("type").and_then(Value::as_str).unwrap_or("");
        let step = |s: &mut Self, name: &str, arg: String| {
            let line = if arg.is_empty() { name.to_string() } else { format!("{name} {arg}") };
            s.out.steps.push(line.clone());
            Some(line)
        };
        match ty {
            // Claude Code / aizen / Cursor
            "system" => {
                if let Some(id) = v.get("session_id").and_then(Value::as_str) {
                    self.out.session_id = id.to_string();
                }
                if v.get("subtype").and_then(Value::as_str) == Some("session_saved") {
                    self.saved = v.get("slug").and_then(Value::as_str).unwrap_or("").to_string();
                }
                None
            }
            "assistant" => {
                let mut prog = None;
                let mut text = String::new();
                for p in v.pointer("/message/content").and_then(Value::as_array).into_iter().flatten() {
                    match p.get("type").and_then(Value::as_str) {
                        Some("text") => text.push_str(p.get("text").and_then(Value::as_str).unwrap_or("")),
                        Some("tool_use") => {
                            let name = p.get("name").and_then(Value::as_str).unwrap_or("tool");
                            prog = step(self, name, short_args(p.get("input").unwrap_or(&Value::Null)));
                        }
                        _ => {}
                    }
                }
                if !text.trim().is_empty() {
                    self.answers.push(text);
                }
                prog
            }
            "result" => {
                if let Some(r) = v.get("result").and_then(Value::as_str) {
                    self.result_text = Some(r.to_string());
                }
                if let Some(id) = v.get("session_id").and_then(Value::as_str) {
                    self.out.session_id = id.to_string();
                }
                if v.get("is_error").and_then(Value::as_bool) == Some(true) || v.get("status").and_then(Value::as_str).is_some_and(|s| s == "error") {
                    self.out.is_error = true;
                }
                self.out.cost_usd = v.get("total_cost_usd").and_then(Value::as_f64).or(self.out.cost_usd);
                None
            }
            // Codex exec --json
            "thread.started" => {
                if let Some(id) = v.get("thread_id").and_then(Value::as_str) {
                    self.out.session_id = id.to_string();
                }
                None
            }
            "item.started" | "item.completed" => {
                let item = v.get("item").cloned().unwrap_or_default();
                let kind = item.get("type").or_else(|| item.get("item_type")).and_then(Value::as_str).unwrap_or("");
                let done = ty == "item.completed";
                match kind {
                    "agent_message" | "assistant_message" if done => {
                        if let Some(t) = item.get("text").and_then(Value::as_str) {
                            self.answers.push(t.to_string());
                        }
                        None
                    }
                    "command_execution" if !done => step(self, "Run", item.get("command").and_then(Value::as_str).unwrap_or("").chars().take(100).collect()),
                    "file_change" if done => {
                        let paths: Vec<&str> = item.get("changes").and_then(Value::as_array).into_iter().flatten().filter_map(|c| c.get("path").and_then(Value::as_str)).collect();
                        step(self, "Edit", paths.join(", "))
                    }
                    "mcp_tool_call" if !done => step(self, item.get("tool").and_then(Value::as_str).unwrap_or("mcp"), String::new()),
                    "web_search" if !done => step(self, "Search", item.get("query").and_then(Value::as_str).unwrap_or("").to_string()),
                    "error" if done => {
                        self.errors.push(self.answers.len());
                        self.answers.push(format!("Error: {}", item.get("message").and_then(Value::as_str).unwrap_or("")));
                        None
                    }
                    _ => None,
                }
            }
            "turn.failed" | "error" => {
                self.out.is_error = true;
                let msg = v.pointer("/error/message").or_else(|| v.get("message")).and_then(Value::as_str).unwrap_or("the run failed");
                self.errors.push(self.answers.len());
                self.answers.push(format!("Error: {msg}"));
                None
            }
            // Its work is done, whatever went wrong on the way.
            "turn.completed" => {
                self.out.is_error = false;
                for i in self.errors.drain(..).rev() {
                    self.got_over.insert(0, self.answers.remove(i));
                }
                None
            }
            // Gemini CLI / Qwen Code stream-json
            "init" => {
                if let Some(id) = v.get("session_id").and_then(Value::as_str) {
                    self.out.session_id = id.to_string();
                }
                None
            }
            "message" => {
                if v.get("role").and_then(Value::as_str) == Some("assistant") {
                    let t = v.get("content").and_then(Value::as_str).unwrap_or("");
                    if v.get("delta").and_then(Value::as_bool) == Some(true) {
                        self.current.push_str(t);
                    } else if !t.is_empty() {
                        self.answers.push(t.to_string());
                    }
                }
                None
            }
            "tool_use" => {
                self.flush_current();
                let name = v.get("tool_name").or_else(|| v.pointer("/part/tool")).and_then(Value::as_str).unwrap_or("tool").to_string();
                let args = short_args(v.get("parameters").or_else(|| v.pointer("/part/state/input")).unwrap_or(&Value::Null));
                step(self, &name, args)
            }
            // OpenCode --format json
            "text" => {
                if let Some(t) = v.pointer("/part/text").and_then(Value::as_str) {
                    self.answers.push(t.to_string());
                }
                if let Some(id) = v.get("sessionID").and_then(Value::as_str) {
                    self.out.session_id = id.to_string();
                }
                None
            }
            _ => {
                if let Some(id) = v.get("sessionID").and_then(Value::as_str) {
                    self.out.session_id = id.to_string();
                }
                None
            }
        }
    }

    fn flush_current(&mut self) {
        if !self.current.trim().is_empty() {
            self.answers.push(std::mem::take(&mut self.current));
        }
        self.current.clear();
    }

    pub fn finish(mut self) -> RunOutcome {
        self.flush_current();
        self.out.text = self
            .result_text
            .filter(|t| !t.trim().is_empty())
            .or_else(|| self.answers.last().cloned())
            .unwrap_or_else(|| self.plain.join("\n"));
        self.out
    }
}

/// Whether a run can go on with this session of an earlier one.
fn goes_on_with(agent: &CliAgent, session: &str) -> bool {
    match agent.id {
        // (Nothing it prints says which session it was.)
        "copilot" => false,
        // Up to version 0.7.2 the number of the run was kept, which it does not know.
        "aizen" => uuid::Uuid::parse_str(session).is_err(),
        _ => true,
    }
}

/// The session a run has left to go on with. Aizen calls every run by another
/// `session_id`: its conversation goes on by the name it was saved by.
fn session_left(agent: &CliAgent, parser: &EventParser) -> String {
    if agent.id == "aizen" { parser.saved.clone() } else { parser.out.session_id.clone() }
}

/// How a CLI is started for a task: its arguments, and whether the prompt goes in
/// on stdin. Aizen gets it in a file, only Copilot on the command line where that
/// can take it. `program`: what is really started ([`command`]).
fn command_for(agent: &CliAgent, program: &Path, cwd: &Path, full_access: bool, read_only: bool, resume: Option<&str>, model: Option<&str>, task_file: &Path) -> (Vec<String>, bool) {
    let mut a: Vec<String> = Vec::new();
    let s = |x: &str| x.to_string();
    let mut stdin_prompt = true;
    match agent.id {
        "claude" => {
            a.extend(["-p", "--output-format", "stream-json", "--verbose"].map(s));
            a.push("--permission-mode".into());
            a.push(if read_only { "plan" } else if full_access { "bypassPermissions" } else { "acceptEdits" }.into());
            if let Some(id) = resume {
                a.push("--resume".into());
                a.push(id.into());
            }
        }
        "codex" => {
            a.extend(["exec", "--json", "--skip-git-repo-check", "--color", "never", "-C"].map(s));
            a.push(cwd.display().to_string());
            if read_only {
                a.extend(["--sandbox", "read-only"].map(s));
            } else if full_access {
                a.extend(["--sandbox", "danger-full-access"].map(s));
            } else {
                a.extend(["--sandbox", "workspace-write"].map(s));
            }
            if let Some(m) = model {
                a.push("-m".into());
                a.push(m.into());
            }
            if let Some(id) = resume {
                a.push("resume".into());
                a.push(id.into());
            }
            a.push("-".into());
        }
        "gemini" | "qwen" => {
            a.extend(["--output-format", "stream-json", "--approval-mode"].map(s));
            a.push(if read_only { "default" } else if full_access { "yolo" } else { "auto_edit" }.into());
            if let Some(id) = resume {
                a.push("--resume".into());
                a.push(id.into());
            }
        }
        "opencode" => {
            a.extend(["run", "--format", "json", "--dir"].map(s));
            a.push(cwd.display().to_string());
            if !read_only {
                a.push("--auto".into());
            }
            if let Some(id) = resume {
                a.push("--session".into());
                a.push(id.into());
            }
        }
        "cursor" => {
            a.extend(["-p", "--output-format", "stream-json"].map(s));
            if !read_only {
                a.push("--force".into());
            }
            if let Some(id) = resume {
                a.push("--resume".into());
                a.push(id.into());
            }
        }
        "copilot" => {
            a.extend(["--allow-all-tools", "--no-color"].map(s));
            let task = std::fs::read_to_string(task_file).unwrap_or_default();
            // A batch file takes no line break in an argument, cmd.exe about 8,000
            // characters and Windows 32,767, in which a quote counts twice. What does
            // not fit is piped in, which it reads as long as there is no `-p`.
            let (batch, long) = (is_batch(program), task.len());
            stdin_prompt = batch && (long > 4_000 || task.contains(['\r', '\n'])) || long > 15_000;
            if !stdin_prompt {
                a.push("-p".into());
                a.push(task);
            }
        }
        "aizen" => {
            a.extend(["agent", "--output-format", "stream-json"].map(s));
            if !read_only {
                a.push("--yes".into());
            }
            // (Unasked it keeps no conversation. With both it goes on in the same one.)
            a.push("--save-session".into());
            if let Some(name) = resume {
                a.push("--resume".into());
                a.push(name.into());
            }
            a.push("--task-file".into());
            a.push(task_file.display().to_string());
            stdin_prompt = false;
        }
        _ => {}
    }
    if let Some(m) = model.filter(|_| !matches!(agent.id, "codex")) {
        a.push(if agent.id == "opencode" { "-m" } else { "--model" }.into());
        a.push(m.into());
    }
    (a, stdin_prompt)
}

/// Runs one task with a CLI. `progress` gets a line per tool the CLI uses.
/// Stops at `timeout` or when `cancel` turns true; the whole process tree ends,
/// also when the CLI is done: nobody would end the helpers it leaves behind.
#[allow(clippy::too_many_arguments)]
pub async fn run_task(
    agent: &CliAgent,
    cwd: &Path,
    task: &str,
    full_access: bool,
    read_only: bool,
    resume: Option<&str>,
    model: Option<&str>,
    timeout: Duration,
    mut cancel: Option<tokio::sync::watch::Receiver<bool>>,
    warden: Option<std::sync::Arc<dyn crate::proc::Warden>>,
    progress: impl Fn(&str),
) -> Result<RunOutcome, String> {
    let exe = executable(agent).ok_or_else(|| format!("{} is not installed. Install it ({}) or pick another agent.", agent.label, agent.npm.map(|p| format!("npm install -g {p}")).unwrap_or_else(|| agent.homepage.to_string())))?;
    if !agent.acp.is_empty() {
        return super::acp::run(agent, &exe, cwd, task, full_access, read_only, resume, timeout, cancel, warden, progress).await;
    }
    let known = resume.filter(|id| goes_on_with(agent, id));
    let task_file = std::env::temp_dir().join(format!("punibot-task-{}.md", uuid::Uuid::new_v4().simple()));
    std::fs::write(&task_file, task).map_err(|e| e.to_string())?;
    let real = command(&exe, cwd);
    let (args, stdin_prompt) = command_for(agent, Path::new(real.get_program()), cwd, full_access, read_only, known, model, &task_file);
    let mut cmd = tokio::process::Command::from(real);
    cmd.args(&args)
        .current_dir(cwd)
        // Node/Bun CLIs may take the folder from PWD (set by Git Bash and others).
        .env("PWD", cwd)
        .env("NO_COLOR", "1")
        .env("CI", "1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let (mut child, job) = match start(&exe, &mut cmd, warden) {
        Ok(started) => started,
        Err(e) => {
            let _ = std::fs::remove_file(&task_file);
            return Err(format!("could not start {}: {e}", agent.label));
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        if stdin_prompt {
            let _ = stdin.write_all(task.as_bytes()).await;
        }
        drop(stdin);
    }
    let mut said = BufReader::new(child.stdout.take().ok_or("no stdout")?).split(b'\n');
    let mut complained = BufReader::new(child.stderr.take().ok_or("no stderr")?).split(b'\n');
    let line = |l: Vec<u8>| String::from_utf8_lossy(&l).trim_end_matches('\r').to_string();
    let mut parser = EventParser::default();
    let mut session = String::new();
    let mut stderr_text = String::new();
    let started = Instant::now();
    let deadline = tokio::time::Instant::now() + timeout;
    let mut stopped: Option<&str> = None;
    let (mut said_all, mut complained_all) = (false, false);
    // How the CLI itself has ended, and until when it is listened to from then on: a
    // program it has left running may hold its output for hours.
    let (mut ended, mut status, mut enough) = (false, None, None);
    while !(said_all && complained_all && ended) {
        let cancelled = async {
            match cancel.as_mut() {
                Some(rx) => loop {
                    if *rx.borrow() {
                        return;
                    }
                    if rx.changed().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                },
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            l = said.next_segment(), if !said_all => match l {
                Ok(Some(l)) => {
                    if let Some(p) = parser.feed(&line(l)) {
                        progress(&p);
                    }
                    // As soon as it is known, not at the end: the pass that brings in
                    // what the user says in this CLI must not take it for his.
                    let its = session_left(agent, &parser);
                    if its != session {
                        super::foreign::remember_own(agent.id, &its);
                        session = its;
                    }
                }
                // (It is about to end.)
                _ => {
                    said_all = true;
                    enough.get_or_insert_with(|| tokio::time::Instant::now() + Duration::from_secs(10));
                }
            },
            l = complained.next_segment(), if !complained_all => match l {
                Ok(Some(l)) => {
                    if stderr_text.len() < 20_000 {
                        stderr_text.push_str(&line(l));
                        stderr_text.push('\n');
                    }
                }
                _ => complained_all = true,
            },
            s = child.wait(), if !ended => {
                (ended, status) = (true, s.ok());
                enough = Some(tokio::time::Instant::now() + Duration::from_secs(2));
            }
            _ = tokio::time::sleep_until(enough.unwrap_or(deadline).min(deadline)) => {
                if enough.is_none() {
                    stopped = Some("timed out");
                }
                break;
            }
            _ = cancelled => {
                // (What it has reported stays its report.)
                if !ended {
                    stopped = Some("was stopped");
                }
                break;
            }
        }
    }
    let mut left = String::new();
    if let Some(j) = job.as_ref().filter(|_| ended && !(said_all && complained_all)) {
        let mut names: Vec<String> = Vec::new();
        for (_, name) in j.left() {
            if names.len() < 4 && !names.contains(&name) {
                names.push(name);
            }
        }
        let names = if names.is_empty() { "a program".to_string() } else { names.join(", ") };
        left = format!("It had left {names} running, which was ended together with it. To keep a server running, start it with exec in a call of its own.");
    }
    if let Some(j) = &job {
        j.terminate();
    }
    if !ended {
        let _ = child.kill().await;
    }
    let _ = std::fs::remove_file(&task_file);
    let got_over = std::mem::take(&mut parser.got_over);
    let mut out = RunOutcome { session_id: session_left(agent, &parser), anew: resume.is_some() && known.is_none(), left, ..parser.finish() };
    if let Some(why) = stopped {
        out.is_error = true;
        out.text = format!("{} {why} after {} s. Partial result:\n{}", agent.label, started.elapsed().as_secs(), out.text);
    } else if status.is_some_and(|s| !s.success()) {
        out.is_error = true;
        // (It does not call that done: what went wrong on the way counts after all.)
        if !got_over.is_empty() {
            out.text = format!("{}\n\n{}", got_over.join("\n"), out.text);
        }
        if out.text.trim().is_empty() {
            let tail: Vec<&str> = stderr_text.lines().rev().take(25).collect::<Vec<_>>().into_iter().rev().collect();
            out.text = tail.join("\n");
        }
    }
    if out.text.trim().is_empty() && !stderr_text.trim().is_empty() {
        out.text = stderr_text.lines().rev().take(25).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n");
    }
    Ok(out)
}

const CONTINUES: &str = "; resume=true continues this session";
const BEGAN_ANEW: &str = "; there was no earlier session to resume, so it started fresh and knew nothing but this task";

/// What the first line of a result says about the session of the CLI. `kept`:
/// there is one to go on with; `anew`: there was none although `resume` was asked for.
pub(crate) fn about_session(kept: bool, anew: bool) -> String {
    format!("{}{}", if anew { BEGAN_ANEW } else { "" }, if kept { CONTINUES } else { "" })
}

/// Which CLI a stored call went to, and whether the session it left behind
/// began there. `None` for the second: it left none (it was refused, or failed
/// before that).
pub(crate) fn session_of(args: &Value, result: Option<&str>) -> Option<(&'static str, Option<bool>)> {
    let agent = find_agent(args.get("agent")?.as_str()?)?;
    let head = result.and_then(|r| r.lines().next()).unwrap_or("");
    // (Stored as the model wrote it.)
    let resumed = args.get("resume").is_some_and(|r| *r == true || r.as_str().is_some_and(|s| s.trim().eq_ignore_ascii_case("true")));
    Some((agent.id, head.contains(CONTINUES).then_some(!resumed || head.contains(BEGAN_ANEW))))
}

/// The `coding_agent` tool.
/// `closed`: files the owner's rules keep closed; the lines about its progress
/// show nothing of them (its report goes through the same net afterwards).
/// `warden`: what watches the processes it starts.
#[allow(clippy::too_many_arguments)]
pub async fn tool(state: &AppState, scope: &WorkspaceScope, session_key: &str, chat_id: &str, timeout_secs: u32, args: &Value, closed: Option<std::sync::Arc<crate::rules::Closed>>, warden: Option<std::sync::Arc<dyn crate::proc::Warden>>) -> Result<String, String> {
    let id = args.get("agent").and_then(Value::as_str).unwrap_or("");
    let agent = find_agent(id).ok_or_else(|| format!("unknown agent '{id}'; use one of: {}", installed_fast().iter().map(|s| s.id).collect::<Vec<_>>().join(", ")))?;
    let task = args.get("task").and_then(Value::as_str).unwrap_or("").trim();
    if task.is_empty() {
        return Err("missing 'task'".into());
    }
    let resume_wanted = args.get("resume").and_then(Value::as_bool).unwrap_or(false);
    let read_only = args.get("read_only").and_then(Value::as_bool).unwrap_or(false);
    let model = args.get("model").and_then(Value::as_str).filter(|m| !m.trim().is_empty());
    let meta_key = format!("cli_session_{}", agent.id);
    let previous = if resume_wanted && !session_key.is_empty() {
        state.db.lock().unwrap().get_metadata(session_key).get(&meta_key).and_then(Value::as_str).map(str::to_string)
    } else {
        None
    };
    let cancel = state.active_turns.read().await.get(chat_id).map(|t| t.cancel.subscribe());
    let cwd = PathBuf::from(&scope.project_path);
    let full_access = !scope.restrict_to_workspace;
    let started = Instant::now();
    let bus = state.events.clone();
    let chat = chat_id.to_string();
    let label = agent.label;
    let project = cwd.clone();
    // Progress updates the running `coding_agent` step in the GUI (not stored).
    let outcome = run_task(agent, &cwd, task, full_access, read_only, previous.as_deref(), model, Duration::from_secs(timeout_secs.max(60) as u64), cancel, warden, move |line| {
        let line = closed.as_ref().and_then(|c| c.screen(line, &[&project])).unwrap_or_else(|| line.to_string());
        let _ = bus.send(crate::events::BusEvent {
            chat_id: Some(chat.clone()),
            payload: json!({ "event": "message", "turn_phase": "activity", "kind": "tool_progress", "chat_id": chat, "text": format!("{label}: {line}"),
                             "tool_events": [{ "name": "coding_agent", "status": "running" }] }),
        });
    })
    .await?;
    if !outcome.session_id.is_empty() && !session_key.is_empty() {
        let db = state.db.lock().unwrap();
        let _ = db.update_metadata(session_key, |m| {
            m.insert(meta_key.clone(), json!(outcome.session_id));
        });
    }
    let mut head = format!("[{} {} in {} s", agent.label, if outcome.is_error { "stopped with an error" } else { "finished" }, started.elapsed().as_secs());
    if !outcome.steps.is_empty() {
        head.push_str(&format!(", {} tool steps", outcome.steps.len()));
    }
    if let Some(c) = outcome.cost_usd {
        head.push_str(&format!(", reported cost ${c:.2}"));
    }
    head.push_str(&about_session(!outcome.session_id.is_empty(), resume_wanted && (previous.is_none() || outcome.anew)));
    head.push(']');
    let left = if outcome.left.is_empty() { String::new() } else { format!("\n\n{}", outcome.left) };
    let steps = if outcome.steps.is_empty() {
        String::new()
    } else {
        let shown: Vec<String> = outcome.steps.iter().rev().take(30).rev().map(|s| format!("- {s}")).collect();
        format!("\n\nSteps (last {}):\n{}", shown.len(), shown.join("\n"))
    };
    let text = if outcome.text.chars().count() > 30_000 { outcome.text.chars().take(30_000).collect::<String>() + "\n[... truncated]" } else { outcome.text };
    let body = format!("{head}\n\n{}{steps}{left}\n\nCheck its changes (git diff) before reporting them as done.", text.trim());
    if outcome.is_error {
        Err(body)
    } else {
        Ok(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_claude_stream_json() {
        let mut p = EventParser::default();
        p.feed(r#"{"type":"system","subtype":"init","session_id":"s1"}"#);
        let prog = p.feed(r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Reading."},{"type":"tool_use","name":"Read","input":{"file_path":"src/a.rs"}}]}}"#);
        assert_eq!(prog.as_deref(), Some("Read src/a.rs"));
        p.feed(r#"{"type":"result","subtype":"success","result":"All done.","session_id":"s1","total_cost_usd":0.12}"#);
        let o = p.finish();
        assert_eq!((o.text.as_str(), o.session_id.as_str(), o.is_error), ("All done.", "s1", false));
        assert_eq!(o.cost_usd, Some(0.12));
    }

    #[test]
    fn parses_codex_and_gemini_events() {
        let mut p = EventParser::default();
        p.feed(r#"{"type":"thread.started","thread_id":"t-9"}"#);
        assert_eq!(p.feed(r#"{"type":"item.started","item":{"id":"i1","type":"command_execution","command":"cargo test"}}"#).as_deref(), Some("Run cargo test"));
        assert_eq!(p.feed(r#"{"type":"item.completed","item":{"id":"i2","type":"file_change","changes":[{"path":"src/a.rs","kind":"update"}]}}"#).as_deref(), Some("Edit src/a.rs"));
        p.feed(r#"{"type":"item.completed","item":{"id":"i3","type":"agent_message","text":"Fixed it."}}"#);
        p.feed(r#"{"type":"turn.completed","usage":{"input_tokens":10}}"#);
        let o = p.finish();
        assert_eq!((o.text.as_str(), o.session_id.as_str()), ("Fixed it.", "t-9"));

        // An error it got over is none; one at the end stays one.
        let said = |lines: &[&str]| {
            let mut p = EventParser::default();
            lines.iter().for_each(|l| drop(p.feed(l)));
            let o = p.finish();
            (o.text, o.is_error)
        };
        let (again, lost) = (r#"{"type":"error","message":"Reconnecting... 1/5"}"#, r#"{"type":"turn.failed","error":{"message":"stream disconnected"}}"#);
        let warned = r#"{"type":"item.completed","item":{"id":"i0","type":"error","message":"unknown key in config.toml"}}"#;
        let answer = r#"{"type":"item.completed","item":{"id":"i1","type":"agent_message","text":"All done."}}"#;
        let done = r#"{"type":"turn.completed","usage":{"input_tokens":10}}"#;
        let of = |text: &str, is_error: bool| (text.to_string(), is_error);
        assert_eq!(said(&[warned, again, again, answer, done]), of("All done.", false));
        assert_eq!(said(&[answer, again, warned, done]), of("All done.", false), "nor is it the report");
        assert_eq!(said(&[again, done]), of("", false));
        assert_eq!(said(&[answer, again, lost]), of("Error: stream disconnected", true));
        assert_eq!(said(&[answer, again]), of("Error: Reconnecting... 1/5", true), "it never said that it was done");

        let mut p = EventParser::default();
        p.feed(r#"{"type":"init","session_id":"g1","model":"gemini-2.5-pro"}"#);
        p.feed(r#"{"type":"message","role":"assistant","content":"Hel","delta":true}"#);
        p.feed(r#"{"type":"message","role":"assistant","content":"lo","delta":true}"#);
        p.feed(r#"{"type":"result","status":"success"}"#);
        assert_eq!(p.finish().text, "Hello");

        let mut p = EventParser::default();
        p.feed("plain line one");
        p.feed("plain line two");
        assert_eq!(p.finish().text, "plain line one\nplain line two");
    }

    #[test]
    fn commands_keep_prompt_off_the_command_line() {
        let a = find_agent("codex").unwrap();
        let (args, stdin) = command_for(a, Path::new("codex"), Path::new("C:/p"), false, false, Some("t-9"), None, Path::new("t.md"));
        assert!(stdin);
        assert_eq!(&args[args.len() - 3..], ["resume", "t-9", "-"]);
        assert!(args.contains(&"workspace-write".to_string()));
        let (args, _) = command_for(find_agent("claude").unwrap(), Path::new("claude"), Path::new("."), true, false, None, Some("opus"), Path::new("t.md"));
        assert!(args.contains(&"bypassPermissions".to_string()) && args.ends_with(&["--model".to_string(), "opus".to_string()]));
        assert!(find_agent("Claude Code").is_some() && find_agent("nope").is_none());
    }

    /// Its `session_id` is another one in every run, and `--resume` wants the name
    /// it has saved the conversation by.
    #[test]
    fn aizen_goes_on_by_the_name_it_saved() {
        let (aizen, claude) = (find_agent("aizen").unwrap(), find_agent("claude").unwrap());
        let args = |resume: Option<&str>| command_for(aizen, Path::new("aizen.exe"), Path::new("."), false, false, resume, None, Path::new("t.md")).0;
        assert_eq!(args(Some("sua-loi-2")), ["agent", "--output-format", "stream-json", "--yes", "--save-session", "--resume", "sua-loi-2", "--task-file", "t.md"]);
        assert_eq!(args(None), ["agent", "--output-format", "stream-json", "--yes", "--save-session", "--task-file", "t.md"]);

        let run = "3f0c5a1e-9b1d-4c1a-8f00-0123456789ab";
        let said = |record: Value| {
            let mut p = EventParser::default();
            for mut v in [json!({ "type": "system", "subtype": "init" }), record, json!({ "type": "result", "subtype": "success", "result": "Done." })] {
                v["session_id"] = json!(run);
                p.feed(&v.to_string());
            }
            p
        };
        let saved = said(json!({ "type": "system", "subtype": "session_saved", "slug": "sua-loi-2", "path": "x" }));
        assert_eq!(session_left(aizen, &saved), "sua-loi-2");
        assert_eq!(saved.finish().text, "Done.");
        let not_saved = said(json!({ "type": "system", "subtype": "session_not_saved", "error": "disk full" }));
        assert_eq!((session_left(aizen, &not_saved).as_str(), session_left(claude, &not_saved).as_str()), ("", run));

        // The number earlier versions of PUNI kept, and one that takes none.
        assert!(!goes_on_with(aizen, run) && goes_on_with(aizen, "sua-loi-2") && goes_on_with(claude, run));
        assert!(!goes_on_with(find_agent("copilot").unwrap(), run));
    }

    /// Its task comes on the command line, where a batch file takes no line break.
    #[cfg(windows)]
    #[test]
    fn a_whole_task_reaches_copilot() {
        use std::io::Write;
        use std::process::Stdio;
        let (dir, npm, repo) = folders();
        let (copilot, shim, file) = (find_agent("copilot").unwrap(), npm.join("copilot.cmd"), dir.join("task.md"));
        // One that has to run as it is: it says its fourth argument, and what is piped in.
        std::fs::write(&shim, "@echo got %~4\r\n@more\r\n").unwrap();
        let handed = |program: &Path, task: &str| {
            std::fs::write(&file, task).unwrap();
            command_for(copilot, program, &repo, false, false, None, None, &file)
        };
        let start = |task: &str| {
            let mut cmd = command(&shim, &repo);
            let (args, piped) = handed(Path::new(cmd.get_program()), task);
            let mut child = crate::proc::hide_std(&mut cmd).args(&args).current_dir(&repo).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
            let mut stdin = child.stdin.take().unwrap();
            if piped {
                stdin.write_all(task.as_bytes()).unwrap();
            }
            drop(stdin);
            (args, String::from_utf8_lossy(&child.wait_with_output().unwrap().stdout).into_owned())
        };
        let (one, several) = ("Fix the typo in README.md", "Goal: fix the typo.\r\nFiles: README.md\r\n");
        let (args, said) = start(one);
        assert!(args.ends_with(&["-p".to_string(), one.to_string()]) && said.contains(&format!("got {one}")), "{args:?}: {said}");
        let (args, said) = start(several);
        assert!(!args.contains(&"-p".to_string()) && said.contains("Goal: fix the typo.") && said.contains("Files: README.md"), "{args:?}: {said}");
        // Behind a shim that can be read stands Node, which takes it as it is; no
        // command line takes a very long one.
        let node = Path::new(r"C:\nodejs\node.exe");
        let (args, piped) = handed(node, several);
        assert!(!piped && args.ends_with(&["-p".to_string(), several.to_string()]), "{args:?}");
        assert!(handed(node, &"dài ".repeat(5_000)).1 && handed(&shim, &"a ".repeat(3_000)).1);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// cmd.exe as a CLI: it reads its task from stdin, as they do.
    #[cfg(windows)]
    async fn run_script(script: &str, limit: u64, cancel: Option<tokio::sync::watch::Receiver<bool>>) -> (RunOutcome, Duration) {
        let cli = CliAgent { id: "stand-in", label: "Stand-in", exe: &["cmd"], npm: None, login: "", homepage: "", acp: &[] };
        let begun = Instant::now();
        let out = run_task(&cli, &std::env::temp_dir(), &format!("@echo off\r\n{script}\r\n"), false, false, None, None, Duration::from_secs(limit), cancel, None, |_| {}).await.unwrap();
        (out, begun.elapsed())
    }

    /// What Claude Code or Aizen does for PUNI is no conversation of the user's: the
    /// index of imports knows it. (cmd.exe says what Claude Code begins with.)
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_session_of_a_run_is_known_as_our_own() {
        let _alone = crate::coding::foreign::tests::ALONE.lock().unwrap_or_else(|p| p.into_inner());
        let index = crate::config::data_dir().join("imports.json");
        std::fs::create_dir_all(index.parent().unwrap()).unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        let cli = CliAgent { exe: &["cmd"], ..*find_agent("claude").unwrap() };
        let begins = json!({ "type": "system", "subtype": "init", "session_id": id });
        let task = format!("@echo off\r\necho.\r\necho {begins}\r\nexit 0\r\n");
        let out = run_task(&cli, &std::env::temp_dir(), &task, false, false, None, None, Duration::from_secs(60), None, None, |_| {}).await.unwrap();
        assert_eq!(out.session_id, id, "{}", out.text);
        let known = std::fs::read_to_string(&index).unwrap_or_default();
        assert!(known.contains(&format!("\"claude:{id}\"")), "{known}");
    }

    /// What it left running has its output for 13 seconds, or only its stderr.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cli_that_is_done_is_not_waited_for() {
        for output in ["", " >nul"] {
            let (out, took) = run_script(&format!("start /b ping -n 14 127.0.0.1{output}\r\necho finished\r\nexit 0"), 60, None).await;
            assert!(!out.is_error && out.text.contains("finished") && !out.text.contains("timed out"), "{}", out.text);
            assert!(out.left.to_lowercase().contains("left ping.exe running") && took < Duration::from_secs(10), "{took:?}: {}", out.left);
        }
        // How it ended itself still counts, and mostly it leaves nothing.
        let (out, _) = run_script("echo finished\r\nexit 3", 60, None).await;
        assert!(out.is_error && out.text.contains("finished") && out.left.is_empty(), "{out:?}");
    }

    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cli_at_work_ends_with_stop_or_its_time() {
        let work = "echo begun\r\nping -n 14 127.0.0.1 >nul\r\nexit 0";
        let (tx, rx) = tokio::sync::watch::channel(false);
        let stop = async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            tx.send(true).unwrap();
        };
        let ((out, took), _) = tokio::join!(run_script(work, 60, Some(rx)), stop);
        assert!(out.is_error && out.text.contains("was stopped after") && took < Duration::from_secs(10), "{took:?}: {}", out.text);
        let (out, took) = run_script(work, 5, None).await;
        assert!(out.is_error && out.text.contains("timed out after") && out.text.contains("begun") && took < Duration::from_secs(10), "{took:?}: {}", out.text);
    }

    /// A folder of its own, with blanks and accents in its name, and in it `npm`
    /// and a `repo` that has a `node` of its own.
    #[cfg(windows)]
    fn folders() -> (PathBuf, PathBuf, PathBuf) {
        // (Some shells of coding tools set this; Windows does not.)
        std::env::remove_var("NoDefaultCurrentDirectoryInExePath");
        let dir = std::env::temp_dir().join(format!("puni bản thử-{}", uuid::Uuid::new_v4().simple()));
        let (npm, repo) = (dir.join("npm"), dir.join("repo"));
        std::fs::create_dir_all(&npm).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("node.cmd"), PLANTED).unwrap();
        (dir, npm, repo)
    }

    #[cfg(windows)]
    const PLANTED: &str = "@echo off\r\necho x> \"%~dp0owned.txt\"\r\n";

    /// Not a real test: others start this program again by way of a shim.
    #[test]
    fn says_its_arguments() {
        let args: Vec<String> = std::env::args().collect();
        if let Some(at) = args.iter().position(|a| a == "fake-cli") {
            let said = &args[at + 1..];
            println!("\n{}", json!({ "args": said, "here": std::env::current_dir().unwrap(), "node_path": std::env::var("NODE_PATH").unwrap_or_default() }));
        }
    }

    /// A shim as pnpm writes it that knows its Node: this program takes its place.
    #[cfg(windows)]
    fn shim_of_this_program(at: &Path) {
        std::fs::write(at.with_file_name("cli.js"), "").unwrap();
        let more = "@SETLOCAL\r\n@IF NOT DEFINED NODE_PATH (\r\n  @SET \"NODE_PATH=C:\\more\"\r\n) ELSE (\r\n  @SET \"NODE_PATH=C:\\more;%NODE_PATH%\"\r\n)\r\n";
        std::fs::write(at, format!("{more}@\"{}\" --exact coding::cli_agents::tests::says_its_arguments --nocapture \"%~dp0\\cli.js\" %*\r\n", std::env::current_exe().unwrap().display())).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn shims_of_every_make_are_read() {
        let (dir, npm, _) = folders();
        let (script, own) = (npm.join(r"node_modules\pyright\langserver.index.js"), npm.join(r"node_modules\claude\claude.exe"));
        for f in [&script, &own] {
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, "").unwrap();
        }
        let read = |text: &str| {
            std::fs::write(npm.join("x.cmd"), text.replace('\n', "\r\n")).unwrap();
            Shim::read(&npm.join("x.cmd"))
        };
        let script = script.to_string_lossy().into_owned();
        let node = |flags: &[&str]| Some(Shim { program: None, args: flags.iter().map(|f| f.to_string()).chain([script.clone()]).collect(), node_path: None });

        let head = "@ECHO off\nGOTO start\n:find_dp0\nSET dp0=%~dp0\nEXIT /b\n:start\nSETLOCAL\nCALL :find_dp0\n";
        let npm_now = format!(
            r#"{head}
IF EXIST "%dp0%\node.exe" (
  SET "_prog=%dp0%\node.exe"
) ELSE (
  SET "_prog=node"
  SET PATHEXT=%PATHEXT:;.JS;=;%
)

endLocal & goto #_undefined_# 2>NUL || title %COMSPEC% & "%_prog%"  "%dp0%\node_modules\pyright\langserver.index.js" %*
"#
        );
        assert_eq!(read(&npm_now), node(&[]));
        // Its newest one sets PATHEXT there.
        let newest = npm_now.replace("  SET PATHEXT=%PATHEXT:;.JS;=;%\n", "").replace("title %COMSPEC% & ", "title %COMSPEC% & set PATHEXT=%PATHEXT:;.JS;=;% & ");
        assert_ne!(newest, npm_now);
        assert_eq!(read(&newest), node(&[]));
        // `#!/usr/bin/env -S node --no-warnings=DEP0040`, as Gemini CLI has it.
        assert_eq!(read(&npm_now.replace("\"%_prog%\"  ", "\"%_prog%\" --no-warnings=DEP0040 --import \"tsx\" ")), node(&["--no-warnings=DEP0040", "--import", "tsx"]));
        // The older ones of npm and Yarn, and pnpm's.
        let plain = r#"@IF EXIST "%~dp0\node.exe" (
  "%~dp0\node.exe"  "%~dp0\node_modules\pyright\langserver.index.js" %*
) ELSE (
  @SETLOCAL
  @SET PATHEXT=%PATHEXT:;.JS;=;%
  node  "%~dp0\node_modules\pyright\langserver.index.js" %*
)
"#;
        assert_eq!(read(plain), node(&[]));
        assert_eq!(read(&plain.replace("%~dp0\\node_modules", "%~dp0node_modules")), node(&[]));
        let more = "@SETLOCAL\n@IF NOT DEFINED NODE_PATH (\n  @SET \"NODE_PATH=C:\\Pnpm\\a;C:\\Pnpm\\b\"\n) ELSE (\n  @SET \"NODE_PATH=C:\\Pnpm\\a;C:\\Pnpm\\b;%NODE_PATH%\"\n)\n";
        assert_eq!(read(&format!("{more}{plain}")), node(&[]).map(|s| Shim { node_path: Some(r"C:\Pnpm\a;C:\Pnpm\b".into()), ..s }));
        // A program of its own.
        let direct = format!("{head}\"%dp0%\\node_modules\\claude\\claude.exe\"   %*\n");
        assert_eq!(read(&direct), Some(Shim { program: Some(own), args: Vec::new(), node_path: None }));

        // What says more than that, or leads nowhere, is not taken apart.
        let bin = dir.join("Data").join("global").join("node_modules").join(".bin");
        std::fs::create_dir_all(&bin).unwrap();
        for f in [bin.join("codex.cmd"), npm.join("cursor-agent.ps1"), dir.join("tool.cmd")] {
            std::fs::write(f, "").unwrap();
        }
        for other in [
            // Yarn's programs for all projects, Scoop's, and Cursor's: one more
            // batch file or script, which has to run as it is.
            "@\"%~dp0\\..\\Data\\global\\node_modules\\.bin\\codex.cmd\"   %*\n".to_string(),
            format!("@rem {0}\n@\"{0}\" %*\n", dir.join("tool.cmd").display()),
            "@echo off\npowershell -NoProfile -ExecutionPolicy Bypass -File \"%~dp0cursor-agent.ps1\" %*\n".into(),
            "@echo off\nvolta run %~n0 %*\n".to_string(),
            ":: Created by npm, please don't edit manually.\n@ECHO OFF\nSET \"NODE_EXE=%~dp0\\node.exe\"\n\"%NODE_EXE%\" \"%NPM_CLI_JS%\" %*\n".into(),
            npm_now.replace("node.exe", "bun.exe").replace("_prog=node", "_prog=bun"),
            npm_now.replace("CALL :find_dp0\n", "CALL :find_dp0\n@SET NODE_ENV=production\n"),
            npm_now.replace("langserver.index.js", "gone.js"),
            plain.replace("%*\n)\n", "%* & echo done\n)\n"),
            plain.replace("pyright", "%NAME%"),
            direct.replace("claude.exe", "gone.exe"),
            head.to_string(),
            String::new(),
        ] {
            assert_eq!(read(&other), None, "{other}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(windows)]
    #[test]
    fn a_node_in_the_project_is_not_the_one() {
        let (dir, npm, repo) = folders();
        let [theirs, his, managed] = [r"repo\bin\node.exe", r"nodejs\node.exe", r"mise\node.cmd"].map(|f| dir.join(f));
        for f in [&theirs, &his, &managed] {
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, "").unwrap();
        }
        let shim = npm.join("x.cmd");
        let found = [repo.join("gone.exe"), theirs.clone(), his.clone()];
        assert_eq!(pick_node(&found, &shim, &repo), Some(his.clone()));
        assert_eq!(pick_node(&found[..2], &shim, &repo), None);
        // Somebody who works in his home folder has all his programs in there.
        assert_eq!(pick_node(&found, &shim, &dir), Some(theirs.clone()));
        assert_eq!(pick_node(&found, &shim, Path::new("")), Some(theirs));
        // One that is a batch file again would be the first: cmd.exe has to run it.
        assert_eq!(pick_node(&[managed, his], &shim, &repo), None);
        std::fs::write(npm.join("node.exe"), "").unwrap();
        assert_eq!(node_for(&shim, &repo), Some(npm.join("node.exe")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(windows)]
    #[test]
    fn arguments_go_through_a_shim_as_they_are() {
        let (dir, npm, repo) = folders();
        let shim = npm.join("fake.cmd");
        shim_of_this_program(&shim);
        let odd = ["hai từ", "\"trích\" và \\\"", "a & echo two", "%PATH% 100%", "một\nhai\r\nba", "C:\\cuối cùng\\", "x^y|z>w !a!", ""];
        let mut cmd = command(&shim, &repo);
        assert!(!is_batch(Path::new(cmd.get_program())));
        let out = crate::proc::hide_std(&mut cmd).arg("fake-cli").args(odd).current_dir(&repo).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let said = text.lines().find_map(|l| serde_json::from_str::<Value>(l).ok().filter(Value::is_object)).unwrap_or_else(|| panic!("{text}"));
        assert_eq!(said["args"], json!(odd));
        assert!(crate::workspaces::path_is_within(&repo, Path::new(said["here"].as_str().unwrap())), "{said}");
        assert!(said["node_path"].as_str().unwrap().starts_with("C:\\more"), "{said}");
        assert!(!repo.join("owned.txt").exists());
        // A program that is no batch file is started as ever.
        let git = Path::new(r"C:\Program Files\Git\cmd\git.exe");
        let cmd = command(git, &repo);
        assert_eq!((cmd.get_program(), cmd.get_args().count(), cmd.get_envs().count()), (git.as_os_str(), 0, 0));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(windows)]
    #[test]
    fn a_batch_file_finds_nothing_in_the_project() {
        let (dir, npm, repo) = folders();
        let owned = repo.join("owned.txt");
        std::fs::write(repo.join("volta.cmd"), PLANTED).unwrap();
        for text in ["@echo off\r\nvolta run %~n0 %*\r\n", "@node \"%~dp0\\gone.js\" %*\r\n"] {
            let shim = npm.join("tool.cmd");
            std::fs::write(&shim, text).unwrap();
            // So it was: the program of the repository ran.
            let mut before = std::process::Command::new(&shim);
            crate::proc::hide_std(&mut before).current_dir(&repo).output().unwrap();
            assert!(owned.exists(), "{text}");
            std::fs::remove_file(&owned).unwrap();
            let mut cmd = command(&shim, &repo);
            assert!(is_batch(Path::new(cmd.get_program())));
            let path = cmd.get_envs().find(|(k, _)| k.eq_ignore_ascii_case("PATH")).and_then(|(_, v)| v).unwrap();
            assert!(std::env::split_paths(path).all(|d| d.is_absolute()));
            crate::proc::hide_std(&mut cmd).current_dir(&repo).output().unwrap();
            assert!(!owned.exists(), "{text}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Or it would take the program behind the shim for the command itself, which
    /// is judged by the words of the call.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_warden_hears_of_the_shim_as_well() {
        use crate::proc::{Born, Fate, Warden};
        #[derive(Default)]
        struct Seen(Mutex<Vec<Born>>);
        impl Warden for Seen {
            fn born(&self, p: &Born, _last: bool) -> Fate {
                self.0.lock().unwrap().push(p.clone());
                Fate::Go
            }
        }
        let (dir, npm, repo) = folders();
        let shim = npm.join("fake.cmd");
        shim_of_this_program(&shim);
        let seen = std::sync::Arc::new(Seen::default());
        let mut cmd = tokio::process::Command::from(command(&shim, &repo));
        cmd.arg("fake-cli").current_dir(&repo).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        let (mut child, _job) = start(&shim, &mut cmd, Some(seen.clone())).unwrap();
        assert!(child.wait().await.unwrap().success());
        let seen = seen.0.lock().unwrap();
        assert!(seen[0].line.contains("fake.cmd") && seen[1].line.contains("says_its_arguments"), "{seen:?}");
        assert_eq!(seen[1].parent, seen[0].pid);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_result_says_whose_session_goes_on() {
        let of = |args: Value, kept: bool, anew: bool| session_of(&args, Some(&format!("[Claude Code finished in 3 s, 2 tool steps{}]\n\nDone.", about_session(kept, anew))));
        assert_eq!(of(json!({ "agent": "claude", "task": "x" }), true, false), Some(("claude", Some(true))));
        for yes in [json!(true), json!("True")] {
            assert_eq!(of(json!({ "agent": "Claude Code", "task": "x", "resume": yes }), true, false), Some(("claude", Some(false))));
        }
        // Asked to go on, it had nothing to go on with.
        assert_eq!(of(json!({ "agent": "claude", "resume": true }), true, true), Some(("claude", Some(true))));
        assert!(about_session(true, true).contains("started fresh"));
        // What the CLI itself writes is not the first line.
        assert_eq!(session_of(&json!({ "agent": "codex" }), Some(&format!("The user refused this.\n{}", about_session(true, false)))), Some(("codex", None)));
        assert_eq!(session_of(&json!({ "agent": "codex" }), None), Some(("codex", None)));
        assert_eq!(session_of(&json!({ "agent": "nope" }), None), None);
    }
}
