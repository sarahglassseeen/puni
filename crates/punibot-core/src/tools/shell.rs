//! The `exec`, `exec_session` and `list_exec_sessions` tools: what may run
//! (the user's patterns, internal addresses, the workspace boundary, commands
//! that would wreck the PC), in which shell, how long to wait, and the report
//! of commands that went on in the background.

use regex::Regex;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use super::web::contains_internal_url;
use super::{err, file_state, ok, shell_pick, ToolCtx, ToolExecutionResult};
use crate::coding::command_risk::{self, Dialect, Place, Reader, Risk};
use crate::config::{Config, ExecToolConfig};
use crate::exec_sessions::{self, end_of, format_poll, ExecSessionManager, ExecSpec, Poll, Report, Wait};
use crate::state::{AppState, WorkspaceScope};
use crate::workspaces::{path_is_within, resolve_scoped_path};

pub use super::shell_env::build_env;

/// The memory journal belongs to the runtime: commands must not write to it.
const JOURNAL: &[&str] = &[
    r">>?\s*\S*(?:history\.jsonl|\.dream_cursor)",
    r"\btee\b[^|;&<>]*(?:history\.jsonl|\.dream_cursor)",
    r"\b(?:cp|mv|copy|move)\b(?:\s+[^\s|;&<>]+)+\s+\S*(?:history\.jsonl|\.dream_cursor)",
    r"\bsed\s+-i[^|;&<>]*(?:history\.jsonl|\.dream_cursor)",
    r"\b(?:set-content|out-file|add-content)\b[^|;&<>]*(?:history\.jsonl|\.dream_cursor)",
];

const WORKSPACE_NOTE: &str = " The workspace boundary is on (tools.restrictToWorkspace); work inside the workspace or ask the user to widen it.";

/// Top-level command segments split on `;`, `&&`, `||`, `|`, `&` and newlines
/// outside of quotes.
fn split_segments(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let (mut sq, mut dq) = (false, false);
    let chars: Vec<char> = cmd.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\'' if !dq => sq = !sq,
            '"' if !sq => dq = !dq,
            ';' | '|' | '&' | '\n' if !sq && !dq => {
                if !cur.trim().is_empty() {
                    out.push(cur.trim().to_string());
                }
                cur.clear();
                if (c == '|' || c == '&') && chars.get(i + 1) == Some(&c) {
                    i += 1;
                }
                i += 1;
                continue;
            }
            _ => {}
        }
        cur.push(c);
        i += 1;
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_string());
    }
    out
}

fn compile(patterns: &[String]) -> Vec<Regex> {
    patterns.iter().filter_map(|p| Regex::new(p).ok()).collect()
}

/// Every part of the command matches one of the user's allow patterns.
pub fn explicitly_allowed(ex: &ExecToolConfig, command: &str) -> bool {
    let allow = compile(&ex.allow_patterns);
    let segments = split_segments(&command.trim().to_lowercase());
    !allow.is_empty() && !segments.is_empty() && segments.iter().all(|seg| allow.iter().any(|re| re.find(seg).is_some_and(|m| m.start() == 0 && m.end() == seg.len())))
}

/// What the command would do, judged for the shell it will run in.
pub fn risk_of(command: &str, shell: Option<&str>, scope: &WorkspaceScope, working_dir: Option<&str>) -> (Risk, Dialect) {
    // The command as the model wrote it: rewritten chains read worse.
    let dialect = shell_pick::pick(command, shell).map(|p| p.dialect()).unwrap_or(Dialect::PowerShell);
    let root = PathBuf::from(&scope.project_path);
    let cwd = working_dir.filter(|d| !d.trim().is_empty()).and_then(|d| resolve_scoped_path(d, scope).ok()).unwrap_or_else(|| root.clone());
    (command_risk::classify(command, dialect, Some(&Place { cwd: Some(&cwd), workspace: &root })), dialect)
}

/// What is about to be typed into a running command.
pub struct Typed {
    pub risk: Risk,
    pub reader: Reader,
    /// With the line that was begun before.
    pub text: String,
    /// The command it goes to.
    pub to: exec_sessions::Typing,
}

/// What typing `input` into the command `id` would do; `None` when there is no
/// such command, or nothing can be typed into it.
pub fn typed(id: &str, input: &str, scope: &WorkspaceScope) -> Option<Typed> {
    let to = exec_sessions::typing(id)?;
    let reader = command_risk::reader(&to.command, to.dialect);
    let text = format!("{}{input}", to.begun);
    let risk = command_risk::typed(reader, &text, &Place { cwd: to.cwd.as_deref(), workspace: Path::new(&scope.project_path) });
    Some(Typed { risk, reader, text, to })
}

impl Typed {
    /// It was typed: the shell may stand somewhere else now.
    fn sent(mut self, id: &str) {
        let end = self.text.rfind('\n').map_or(0, |i| i + 1);
        if let Reader::Shell { dialect, here: true } = self.reader {
            self.to.cwd = command_risk::placed(&self.text[..end], dialect, self.to.cwd.as_deref()).1;
        }
        self.to.begun = self.text[end..].to_string();
        if exec_sessions::typing(id).is_some() {
            exec_sessions::set_typing(id, self.to);
        }
    }
}

/// A path with `..` that leaves the workspace.
fn leaves_workspace(command: &str, dialect: Dialect, root: &Path, cwd: &Path) -> Option<String> {
    if !command.contains("..") {
        return None;
    }
    let (placed, _) = command_risk::placed(command, dialect, Some(cwd));
    // "cd src && cat ../a.txt" stays inside.
    let words = placed.iter().flat_map(|(s, at)| s.words.iter().map(|w| w.text.as_str()).chain(s.writes.iter().map(String::as_str)).map(move |w| (w, at.as_deref().unwrap_or(cwd))));
    for (w, cwd) in words {
        // "--path=..\x" and "a/..;b": the part with the dots.
        for part in w.split(['=', ',', ';']) {
            if !part.split(['/', '\\']).any(|p| p == "..") || part.contains("://") {
                continue;
            }
            let p = part.trim_end_matches(['*', '/', '\\']);
            let full = if Path::new(p).is_absolute() { PathBuf::from(p) } else { cwd.join(p) };
            let mut norm = PathBuf::new();
            for c in full.components() {
                match c {
                    std::path::Component::ParentDir => {
                        norm.pop();
                    }
                    std::path::Component::CurDir => {}
                    c => norm.push(c),
                }
            }
            if !path_is_within(root, &norm) {
                return Some(part.to_string());
            }
        }
    }
    None
}

/// `Some(error)` when the command must not run. `settled`: a person, or the
/// approval mode, has already dealt with commands that cannot be undone.
pub async fn guard_command(cfg: &Config, scope: &WorkspaceScope, command: &str, shell: Option<&str>, working_dir: Option<&str>, settled: bool) -> Option<String> {
    let (risk, dialect) = risk_of(command, shell, scope, working_dir);
    if let Some(why) = guard_text(cfg, command, &risk, true, settled).await {
        return Some(why);
    }
    let cwd = working_dir.filter(|d| !d.trim().is_empty()).and_then(|d| resolve_scoped_path(d, scope).ok());
    boundary(scope, command, dialect, cwd.as_deref())
}

/// The rules that count for what is typed into a running command as well.
/// `runs`: a shell will run it, it is not only the input of another program.
async fn guard_text(cfg: &Config, command: &str, risk: &Risk, runs: bool, settled: bool) -> Option<String> {
    let ex = &cfg.tools.exec;
    let lower = command.trim().to_lowercase();
    let allowed = explicitly_allowed(ex, command);
    if let Risk::Forbidden(why) = risk {
        return Some(format!("Error: Command refused: it {why}. PUNI never runs this; if the user really wants it, they have to do it themselves."));
    }
    if !allowed {
        if compile(&ex.deny_patterns).iter().any(|re| re.is_match(&lower)) {
            return Some("Error: Command blocked by a deny pattern of the user (tools.exec.denyPatterns)".into());
        }
        if JOURNAL.iter().filter_map(|p| Regex::new(p).ok()).any(|re| re.is_match(&lower)) {
            return Some("Error: Command blocked: only the runtime writes the memory journal".into());
        }
        if !ex.allow_patterns.is_empty() && runs {
            return Some("Error: Command blocked by allowlist filter (not in tools.exec.allowPatterns)".into());
        }
        if let (Risk::Dangerous(why), false) = (risk, settled) {
            return Some(format!("Error: Command refused: it {why}, and nobody can be asked here. Find a way that can be undone, or tell the user what to run."));
        }
    }
    // Servers on this PC are fair game for a command (the agent starts them to
    // test its work); other machines in the network are not.
    if contains_internal_url(command, true, &cfg.tools.ssrf_whitelist).await {
        return Some("Error: Command blocked by safety guard (an address inside the local network; tools.ssrfWhitelist allows one)".into());
    }
    None
}

/// `Some(error)` when a command leaves the workspace although it must not.
fn boundary(scope: &WorkspaceScope, command: &str, dialect: Dialect, cwd: Option<&Path>) -> Option<String> {
    if !scope.restrict_to_workspace {
        return None;
    }
    let root = PathBuf::from(&scope.project_path);
    let clean = |p: &Path| PathBuf::from(crate::workspaces::clean_win_path(p));
    let p = leaves_workspace(command, dialect, &clean(&root), &clean(cwd.unwrap_or(&root)))?;
    Some(format!("Error: Command blocked by safety guard ({p} is outside the workspace).{WORKSPACE_NOTE}"))
}

fn s<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str).filter(|v| !v.trim().is_empty())
}

fn n(args: &Value, key: &str) -> Option<u64> {
    args.get(key).and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f.max(0.0) as u64)))
}

fn b(args: &Value, key: &str) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(false)
}

/// The tool's description: which shells there are, and their traps.
pub fn exec_description() -> String {
    let have = super::shell_env::shells();
    let mut t = String::from("Run a command on the user's Windows PC. ");
    match (&have.bash, &have.pwsh) {
        (Some(_), p) => {
            t.push_str("The shell follows from the syntax: POSIX commands (&&, heredocs, | tail, rm -rf …) run in Git Bash, PowerShell syntax in ");
            t.push_str(if p.is_some() { "PowerShell 7. " } else { "Windows PowerShell 5.1. " });
            t.push_str("Do not mix the two in one command. In Git Bash write paths with forward slashes (C:/x or /c/x). ");
        }
        (None, Some(_)) => t.push_str("Commands run in PowerShell 7 (no Bash: no heredocs, head, grep, export). "),
        (None, None) => t.push_str("Commands run in Windows PowerShell 5.1 (no Bash: no heredocs, head, grep, export). "),
    }
    t.push_str(
        "In PowerShell put paths in single quotes, escape with a backtick (not a backslash), and write text with quotes to a file instead of passing it to a program. \
         The call waits until the command ends, up to yield_time_ms (default 120 s). What takes longer goes on in the background and you get a message with the result when it ends: never poll, sleep or start it again. \
         Servers return once they are up. Use the file tools, not the shell, to read, search and edit files.",
    );
    t
}

pub fn exec_parameters(ex: &ExecToolConfig) -> Value {
    let default = if ex.max_runtime == 0 { "unlimited".to_string() } else { format!("{}s", ex.max_runtime) };
    json!({
        "type": "object",
        "properties": {
            "command": { "type": "string", "description": "The command. One call per independent command; chain steps that depend on each other." },
            "working_dir": { "type": "string", "description": "Folder to run in (default: the working directory). Use this instead of cd." },
            "background": { "type": "boolean", "description": "Do not wait: return after a moment and report when it ends" },
            "yield_time_ms": { "type": ["integer", "null"], "minimum": 0, "maximum": exec_sessions::MAX_YIELD_MS,
                "description": "How long to wait before the command goes on in the background (default 120000)" },
            "max_runtime": { "type": "integer", "minimum": 1, "maximum": ex.max_runtime_limit,
                "description": format!("Seconds after which the command is killed (default {default}, at most {}s)", ex.max_runtime_limit) },
            "shell": { "type": ["string", "null"], "description": "Only to force a shell: 'powershell', 'bash' or 'cmd'" },
            "stdin": { "type": "boolean", "description": "Keep stdin open, to type into the program with exec_session" },
            "max_output_chars": { "type": ["integer", "null"], "minimum": 1000, "maximum": exec_sessions::MAX_OUTPUT_CHARS,
                "description": "Characters of output to return (default 16000); the rest is saved to a file" }
        },
        "required": ["command"]
    })
}

/// Why waiting for a command ended.
enum Woke {
    Done,
    Time,
    /// A server printed that it is up.
    Ready,
    /// The user wrote meanwhile.
    Message,
    /// The user pressed Stop.
    Stopped,
}

fn user_waits(state: &AppState, chat_id: &str) -> bool {
    state.pending.lock().unwrap().get(chat_id).is_some_and(|v| v.iter().any(|i| i.origin == crate::agent::InputOrigin::User))
}

/// Waits for a session; a message from the user or Stop ends the wait early.
async fn wait_for(cx: &ToolCtx<'_>, id: &str, ms: u64, needle: Option<&str>, server: bool) -> Woke {
    let Some(watch) = cx.state.exec_sessions.watch(id).await else { return Woke::Done };
    let deadline = tokio::time::Instant::now() + Duration::from_millis(ms);
    let stopped = || cx.cancel.is_some_and(|c| *c.borrow());
    loop {
        if watch.is_done() {
            return Woke::Done;
        }
        if stopped() {
            return Woke::Stopped;
        }
        if cx.wakes && user_waits(cx.state, cx.chat_id) {
            return Woke::Message;
        }
        if needle.is_some_and(|n| watch.output_has(|o| o.contains(n))) {
            return Woke::Ready;
        }
        if server && watch.output_has(shell_pick::says_ready) {
            // A moment more for the lines that follow (and for an early crash).
            tokio::time::sleep(Duration::from_millis(700)).await;
            return if watch.is_done() { Woke::Done } else { Woke::Ready };
        }
        if tokio::time::Instant::now() >= deadline {
            return Woke::Time;
        }
        let new_input = cx.state.pending_notify.notified();
        tokio::select! {
            _ = watch.change(deadline) => {}
            _ = new_input => {}
        }
    }
}

/// What the model should know about a command that goes on.
fn goes_on(woke: &Woke, cx: &ToolCtx<'_>, id: &str, server: bool, waited: f64) -> String {
    let mut t = match woke {
        Woke::Message => "The user sent a message, so the wait ended early; the command goes on in the background.".to_string(),
        Woke::Ready if server => "The server is up and keeps running in the background.".to_string(),
        Woke::Ready => "The text appeared; the command goes on.".to_string(),
        _ => format!("Not finished after {waited:.0} s; it goes on in the background."),
    };
    if server {
        t.push_str(&format!(" It stays up until you end it: exec_session with session_id {id} and terminate=true."));
    } else if cx.wakes {
        t.push_str(" You will get a message with its result when it ends. Do not poll, sleep or start it again: go on with other work, or end your reply if there is nothing else to do.");
    } else {
        t.push_str(&format!(" Wait for it with exec_session: session_id {id}, until_exit=true."));
    }
    t
}

/// Gives the model the result of a command that ended in the background.
fn report_when_done(state: Arc<AppState>, id: String) {
    tokio::spawn(async move {
        let Some(watch) = state.exec_sessions.watch(&id).await else { return };
        state.exec_sessions.will_report(&id).await;
        watch.done().await;
        // Whoever is waiting for it right now gets it first.
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        let Some(f) = state.exec_sessions.take_finished(&id).await else { return };
        let command: String = f.command.chars().take(400).collect();
        let how = end_of(&f.poll);
        let text = format!(
            "[Background command finished. This is an automatic message, not the user.]\nCommand: {command}\nsession_id: {id}\n{}",
            format_poll(&id, &f.poll, 6_000)
        );
        let first: String = command.lines().next().unwrap_or("").chars().take(80).collect();
        let shown = if crate::island::ui_vi() { format!("Lệnh chạy nền đã xong: {first} ({how})") } else { format!("Background command finished: {first} ({how})") };
        match f.report {
            Report::Drop => {}
            Report::Hold => state.add_note(&f.owner, text),
            Report::Wake => {
                let input = crate::agent::TurnInput::background(crate::agent::InputOrigin::Command, shown, text);
                crate::agent::deliver_background(&state, &f.owner, input).await;
            }
        }
    });
}

/// The result of a finished or continuing command, with notes on exit codes
/// and files it changed.
fn result(id: &str, p: &Poll, command: &str, dialect: Dialect, max_chars: usize, notes: Vec<String>) -> ToolExecutionResult {
    let mut out = format_poll(id, p, max_chars);
    let mut failed = p.done && p.exit_code != Some(0);
    if let (true, Some(code)) = (p.done, p.exit_code.filter(|c| *c != 0 || command.to_lowercase().contains("robocopy"))) {
        if code == 141 && dialect == Dialect::Posix {
            failed = false;
            out.push_str("\n(141: the program was cut off by the next one in the pipe, as with | head; not a failure)");
        } else if let Some(m) = shell_pick::exit_meaning(command, code, dialect) {
            failed = false;
            if code != 0 {
                out.push_str(&format!("\n({m})"));
            }
        }
    }
    for n in notes {
        out.push_str(&format!("\n({n})"));
    }
    ToolExecutionResult { is_error: failed, ..ok(out) }
}

pub async fn exec(cx: &ToolCtx<'_>, args: &Value) -> ToolExecutionResult {
    let ex = &cx.cfg.tools.exec;
    let mgr = &cx.state.exec_sessions;
    if !ex.enable {
        return err("Shell execution is disabled in settings.");
    }
    let Some(command) = s(args, "command").or_else(|| s(args, "cmd")) else {
        return err("missing 'command'");
    };
    let shell = s(args, "shell");
    let working_dir = s(args, "working_dir").or_else(|| s(args, "workdir"));
    if let Some(blocked) = guard_command(cx.cfg, cx.scope, command, shell, working_dir, cx.approved).await {
        return ToolExecutionResult::error(blocked);
    }
    let cwd: PathBuf = match working_dir {
        Some(wd) => match resolve_scoped_path(wd, cx.scope) {
            Ok(p) if p.is_dir() => p,
            Ok(_) => return err(&format!("working_dir is not a directory: {wd}")),
            Err((_, m)) => return err(&format!("{m}{WORKSPACE_NOTE}")),
        },
        None => PathBuf::from(&cx.scope.project_path),
    };
    if !cwd.is_dir() {
        return err(&format!("the working directory {} does not exist", cwd.display()));
    }
    let runtime = n(args, "max_runtime").or_else(|| n(args, "timeout")).map(|r| r.min(ex.max_runtime_limit as u64)).unwrap_or(ex.max_runtime as u64);
    let picked = match shell_pick::pick(command, shell) {
        Ok(p) => p,
        Err(e) => return err(&e),
    };
    let dialect = picked.dialect();
    let server = shell_pick::is_server(command);
    let background = b(args, "background");
    let max_chars = n(args, "max_output_chars").map(|v| v as usize).unwrap_or(exec_sessions::DEFAULT_MAX_OUTPUT_CHARS);
    let before = file_state::before_command(cx.reader);
    let spec = ExecSpec {
        command: picked.command,
        shell: picked.kind,
        cwd: PathBuf::from(crate::workspaces::clean_win_path(&cwd)),
        env: build_env(ex),
        max_runtime: if runtime == 0 { None } else { Some(Duration::from_secs(runtime)) },
        idle_timeout: ex.idle_timeout as u64,
        idle_terminate: ex.idle_action == "terminate",
        // Without it a program that asks something would wait for ever.
        keep_stdin: b(args, "stdin"),
        owner: cx.session_key.to_string(),
    };
    let (keeps_stdin, stands) = (spec.keep_stdin, spec.cwd.clone());
    let id = match mgr.start(spec).await {
        Ok(id) => id,
        Err(e) => return err(&e),
    };
    if keeps_stdin {
        // `cmd /k cd x` goes somewhere that is not followed.
        let low = command.to_lowercase();
        let cwd = command_risk::placed(command, dialect, Some(&stands)).1.filter(|_| !low.contains("/k") && !low.contains("-noexit"));
        exec_sessions::set_typing(&id, exec_sessions::Typing { command: command.to_string(), dialect, cwd, begun: String::new() });
    }
    let wait = n(args, "yield_time_ms").unwrap_or(match (background, server) {
        (true, false) => 1_500,
        (_, true) => 20_000,
        _ => exec_sessions::DEFAULT_YIELD_MS,
    });
    let woke = wait_for(cx, &id, wait.min(exec_sessions::MAX_YIELD_MS), None, server).await;
    if matches!(woke, Woke::Stopped) {
        let _ = mgr.terminate(&id).await;
        return err("the user stopped this command; it may have done part of its work");
    }
    let p = match mgr.collect(&id).await {
        Ok(p) => p,
        Err(e) => return err(&e),
    };
    let (changed, mut notes) = after_command(cx, &before);
    if let Some(n) = picked.note {
        notes.insert(0, n.to_string());
    }
    let mut r = result(&id, &p, command, dialect, max_chars, notes);
    r.touched = changed;
    if !p.done {
        r.output.push_str(&format!("\n{}", goes_on(&woke, cx, &id, server, p.elapsed_s)));
        if cx.wakes {
            report_when_done(cx.state.clone(), id);
        }
    }
    r
}

/// Files the conversation knows that the command changed (a formatter, a
/// generator): they count as the agent's own work from here on.
fn after_command(cx: &ToolCtx<'_>, before: &file_state::Snapshot) -> (Vec<PathBuf>, Vec<String>) {
    let changed = file_state::adopt(cx.reader, before);
    let mut notes = Vec::new();
    if !changed.is_empty() {
        let root = crate::workspaces::clean_win_path(Path::new(&cx.scope.project_path));
        let names: Vec<String> = changed.iter().take(8).map(|p| p.strip_prefix(&root).unwrap_or(p).to_string_lossy().replace('\\', "/")).collect();
        let more = changed.len().saturating_sub(names.len());
        notes.push(format!("files you know that this command changed: {}{}; read them again before editing", names.join(", "), if more > 0 { format!(" and {more} more") } else { String::new() }));
    }
    (changed, notes)
}

/// Run a trusted command (the user's own `!cmd`, a check) to completion.
pub async fn run_to_completion(mgr: &ExecSessionManager, cfg: &Config, cwd: &str, command: &str, timeout_secs: u64) -> (bool, String) {
    let picked = match shell_pick::pick(command, None) {
        Ok(p) => p,
        Err(e) => return (false, e),
    };
    let spec = ExecSpec {
        command: picked.command,
        shell: picked.kind,
        cwd: PathBuf::from(cwd),
        env: build_env(&cfg.tools.exec),
        max_runtime: Some(Duration::from_secs(timeout_secs.max(5))),
        idle_timeout: 0,
        idle_terminate: false,
        keep_stdin: false,
        owner: String::new(),
    };
    let id = match mgr.start(spec).await {
        Ok(id) => id,
        Err(e) => return (false, e),
    };
    match mgr.interact(&id, None, false, Wait::UntilExit((timeout_secs.max(5) + 5) * 1000)).await {
        Ok(p) => (p.done && p.exit_code == Some(0), format_poll(&id, &p, exec_sessions::MAX_OUTPUT_CHARS)),
        Err(e) => (false, e),
    }
}

pub fn exec_session_parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "session_id": { "type": "string", "description": "Session ID returned by exec." },
            "input": { "type": ["string", "null"], "description": "Text to send to stdin (end it with \\n)." },
            "close_stdin": { "type": "boolean", "description": "Close stdin after sending input." },
            "terminate": { "type": "boolean", "description": "End the command." },
            "wait_for": { "type": ["string", "null"], "description": "Return when this text appears in the output." },
            "until_exit": { "type": "boolean", "description": "Wait until the command ends (at most timeout_ms)." },
            "timeout_ms": { "type": ["integer", "null"], "description": "Longest wait: 5 s for a look at the output, 30 s for wait_for, 10 min for until_exit." },
            "max_output_chars": { "type": ["integer", "null"], "minimum": 1000, "maximum": exec_sessions::MAX_OUTPUT_CHARS, "description": "Characters of output to return (default 16000)." }
        },
        "required": ["session_id"]
    })
}

pub async fn exec_session(cx: &ToolCtx<'_>, args: &Value) -> ToolExecutionResult {
    let mgr = &cx.state.exec_sessions;
    let Some(id) = s(args, "session_id") else {
        return err("missing 'session_id'");
    };
    let max_chars = n(args, "max_output_chars").map(|v| v as usize).unwrap_or(exec_sessions::DEFAULT_MAX_OUTPUT_CHARS);
    if b(args, "terminate") {
        return match mgr.terminate(id).await {
            Ok(p) => ok(format_poll(id, &p, max_chars)),
            Err(e) => err(&e),
        };
    }
    let before = file_state::before_command(cx.reader);
    let input = args.get("input").and_then(Value::as_str);
    let close = b(args, "close_stdin");
    let typed = input.filter(|t| !t.is_empty()).and_then(|t| typed(id, t, cx.scope));
    if let Some(t) = &typed {
        // What a shell is told runs like any other command.
        let mut blocked = guard_text(cx.cfg, &t.text, &t.risk, matches!(t.reader, Reader::Shell { .. }), cx.approved).await;
        if let (None, Reader::Shell { dialect, here: true }) = (&blocked, t.reader) {
            blocked = boundary(cx.scope, &t.text, dialect, t.to.cwd.as_deref());
        }
        if let Some(why) = blocked {
            return ToolExecutionResult::error(why);
        }
    }
    if input.is_some() || close {
        // Send it; the wait below is the interruptible one.
        if let Err(e) = mgr.send(id, input, close).await {
            return err(&e);
        }
        if let Some(t) = typed {
            t.sent(id);
        }
    }
    let timeout = n(args, "timeout_ms");
    let needle = s(args, "wait_for");
    let ms = if b(args, "until_exit") {
        timeout.unwrap_or(exec_sessions::DEFAULT_UNTIL_EXIT_MS).min(exec_sessions::MAX_WAIT_MS)
    } else if needle.is_some() {
        timeout.unwrap_or(exec_sessions::DEFAULT_WAIT_FOR_MS).min(exec_sessions::MAX_WAIT_MS)
    } else {
        timeout.unwrap_or(if input.is_some() { 1_500 } else { exec_sessions::DEFAULT_POLL_MS }).min(exec_sessions::MAX_YIELD_MS)
    };
    let woke = wait_for(cx, id, ms, needle, false).await;
    match mgr.collect(id).await {
        Ok(p) => {
            let (changed, notes) = after_command(cx, &before);
            let mut r = result(id, &p, "", Dialect::PowerShell, max_chars, notes);
            r.touched = changed;
            if !p.done {
                match woke {
                    Woke::Message => r.output.push_str("\nThe user sent a message, so the wait ended early; the command goes on."),
                    Woke::Stopped => r.output.push_str("\nThe user pressed Stop; the command goes on in the background."),
                    _ if cx.wakes => r.output.push_str("\nYou will get a message when it ends; there is no need to look again."),
                    _ => {}
                }
            }
            r
        }
        Err(e) => err(&e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn guard(cfg: &Config, scope: &WorkspaceScope, c: &str) -> Option<String> {
        guard_command(cfg, scope, c, None, None, true).await
    }

    #[tokio::test]
    async fn guard_rules() {
        let mut cfg = Config::default();
        cfg.tools.restrict_to_workspace = true;
        let scope = WorkspaceScope::new(r"C:\ws", true);
        for c in ["rm -rf /", "dir; format c:", "Remove-Item C:\\ -Recurse -Force", "type ..\\secret.txt", "cat sub/../../x", "cd src && cat ../../a.txt", "curl http://169.254.169.254/latest", "curl http://192.168.1.1/", "echo x >> memory/history.jsonl"] {
            assert!(guard(&cfg, &scope, c).await.is_some(), "{c}");
        }
        for c in [
            "cargo fmt -- --format=x", "git log --format=%H", "cargo build --release", "cat sub/../a.txt", "curl http://localhost:8080/health", "Get-Process | Format-Table", "rm -rf node_modules", "git log main..HEAD", "(Invoke-WebRequest -UseBasicParsing http://localhost:3000).StatusCode", "echo $(curl -s http://localhost:3000)",
            "curl http://localhost:$PORT/health", "cd src && cat ../a.txt",
        ] {
            assert_eq!(guard(&cfg, &scope, c).await, None, "{c}");
        }
        // What cannot be undone needs somebody's yes.
        assert_eq!(guard(&cfg, &scope, "git reset --hard").await, None);
        assert!(guard_command(&cfg, &scope, "git reset --hard", None, None, false).await.unwrap().contains("nobody can be asked"));
        assert_eq!(guard_command(&cfg, &scope, "rm -rf target", None, None, false).await, None, "build output comes back");
        cfg.tools.exec.deny_patterns = vec![r"\bnpm\b".into()];
        assert!(guard(&cfg, &scope, "npm install").await.unwrap().contains("denyPatterns"));
        cfg.tools.exec.deny_patterns.clear();
        cfg.tools.exec.allow_patterns = vec![r"rm -rf src".into()];
        assert_eq!(guard_command(&cfg, &scope, "rm -rf src", None, None, false).await, None);
        assert!(guard(&cfg, &scope, "rm -rf src; rm -rf /").await.is_some());
        assert!(guard(&cfg, &scope, "ls").await.is_some());
    }

    /// A command that runs without being run.
    fn running(command: &str, dialect: Dialect, cwd: &str) -> String {
        let id = format!("exec-{}", uuid::Uuid::new_v4().simple());
        exec_sessions::set_typing(&id, exec_sessions::Typing { command: command.into(), dialect, cwd: Some(cwd.into()), begun: String::new() });
        id
    }

    #[test]
    fn what_is_typed_is_judged_where_the_shell_stands() {
        let scope = WorkspaceScope::new(r"C:\ws", true);
        let id = running("powershell", Dialect::PowerShell, r"C:\ws");
        let say = |t: &str| {
            let t = typed(&id, t, &scope).unwrap();
            let risk = t.risk.clone();
            t.sent(&id);
            risk
        };
        assert_eq!(say("Remove-Item dist -Recurse -Force\n"), Risk::Normal);
        say("cd D:\\photos\n");
        assert!(matches!(say("Remove-Item temp -Recurse -Force\n"), Risk::Dangerous(_)));
        say("cd C:\\ws\n");
        // A line in two pieces is one line.
        assert_eq!(say("Remove-Item s"), Risk::Normal);
        assert!(matches!(say("rc -Recurse -Force\n"), Risk::Dangerous(_)));
        assert_eq!(say("git status\n"), Risk::ReadOnly);
        assert!(typed("exec-none", "x", &scope).is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn typing_is_no_way_around_the_guard() {
        let root = std::env::temp_dir().join(format!("puni-typing-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        let mut cfg = Config::default();
        cfg.agents.defaults.workspace = root.to_string_lossy().into_owned();
        let state = AppState::new(cfg.clone(), crate::db::DbStore::open(&root.join("s.sqlite3")).unwrap());
        let scope = WorkspaceScope::new(&root.to_string_lossy(), true);
        let cx = |approved: bool| ToolCtx { state: &state, cfg: &cfg, scope: &scope, session_key: "websocket:t", chat_id: "t", reader: "t", cancel: None, wakes: false, approved };
        let started = exec(&cx(true), &json!({ "command": "cmd", "stdin": true, "yield_time_ms": 300 })).await.output;
        let id = started.split("session_id: ").nth(1).unwrap_or_else(|| panic!("{started}")).split_whitespace().next().unwrap().to_string();
        let say = |approved: bool, text: &str| {
            let (args, cx) = (json!({ "session_id": id, "input": text, "wait_for": "done", "timeout_ms": 30_000 }), cx(approved));
            async move { exec_session(&cx, &args).await }
        };
        let r = say(true, "rd /s /q %USERPROFILE%\n").await;
        assert!(r.is_error && r.output.contains("PUNI never runs this"), "{}", r.output);
        // (Everything in the folder for temporary files may go.)
        let r = say(false, "rd /s /q C:\\puni-not-there\n").await;
        assert!(r.is_error && r.output.contains("nobody can be asked"), "{}", r.output);
        let r = say(false, "type ..\\secret.txt\n").await;
        assert!(r.is_error && r.output.contains("outside the workspace"), "{}", r.output);
        let r = say(false, "echo done\n").await;
        assert!(!r.is_error && r.output.contains("done"), "{}", r.output);
        let r = say(true, "rd /s /q C:\\puni-not-there & echo done\n").await;
        assert!(!r.is_error && r.output.contains("done"), "somebody said yes: {}", r.output);
        let _ = state.exec_sessions.terminate(&id).await;
        assert!(exec_sessions::typing(&id).is_none());
        let _ = std::fs::remove_dir_all(root);
    }
}
