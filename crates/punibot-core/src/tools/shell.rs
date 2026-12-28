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
use crate::rules::Closed;
use crate::state::{AppState, WorkspaceScope};
use crate::workspaces::{path_is_within, resolve_command_folder};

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
    let cwd = working_dir.filter(|d| !d.trim().is_empty()).and_then(|d| resolve_command_folder(d, scope).ok()).unwrap_or_else(|| root.clone());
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
    let cwd = working_dir.filter(|d| !d.trim().is_empty()).and_then(|d| resolve_command_folder(d, scope).ok());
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

/// The tool's description: which shell runs what, and how long a call takes.
pub fn exec_description() -> String {
    describe(&super::shell_env::shells())
}

fn describe(have: &super::shell_env::Shells) -> String {
    let mut t = String::from("Run a command on the user's Windows PC. It starts in the project's folder: no cd needed, relative paths work. ");
    let power = if have.pwsh.is_some() { "PowerShell 7" } else { "Windows PowerShell 5.1" };
    if have.bash.is_some() {
        t.push_str(&format!(
            "Commands run in Git Bash: write normal Bash (&&, pipes, heredocs, curl, python -c '…') with forward slashes in paths (C:/x). A command in PowerShell syntax (cmdlets, $env:X) runs directly in {power}: do not wrap it in powershell -Command, and do not mix the two. "
        ));
    } else {
        t.push_str(&format!("Commands run in {power} (no Bash: no heredocs, head, grep, export). Put paths in single quotes, escape with a backtick (not a backslash), and write text with quotes to a file instead of passing it to a program. "));
    }
    t.push_str("What takes longer than yield_time_ms goes on in the background and you get a message when it ends: never poll, sleep or repeat it. Start a server in a call of its own, without & or nohup: it returns once it is up. Read, search and edit files with the file tools.");
    t
}

pub fn exec_parameters(ex: &ExecToolConfig) -> Value {
    json!({
        "type": "object",
        "properties": {
            "command": { "type": "string", "description": "The command. One call per independent command; chain steps that depend on each other." },
            "working_dir": { "type": "string", "description": "Another folder to run in (default: the project's folder)" },
            "background": { "type": "boolean", "description": "Do not wait: return after a moment and report when it ends" },
            "yield_time_ms": { "type": ["integer", "null"], "minimum": 0, "maximum": exec_sessions::MAX_YIELD_MS,
                "description": format!("How long to wait, in milliseconds (default {}). After that it goes on in the background; it is not killed", exec_sessions::DEFAULT_YIELD_MS) },
            "max_runtime": { "type": "integer", "minimum": 1, "maximum": ex.max_runtime_limit,
                "description": "Kill the command after this many seconds: only for one that may hang" },
            "shell": { "type": ["string", "null"], "description": "Only to force a shell: 'powershell', 'bash' or 'cmd'" },
            "stdin": { "type": "boolean", "description": "Keep stdin open, to type into the program with exec_session" },
            "max_output_chars": { "type": ["integer", "null"], "minimum": 1000, "maximum": exec_sessions::MAX_OUTPUT_CHARS,
                "description": "Output to return (default 16000); the rest is kept in a file" }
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
    /// Nobody knew it for a server, but it printed that it listens and has
    /// been quiet since.
    LooksUp,
    /// The user wrote meanwhile.
    Message,
    /// The user pressed Stop.
    Stopped,
}

/// The user has written while the turn works, and it has not read that yet.
pub(crate) fn user_waits(state: &AppState, chat_id: &str) -> bool {
    state.pending.lock().unwrap().get(chat_id).is_some_and(|v| v.iter().any(|i| i.origin == crate::agent::InputOrigin::User))
}

/// How long a command that said it is ready must be quiet to count as a server.
/// (Words alone do not make it one: `exec_sessions::Watch::is_up`.)
const QUIET: Duration = Duration::from_secs(5);

/// How long a command has run before a message of the user ends the wait for
/// it: he may have written while the model was still thinking, and then no
/// command of its reply would be waited for at all.
pub(crate) const HEARD_AFTER: Duration = Duration::from_secs(10);

/// A model that waits no longer than this wants the command in the background.
const NO_WAIT_MS: u64 = 2_000;

/// Nobody waits so little for a build or for tests, but for a server to start.
const SHORT_WAIT_MS: u64 = 15_000;

/// How long a command that has printed nothing must have done nothing either
/// before it is said to wait at a keyboard: a build behind `| tail` is silent
/// to its end.
const DOES_NOTHING: Duration = Duration::from_secs(30);

/// Whether a command nobody knew for a server is one that is up, at the end of
/// the `ms` the model wanted to wait; `quiet`: seconds since it last printed.
/// Tests start servers of their own, and some builds a daemon: after a longer
/// wait it also has to have said so.
fn is_up_by_now(watch: &exec_sessions::Watch, ms: u64, quiet: f64) -> bool {
    if ms <= SHORT_WAIT_MS {
        quiet >= 1.0 && (watch.serves() || watch.is_up())
    } else {
        quiet >= QUIET.as_secs_f64() && watch.is_up()
    }
}

/// A server that came up only after the wait for it is not ended by the general
/// limit either (`left`: seconds until then): shortly before, somebody looks.
fn spare_if_up(state: Arc<AppState>, id: String, left: f64) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs((left as u64).saturating_sub(5))).await;
        if state.exec_sessions.watch(&id).await.is_some_and(|w| w.is_up()) {
            state.exec_sessions.lift_limit(&id).await;
        }
    });
}

/// What a wait may end with, besides the end of the command.
#[derive(Clone, Copy, PartialEq)]
enum Expect<'a> {
    Nothing,
    Text(&'a str),
    /// A server: it is waited for until it is up.
    Server,
    /// Something nobody here knows; it may turn out to be a server.
    Anything,
}

/// Waits for a session; Stop ends the wait at once, a message from the user
/// when the command has had some time ([`HEARD_AFTER`]). `typed`: something was
/// typed into it just now, and its answer takes a moment.
async fn wait_for(cx: &ToolCtx<'_>, id: &str, ms: u64, expect: Expect<'_>, typed: bool) -> Woke {
    let Some(watch) = cx.state.exec_sessions.watch(id).await else { return Woke::Done };
    let begun = tokio::time::Instant::now();
    let deadline = begun + Duration::from_millis(ms);
    let heard = begun + HEARD_AFTER.saturating_sub(watch.age()).max(Duration::from_millis(if typed { 1_500 } else { 0 }));
    let stopped = || cx.cancel.is_some_and(|c| *c.borrow());
    loop {
        if watch.is_done() {
            return Woke::Done;
        }
        if stopped() {
            return Woke::Stopped;
        }
        if cx.wakes && tokio::time::Instant::now() >= heard && user_waits(cx.state, cx.chat_id) {
            return Woke::Message;
        }
        if matches!(expect, Expect::Text(n) if watch.output_has(|o| o.contains(n))) {
            return Woke::Ready;
        }
        if expect == Expect::Anything && watch.quiet_since_ready().is_some_and(|q| q >= QUIET) && watch.is_up() {
            return Woke::LooksUp;
        }
        // (`npm run build && npm start`: the build says such things too. One in a
        // container or in WSL has its port elsewhere: there an address counts,
        // once nothing has followed it for a while.)
        let far = || watch.quiet_since_ready().is_some_and(|q| q >= 2 * QUIET) && watch.output_has(shell_pick::says_serving);
        if expect == Expect::Server && watch.output_has(shell_pick::says_ready) && (watch.is_up() || far()) {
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

/// What a command looks like that waits at a keyboard nobody has: its console
/// is hidden, and what is read there (a password) comes from nowhere else.
/// `asks`: [`exec_sessions::Watch::asks`]. `quote`: the question may be shown.
fn at_keyboard(asks: &str, quote: bool) -> String {
    let seen = match asks {
        "" => "It has printed nothing at all".to_string(),
        q if quote => format!("Its output ends with a question, \"{q}\""),
        _ => "Its output ends with a question".to_string(),
    };
    format!("{seen}. If it waits for something typed at the keyboard (a password, a yes), nobody can type there: end it, and give the value another way (an option such as --yes, a variable, a file).")
}

/// What the model should know about a command that goes on. `asks`: it seems to
/// wait at a keyboard. `limit`: it is ended after so many seconds more, which
/// the model has not asked for.
fn goes_on(woke: &Woke, cx: &ToolCtx<'_>, id: &str, server: bool, waited: f64, asks: Option<String>, limit: Option<f64>) -> String {
    if matches!(woke, Woke::LooksUp) {
        return format!("It is listening and quiet now, so it looks like a server that is up; it keeps running. End it with exec_session: session_id {id}, terminate=true. If it is not a server, wait for it with until_exit=true.");
    }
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
    if let Some(s) = limit.filter(|_| !server) {
        t.push_str(&format!(" It is ended in {:.0} minutes at the latest; one that takes longer needs max_runtime.", (s / 60.0).max(1.0)));
    }
    // (Many builds say nothing for a while: only after a longer one that is worth a word.)
    if let Some(q) = asks.filter(|q| !server && (!q.is_empty() || matches!(woke, Woke::Time) && waited >= 60.0)) {
        t.push_str(&format!(" {}", at_keyboard(&q, cx.closed.is_none())));
    }
    t
}

/// Where a command may have found closed files: the project, the folder it
/// began in and those its line goes to.
fn places(cx: &ToolCtx<'_>, command: &str, dialect: Dialect, began: &Path) -> Vec<PathBuf> {
    let mut out = vec![PathBuf::from(&cx.scope.project_path), began.to_path_buf()];
    if cx.closed.is_some() {
        out.extend(command_risk::runs(command, dialect, Some(began)).into_iter().filter_map(|r| r.cwd));
        out.dedup();
    }
    out
}

/// [`places`] for a command that runs already. To be asked before its result is
/// taken: an ended one is forgotten then.
async fn places_of(cx: &ToolCtx<'_>, id: &str) -> Vec<PathBuf> {
    let mut out = vec![PathBuf::from(&cx.scope.project_path)];
    if cx.closed.is_none() {
        return out;
    }
    if let Some((command, began)) = cx.state.exec_sessions.begun(id).await {
        let dialect = shell_pick::pick(&command, None).map_or(Dialect::PowerShell, |p| p.dialect());
        out = places(cx, &command, dialect, &began);
    }
    // A shell that is typed into may have gone on.
    out.extend(exec_sessions::typing(id).and_then(|t| t.cwd));
    out
}

/// What a command printed, without what the owner's rules keep closed. While it
/// runs, a line that may be the beginning of such a text waits for its end.
async fn covered(mgr: &ExecSessionManager, closed: Option<&Arc<Closed>>, folders: Vec<PathBuf>, id: &str, mut p: Poll) -> Poll {
    let Some(c) = closed.filter(|_| !p.output.is_empty()).cloned() else { return p };
    if p.done {
        p.output = c.screened(std::mem::take(&mut p.output), folders, false).await;
        return p;
    }
    let text = std::mem::take(&mut p.output);
    let done = tokio::task::spawn_blocking(move || {
        let list: Vec<&Path> = folders.iter().map(PathBuf::as_path).collect();
        c.screen_running(&text, &list)
    });
    if let Ok((shown, held)) = done.await {
        p.output = shown;
        if !held.is_empty() {
            mgr.put_back(id, &held).await;
        }
    }
    p
}

/// When a command in the background seems to wait at a keyboard: so long it has
/// neither printed nor done anything.
#[derive(Clone, Copy)]
struct Stuck {
    after: Duration,
    /// Also when it has printed nothing at all.
    silent: bool,
}

/// Waits until a command looks like that; for ever when it is not to be told.
async fn stuck(watch: &exec_sessions::Watch, when: Option<Stuck>) -> String {
    let Some(s) = when else { return std::future::pending().await };
    loop {
        tokio::time::sleep(Duration::from_secs(5).min(s.after)).await;
        // (A server without a word waits for others, not for a key.)
        if let Some(q) = watch.asks().filter(|q| (s.silent || !q.is_empty()) && watch.idle() >= s.after && !watch.serves()) {
            return q;
        }
    }
}

/// Tells the model once that a command it waits for may never end.
async fn tell_stuck(state: &Arc<AppState>, id: &str, asks: &str, after: Duration, quote: bool) {
    let Some((owner, report)) = state.exec_sessions.whose(id).await else { return };
    let Some((command, _)) = state.exec_sessions.begun(id).await else { return };
    let command: String = command.lines().next().unwrap_or("").chars().take(200).collect();
    let text = format!(
        "[PUNI] A command in the background seems to wait for somebody at its keyboard (session_id {id}): `{command}`. For {} it has neither printed nor done anything. {} If it only takes its time, leave it alone: you still get a message when it ends.",
        if after.as_secs() >= 120 { format!("{} minutes", after.as_secs() / 60) } else { format!("{} seconds", after.as_secs()) },
        at_keyboard(asks, quote)
    );
    let first: String = command.chars().take(80).collect();
    match report {
        Report::Drop => {}
        Report::Hold => state.add_note(&owner, text),
        Report::Wake => {
            let shown = say!("A background command seems to wait for something typed at the keyboard: {first}", "Lệnh chạy nền có vẻ đang chờ gõ phím: {first}");
            let (state, input) = (state.clone(), crate::agent::TurnInput::background(crate::agent::InputOrigin::Command, shown, text));
            // (Beside the wait for its end: the turn this starts may take longer.)
            tokio::spawn(async move {
                crate::agent::deliver_background(&state, &owner, input).await;
            });
        }
    }
}

/// Gives the model the result of a command that ended in the background.
fn report_when_done(state: Arc<AppState>, id: String, closed: Option<Arc<Closed>>, folders: Vec<PathBuf>, when: Option<Stuck>) {
    tokio::spawn(async move {
        let Some(watch) = state.exec_sessions.watch(&id).await else { return };
        tokio::select! {
            _ = watch.done() => {}
            asks = stuck(&watch, when) => {
                tell_stuck(&state, &id, &asks, when.map_or(Duration::ZERO, |s| s.after), closed.is_none()).await;
                watch.done().await;
            }
        }
        // Whoever is waiting for it right now gets it first.
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        let Some(mut f) = state.exec_sessions.take_finished(&id).await else { return };
        f.poll = covered(&state.exec_sessions, closed.as_ref(), folders, &id, f.poll).await;
        let command: String = f.command.chars().take(400).collect();
        let how = end_of(&f.poll);
        let began_ms = chrono::Utc::now().timestamp_millis() - (f.poll.elapsed_s * 1000.0) as i64;
        let text = format!(
            "[Background command finished. This is an automatic message, not the user.]\nCommand: {command}\nsession_id: {id}\n{}",
            [format_poll(&id, &f.poll, 6_000)].into_iter().chain(f.poll.told.lines.iter().cloned()).collect::<Vec<_>>().join("\n\n")
        );
        let first: String = command.lines().next().unwrap_or("").chars().take(80).collect();
        let mut shown = if crate::island::ui_vi() { format!("Lệnh chạy nền đã xong: {first} ({how})") } else { format!("Background command finished: {first} ({how})") };
        // What was stopped or undone is for the owner, too.
        for n in &f.poll.told.notices {
            shown.push_str(&format!("\n{n}"));
        }
        match f.report {
            Report::Drop => {}
            Report::Hold => state.add_note_of(&f.owner, text, began_ms),
            Report::Wake => {
                let input = crate::agent::TurnInput { began_ms, ..crate::agent::TurnInput::background(crate::agent::InputOrigin::Command, shown, text) };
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
        if let Some(who) = shell_pick::cut_off(command, code, dialect, &p.output) {
            failed = false;
            let skipped = if command.split_once('|').is_some_and(|(_, rest)| rest.contains("&&")) { ", and what stands behind && did not run" } else { "" };
            out.push_str(&format!("\n({code}: {who} had read enough and cut this one off: not a failure, but it has not finished{skipped})"));
        } else if let Some(m) = shell_pick::exit_meaning(command, code, dialect, &p.output) {
            failed = false;
            if code != 0 {
                out.push_str(&format!("\n({m})"));
            }
        } else if shell_pick::perhaps_cut_off(command, code, dialect, &p.output) {
            out.push_str(&format!("\n({code}: | head had read enough and stopped reading, which may be all that went wrong; without it the exit code tells whether the program failed)"));
        }
    }
    for n in notes {
        out.push_str(&format!("\n({n})"));
    }
    ToolExecutionResult { is_error: failed, told: p.told.clone(), ..ok(out) }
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
        Some(wd) => match resolve_command_folder(wd, cx.scope) {
            Ok(p) if p.is_dir() => p,
            Ok(_) => return err(&format!("working_dir is not a directory: {wd}")),
            Err((_, m)) => return err(&format!("{m}{WORKSPACE_NOTE}")),
        },
        None => PathBuf::from(&cx.scope.project_path),
    };
    if !cwd.is_dir() {
        return err(&format!("the working directory {} does not exist", cwd.display()));
    }
    let mut picked = match shell_pick::pick(command, shell) {
        Ok(p) => p,
        Err(e) => return err(&e),
    };
    let dialect = picked.dialect();
    let server = shell_pick::is_server(command);
    if let Some(net) = cx.net.filter(|_| server) {
        net.serves();
    }
    // `server &`: in a session of its own it can be watched and stopped.
    let sent_away = if dialect == Dialect::Posix { shell_pick::detached(&picked.command) } else { None };
    // Where its output goes to a file, nobody sees that it is up.
    let unseen = sent_away.is_some() && command.contains('>');
    let background = b(args, "background") || sent_away.is_some();
    // A server, or what was sent to the background, runs until it is ended:
    // the general limit is for commands somebody waits for.
    let runtime = match n(args, "max_runtime") {
        Some(r) => r.min(ex.max_runtime_limit as u64),
        None if server || background => 0,
        None => ex.max_runtime as u64,
    };
    picked.command = sent_away.unwrap_or(picked.command);
    let max_chars = n(args, "max_output_chars").map(|v| v as usize).unwrap_or(exec_sessions::DEFAULT_MAX_OUTPUT_CHARS);
    let before = file_state::before_command(cx.reader);
    let mut env = build_env(ex);
    if let Some(c) = cx.closed {
        c.git_env(&cwd, &mut env);
    }
    let spec = ExecSpec {
        command: picked.command,
        shell: picked.kind,
        cwd: PathBuf::from(crate::workspaces::clean_win_path(&cwd)),
        env,
        max_runtime: if runtime == 0 { None } else { Some(Duration::from_secs(runtime)) },
        idle_timeout: ex.idle_timeout as u64,
        idle_terminate: ex.idle_action == "terminate",
        // Without it a program that asks something would wait for ever.
        keep_stdin: b(args, "stdin"),
        owner: cx.session_key.to_string(),
        net: cx.net.cloned(),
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
    let given = n(args, "yield_time_ms");
    let wait = given.unwrap_or(match (background, server) {
        _ if unseen => 3_000,
        (true, false) => 1_500,
        (_, true) => 20_000,
        _ => exec_sessions::DEFAULT_YIELD_MS,
    });
    let expect = match (server, given) {
        (true, _) => Expect::Server,
        (_, None) if !shell_pick::ends_by_itself(command) => Expect::Anything,
        _ => Expect::Nothing,
    };
    let woke = wait_for(cx, &id, wait.min(exec_sessions::MAX_YIELD_MS), expect, false).await;
    if matches!(woke, Woke::Stopped) {
        let told = mgr.terminate(&id).await.map(|p| p.told).unwrap_or_default();
        return ToolExecutionResult { told, ..err("the user stopped this command; it may have done part of its work") };
    }
    let p = match mgr.collect(&id).await {
        Ok(p) => p,
        Err(e) => return err(&e),
    };
    let folders = places(cx, command, dialect, &stands);
    let p = covered(mgr, cx.closed, folders.clone(), &id, p).await;
    let (changed, notes) = after_command(cx, &before);
    let mut r = result(&id, &p, command, dialect, max_chars, notes);
    r.touched = changed;
    if r.is_error {
        for hint in hints(&p.output, picked.note, &stands, ex) {
            r.output.push_str(&format!("\n({hint})"));
        }
    }
    if !p.done {
        // The wait had an end before anybody could tell a server from something
        // that takes its time. (Tests that hang are none, whatever they started.)
        let may_serve = !server && !background && !shell_pick::ends_by_itself(command);
        let up = match given.filter(|_| may_serve && matches!(woke, Woke::Time | Woke::Message)) {
            Some(ms) => mgr.watch(&id).await.is_some_and(|w| is_up_by_now(&w, ms, p.idle_s)),
            None => false,
        };
        let woke = if up { Woke::LooksUp } else { woke };
        if matches!(woke, Woke::LooksUp) {
            if let Some(net) = cx.net {
                net.serves();
            }
            // (The model is told that it keeps running.)
            if n(args, "max_runtime").is_none() {
                mgr.lift_limit(&id).await;
            }
        }
        // (With its stdin open it can be typed into.)
        let watch = if keeps_stdin { None } else { mgr.watch(&id).await };
        let asks = watch.and_then(|w| w.asks().filter(|q| !q.is_empty() || w.idle() >= DOES_NOTHING));
        let limit = p.remaining_s.filter(|_| n(args, "max_runtime").is_none());
        if let Some(left) = limit.filter(|_| may_serve && !matches!(woke, Woke::LooksUp)) {
            spare_if_up(cx.state.clone(), id.clone(), left);
        }
        r.output.push_str(&format!("\n{}", goes_on(&woke, cx, &id, server, p.elapsed_s, asks, limit)));
        // (A server, or what was sent to the background, runs beside what follows.)
        if !server && !background && !matches!(woke, Woke::LooksUp) && given.is_none_or(|ms| ms > NO_WAIT_MS) {
            r.goes_on = Some(id.clone());
        }
        if cx.wakes {
            // (One that was sent to the background, or only sleeps, may well say nothing.)
            let silent = !background && !command.to_lowercase().contains("sleep");
            let when = (ex.idle_timeout > 0 && !server && !keeps_stdin).then(|| Stuck { after: Duration::from_secs(ex.idle_timeout as u64), silent });
            // (Known before this call returns: the end of the turn may be near.)
            mgr.will_report(&id).await;
            report_when_done(cx.state.clone(), id, cx.closed.cloned(), folders, when);
        }
    }
    r
}

/// What may explain why a command failed: the shell PUNI chose and where it
/// ran, a variable that was kept from it, a Python that is not there.
fn hints(output: &str, shell: Option<&str>, folder: &Path, ex: &ExecToolConfig) -> Vec<String> {
    let mut out: Vec<String> = shell.map(|s| format!("ran in {s}, in {}", folder.to_string_lossy().replace('\\', "/"))).into_iter().collect();
    if let Some(name) = super::shell_env::withheld(ex).into_iter().find(|n| n.len() > 5 && output.contains(n.as_str())) {
        out.push(format!("{name} is set on this PC, but kept from commands; the user can allow it in tools.exec.allowedEnvKeys"));
    }
    if output.contains("Python was not found; run without arguments") {
        out.push(match super::shell_env::python3() {
            super::shell_env::Python3::Is(name) => format!("Python is installed; here it is called {name}, not python3"),
            _ => "Python is not installed on this PC".into(),
        });
    }
    out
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

/// Run a trusted command (the user's own `!cmd`) to completion; `net`: one that
/// is not the user's own, kept to the rules.
pub async fn run_to_completion(mgr: &ExecSessionManager, cfg: &Config, cwd: &str, command: &str, timeout_secs: u64, net: Option<Arc<crate::rules::net::Net>>) -> (bool, String) {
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
        net,
    };
    let id = match mgr.start(spec).await {
        Ok(id) => id,
        Err(e) => return (false, e),
    };
    match mgr.interact(&id, None, false, Wait::UntilExit((timeout_secs.max(5) + 5) * 1000)).await {
        Ok(p) => (
            p.done && p.exit_code == Some(0) && p.told.broke.is_empty(),
            [format_poll(&id, &p, exec_sessions::MAX_OUTPUT_CHARS)].into_iter().chain(p.told.lines).collect::<Vec<_>>().join("\n\n"),
        ),
        Err(e) => (false, e),
    }
}

pub fn exec_session_parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "session_id": { "type": "string", "description": "From exec" },
            "input": { "type": ["string", "null"], "description": "Text for its stdin (end it with \\n)" },
            "close_stdin": { "type": "boolean" },
            "terminate": { "type": "boolean" },
            "wait_for": { "type": ["string", "null"], "description": "Return when the output holds this text" },
            "until_exit": { "type": "boolean", "description": "Wait until it ends" },
            "timeout_ms": { "type": ["integer", "null"], "description": "Longest wait (default 5 s; 30 s with wait_for, 10 min with until_exit)" },
            "max_output_chars": { "type": ["integer", "null"], "minimum": 1000, "maximum": exec_sessions::MAX_OUTPUT_CHARS }
        },
        "required": []
    })
}

pub async fn exec_session(cx: &ToolCtx<'_>, args: &Value) -> ToolExecutionResult {
    let mgr = &cx.state.exec_sessions;
    let Some(id) = s(args, "session_id") else {
        return err("missing 'session_id'");
    };
    let max_chars = n(args, "max_output_chars").map(|v| v as usize).unwrap_or(exec_sessions::DEFAULT_MAX_OUTPUT_CHARS);
    if b(args, "terminate") {
        let folders = places_of(cx, id).await;
        return match mgr.terminate(id).await {
            Ok(p) => ToolExecutionResult { told: p.told.clone(), ..ok(format_poll(id, &covered(mgr, cx.closed, folders, id, p).await, max_chars)) },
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
    let mut unread = None;
    if input.is_some() || close {
        // Send it; the wait below is the interruptible one.
        match mgr.send(id, input, close).await {
            Ok(said) => unread = said,
            Err(e) => return err(&e),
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
    let woke = wait_for(cx, id, ms, needle.map_or(Expect::Nothing, Expect::Text), input.is_some_and(|t| !t.is_empty())).await;
    let folders = places_of(cx, id).await;
    match mgr.collect(id).await {
        Ok(p) => {
            let p = covered(mgr, cx.closed, folders, id, p).await;
            let (changed, notes) = after_command(cx, &before);
            let mut r = result(id, &p, "", Dialect::PowerShell, max_chars, notes);
            r.touched = changed;
            if let Some(said) = unread {
                r.output.push_str(&format!("\n({said})"));
            }
            if !p.done {
                if b(args, "until_exit") {
                    r.goes_on = Some(id.to_string());
                }
                match woke {
                    Woke::Message => r.output.push_str("\nThe user sent a message, so the wait ended early; the command goes on."),
                    Woke::Stopped => r.output.push_str("\nThe user pressed Stop; the command goes on in the background."),
                    _ if cx.wakes => r.output.push_str("\nYou will get a message when it ends; there is no need to look again."),
                    _ => {}
                }
                if let Some(q) = mgr.watch(id).await.and_then(|w| w.asks()).filter(|q| p.stdin_closed && !q.is_empty()) {
                    r.output.push_str(&format!("\n{}", at_keyboard(&q, cx.closed.is_none())));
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

    /// A chat in a folder of its own, to run commands in.
    struct Chat {
        root: PathBuf,
        cfg: Config,
        state: Arc<AppState>,
        scope: WorkspaceScope,
    }

    impl Chat {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("puni-exec-test-{}", uuid::Uuid::new_v4().simple()));
            std::fs::create_dir_all(&root).unwrap();
            let mut cfg = Config::default();
            cfg.agents.defaults.workspace = root.to_string_lossy().into_owned();
            let state = AppState::new(cfg.clone(), crate::db::DbStore::open(&root.join("s.sqlite3")).unwrap());
            Self { scope: WorkspaceScope::new(&root.to_string_lossy(), true), root, cfg, state }
        }

        async fn run(&self, args: Value) -> ToolExecutionResult {
            let cx = ToolCtx { state: &self.state, cfg: &self.cfg, scope: &self.scope, session_key: "websocket:t", chat_id: "t", reader: "t", cancel: None, wakes: false, approved: true, closed: None, net: None };
            if args.get("session_id").is_some() { exec_session(&cx, &args).await } else { exec(&cx, &args).await }
        }
    }

    impl Drop for Chat {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn session(output: &str) -> String {
        output.split("session_id: ").nth(1).unwrap_or_else(|| panic!("{output}")).split_whitespace().next().unwrap().to_string()
    }

    /// Over the share every Windows PC has of its own disk (administrators only).
    #[cfg(windows)]
    #[ignore = "needs \\\\localhost\\c$"]
    #[tokio::test]
    async fn a_command_runs_in_a_folder_of_the_network() {
        let c = Chat::new();
        let root = c.root.to_string_lossy().into_owned();
        let share = format!(r"\\localhost\{}${}", &root[..1], &root[2..]);
        std::fs::create_dir_all(c.root.join("sub")).unwrap();
        std::fs::write(c.root.join("sub").join("here.txt"), "x").unwrap();
        let scope = WorkspaceScope::new(&share, true);
        let cx = ToolCtx { state: &c.state, cfg: &c.cfg, scope: &scope, session_key: "websocket:t", chat_id: "t", reader: "t", cancel: None, wakes: false, approved: true, closed: None, net: None };
        for shell in ["powershell", "bash"] {
            let r = exec(&cx, &json!({ "command": "ls", "working_dir": "sub", "shell": shell })).await;
            assert!(!r.is_error && r.output.contains("here.txt"), "{shell}: {}", r.output);
        }
        let r = exec(&cx, &json!({ "command": "cd", "working_dir": "sub", "shell": "cmd" })).await;
        assert!(r.is_error && !r.output.contains(r"C:\Windows"), "{}", r.output);
    }

    #[tokio::test]
    async fn closed_files_of_the_folder_a_command_stands_in_are_known_later_too() {
        let c = Chat::new();
        let (own, other) = (c.root.join("own"), c.root.join("other"));
        std::fs::create_dir_all(&own).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join(".env"), "API_KEY=made-up-value-123\n").unwrap();
        let closed = Closed::of(&crate::rules::parse("## A\nCấm đọc: .env", "RULES.md")).unwrap();
        let scope = WorkspaceScope::new(&own.to_string_lossy(), false);
        let cx = ToolCtx { state: &c.state, cfg: &c.cfg, scope: &scope, session_key: "websocket:t", chat_id: "t", reader: "t", cancel: None, wakes: false, approved: true, closed: Some(&closed), net: None };
        // (Whether it may run at all is judged elsewhere.)
        for (then, dir) in [("Set-Location ..\\other; Get-Content .env", &own), ("Get-Content .env", &other)] {
            let begun = exec(&cx, &json!({ "command": format!("Start-Sleep -Milliseconds 900; {then}"), "working_dir": dir.to_string_lossy(), "yield_time_ms": 250 })).await.output;
            let out = exec_session(&cx, &json!({ "session_id": session(&begun), "until_exit": true })).await.output;
            assert!(out.contains("API_KEY=(left out: .env)"), "{then}: {out}");
        }
    }

    #[test]
    fn the_description_says_which_shell_runs_what() {
        let bash = super::super::shell_env::Shells { pwsh: None, bash: Some("bash.exe".into()) };
        let t = describe(&bash);
        assert!(t.contains("run in Git Bash") && t.contains("Windows PowerShell 5.1") && t.contains("no cd needed") && t.split_whitespace().count() <= 125, "{} {t}", t.split_whitespace().count());
        assert!(!describe(&Default::default()).contains("Git Bash"));
    }

    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_jobs_of_the_lab_run() {
        if super::super::shell_env::shells().bash.is_none() {
            return;
        }
        let c = Chat::new();
        std::fs::write(c.root.join("mayin.ini"), "a=1\r\n").unwrap();
        std::fs::write(c.root.join("check.mjs"), "").unwrap();
        let here = c.root.to_string_lossy().replace('\\', "/");
        let slash = format!("/{}{}", here[..1].to_lowercase(), &here[2..]);
        let (a, b, d, e, f, g) = tokio::join!(
            c.run(json!({ "command": format!("cd \"{here}\" && python -c \"print(\\\"hi\\\")\" && cat -A mayin.ini") })),
            c.run(json!({ "command": format!("cd \"{slash}\" && powershell -NoProfile -Command \"Compress-Archive -Path 'mayin*.ini' -DestinationPath 'a.zip' -Force; (Get-Item a.zip) | % {{ $_.Name }}\"") })),
            c.run(json!({ "command": "powershell -NoProfile -Command \"Add-Type -AssemblyName System.IO.Compression.FileSystem; \\$z='x'; 'entries: ' + \\$z.Length\"" })),
            c.run(json!({ "command": "node -e '\nconst q = \"?a=1\";\nconsole.log(\"http://localhost:3499/api/items\" + q)'" })),
            c.run(json!({ "command": "cat nothing.txt" })),
            c.run(json!({ "command": "Get-Item nothing.txt", "shell": "powershell" })),
        );
        assert!(!a.is_error && a.output.starts_with("hi\na=1^M$\n"), "{}", a.output);
        assert!(!b.is_error && b.output.starts_with("a.zip\n"), "{}", b.output);
        assert!(!d.is_error && d.output.starts_with("entries: 1\n"), "{}", d.output);
        assert!(!e.is_error && e.output.starts_with("http://localhost:3499/api/items?a=1\n"), "{}", e.output);
        assert!(f.is_error && f.output.contains(&format!("(ran in Git Bash, in {here})")), "{}", f.output);
        assert!(g.is_error && !g.output.contains("(ran in"), "the model chose it: {}", g.output);
        let r = c.run(json!({ "command": "rm check.mjs; ls" })).await;
        assert!(!r.is_error && !c.root.join("check.mjs").exists() && !r.output.contains("ran in"), "{}", r.output);
        // Switches of Windows programs, and a search without a match.
        let (a, b, d) = tokio::join!(c.run(json!({ "command": "echo a && findstr /n a mayin.ini" })), c.run(json!({ "command": "cmd /c \"echo hi\" | head -1" })), c.run(json!({ "command": "grep -rn nothere mayin.ini | head -5" })));
        let r = c.run(json!({ "command": "node -e 'console.log(process.argv[1])' /api/items && tree /A | tail -1 && cmd /c 'echo %OS%' | head -1" })).await;
        assert!(!r.is_error && r.output.starts_with("/api/items\n") && r.output.contains("\nWindows_NT\n"), "{}", r.output);
        assert!(a.output.starts_with("a\n1:a=1\n") && b.output.starts_with("hi\n") && !d.is_error && d.output.contains("(no output)") && d.output.contains("Exit code: 0"), "{} {} {}", a.output, b.output, d.output);
        // What stands behind `| head` runs as Bash has it, and a failure in
        // front of it still counts.
        let long = "seq 1 200000 > big.txt; ";
        let (a, b, d) = tokio::join!(
            c.run(json!({ "command": format!("{long}grep 1 big.txt | head -1 && echo NEXT; if grep 1 big.txt | head -1; then echo found; else echo no; fi") })),
            c.run(json!({ "command": "node -e 'console.log(1); process.exit(3)' | tail -1 && echo no" })),
            c.run(json!({ "command": "node -e 'console.log(\"1 failed\"); process.exit(1)' | grep failed" })),
        );
        assert!(!a.is_error && a.output.starts_with("1\nNEXT\n1\nfound\n"), "{}", a.output);
        assert!(b.is_error && b.output.starts_with("1\n") && b.output.contains("Exit code: 3"), "{}", b.output);
        assert!(d.is_error && !d.output.contains("nothing matched"), "{}", d.output);
        // A program that nobody listens to any more has not failed, one that
        // fails by itself has.
        let (a, b, d, e, f) = tokio::join!(
            c.run(json!({ "command": "python -c \"while True: print(1)\" | head -3 && echo NEXT" })),
            c.run(json!({ "command": "python -c \"open('a?b')\" | head -3" })),
            c.run(json!({ "command": "node -e 'console.log(1); process.exit(1)' | head -3" })),
            c.run(json!({ "command": "$l = cmd /c 'for /l %i in (1,0,2) do @echo x' | Select-Object -First 1; Write-Output $l", "shell": "powershell" })),
            c.run(json!({ "command": "cmd /c exit -1", "shell": "powershell" })),
        );
        assert!(!a.is_error && a.output.starts_with("1\n1\n1\n") && a.output.contains("had read enough") && a.output.contains("behind && did not run") && !a.output.contains("NEXT"), "{}", a.output);
        assert!(b.is_error && !b.output.contains("had read enough") && d.is_error && !d.output.contains("had read enough"), "{} {}", b.output, d.output);
        assert!(!e.is_error && e.output.starts_with("x\n") && e.output.contains("Select-Object -First had read enough"), "{}", e.output);
        assert!(f.is_error && f.output.contains("Exit code: -1"), "{}", f.output);
    }

    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn waiting_ends_without_ending_the_command() {
        if super::super::shell_env::shells().bash.is_none() {
            return;
        }
        let c = Chat::new();
        let slow = async {
            let r = c.run(json!({ "command": "sleep 6; echo later", "yield_time_ms": 2_500 })).await;
            assert!(r.goes_on.is_some(), "what follows it in the same reply may need it: {}", r.output);
            let _ = c.state.exec_sessions.terminate(&session(&r.output)).await;
            let r = c.run(json!({ "command": "sleep 3; echo done", "yield_time_ms": 500 })).await;
            assert!(r.output.contains("Process running") && r.output.contains("It is ended in 60 minutes at the latest"), "{}", r.output);
            let r = c.run(json!({ "session_id": session(&r.output), "until_exit": true })).await;
            assert!(r.output.contains("done") && r.output.contains("Exit code: 0"), "{}", r.output);
        };
        // A server sent to the background stays in a session.
        let away = async {
            let r = c.run(json!({ "command": "nohup ping -n 60 127.0.0.1 &" })).await;
            let id = session(&r.output);
            assert!(c.state.exec_sessions.list(None).await.to_string().contains(&id));
            assert!(c.run(json!({ "session_id": id, "terminate": true })).await.output.contains("terminated"));
        };
        // One nobody knew for a server, and those that only talk like it.
        let up = async {
            let r = c.run(json!({ "command": LISTENS, "shell": "powershell" })).await;
            assert!(r.output.contains("looks like a server"), "{}", r.output);
            let p = c.state.exec_sessions.terminate(&session(&r.output)).await.unwrap();
            assert!(p.remaining_s.is_none(), "the limit for commands somebody waits for does not end it");
        };
        // The same when the model has said how long it waits, and in words nobody
        // knows: what follows in the same reply, a request to it, may run.
        let given = async {
            let r = c.run(json!({ "command": LISTENS.replace("listening on http://localhost:1", "san sang"), "shell": "powershell", "yield_time_ms": 14_000 })).await;
            assert!(r.output.contains("looks like a server") && r.goes_on.is_none(), "{}", r.output);
            let p = c.state.exec_sessions.terminate(&session(&r.output)).await.unwrap();
            assert!(p.remaining_s.is_none());
        };
        let talks = async {
            let r = c.run(json!({ "command": "for i in 1 2 3 4 5 6 7; do echo \"localhost:$i\"; sleep 1; done; exit 3" })).await;
            assert!(r.output.contains("Exit code: 3"), "{}", r.output);
        };
        let tests = async {
            let r = c.run(json!({ "command": "echo 'Compiled successfully, testing http://localhost:5432'; sleep 7; echo '2 failed'; exit 3" })).await;
            assert!(r.output.contains("2 failed") && r.output.contains("Exit code: 3"), "{}", r.output);
        };
        // The line is over when what it asks the server has been answered.
        let asks = async {
            let r = c.run(json!({ "command": format!("powershell.exe -NoProfile -Command \"{}\" & sleep 8; echo answer; kill %1", LISTENS.replace('$', "\\$")) })).await;
            assert!(r.output.contains("answer") && !r.output.contains("looks like a server"), "{}", r.output);
        };
        tokio::join!(slow, away, up, given, talks, tests, asks);
    }

    /// Tests that bring their server along are over when they are; a line that
    /// only waits for its servers is not.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tests_with_a_server_are_waited_for_but_not_two_servers() {
        if super::super::shell_env::shells().bash.is_none() {
            return;
        }
        let c = Chat::new();
        let listens = LISTENS.replace('$', "\\$");
        std::fs::write(c.root.join("test.sh"), format!("powershell.exe -NoProfile -Command \"{}\"\necho '2 failed'\nexit 3\n", listens.replace("Sleep 60", "Sleep 8"))).unwrap();
        let tests = async {
            let r = c.run(json!({ "command": "bash test.sh" })).await;
            assert!(r.output.contains("2 failed") && r.output.contains("Exit code: 3"), "{}", r.output);
        };
        let two = async {
            let r = c.run(json!({ "command": format!("sleep 60 & powershell.exe -NoProfile -Command \"{listens}\" & wait") })).await;
            assert!(r.output.contains("looks like a server"), "{}", r.output);
            let _ = c.state.exec_sessions.terminate(&session(&r.output)).await;
        };
        tokio::join!(tests, two);
    }

    #[cfg(windows)]
    const LISTENS: &str = "$l = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback, 0); $l.Start(); 'listening on http://localhost:1'; Start-Sleep 60";

    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_server_that_comes_up_after_the_wait_is_not_ended_either() {
        let mut c = Chat::new();
        c.cfg.tools.exec.max_runtime = 24;
        let r = c.run(json!({ "command": LISTENS, "shell": "powershell", "yield_time_ms": 1 })).await;
        assert!(r.output.contains("It is ended in 1 minutes at the latest"), "{}", r.output);
        let id = session(&r.output);
        let mut lifted = false;
        for _ in 0..300 {
            let p = c.state.exec_sessions.collect(&id).await.unwrap();
            assert!(!p.done, "{}", p.output);
            lifted = p.remaining_s.is_none();
            if lifted {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(lifted);
        let _ = c.state.exec_sessions.terminate(&id).await;
    }

    /// What only computes prints nothing, reads nothing and writes nothing, and
    /// is at work all the same; a server without a word waits for others.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn silent_work_is_not_taken_for_waiting() {
        let c = Chat::new();
        let told = async |name: &str, command: &str, secs: u64| {
            let begun = c.root.join(name);
            let r = c.run(json!({ "command": command.replace("BEGUN", &format!("Set-Content '{}' x", begun.display())), "shell": "powershell", "yield_time_ms": 1 })).await;
            let id = session(&r.output);
            // (PowerShell takes its time to start, and that is not looked at.)
            for _ in 0..600 {
                if begun.exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            let watch = c.state.exec_sessions.watch(&id).await.unwrap();
            let when = Some(Stuck { after: Duration::from_secs(4), silent: true });
            let told = tokio::time::timeout(Duration::from_secs(secs), stuck(&watch, when)).await.is_ok();
            let _ = c.state.exec_sessions.terminate(&id).await;
            told
        };
        let server = LISTENS.replace("'listening on http://localhost:1'", "BEGUN");
        let (waits, computes, serves) = tokio::join!(told("a", "BEGUN; Start-Sleep 90", 40), told("b", "BEGUN; while ($true) { }", 11), told("c", &server, 11));
        assert!(waits && !computes && !serves, "{waits} {computes} {serves}");
    }

    /// Its console is hidden: whoever reads a password there waits for ever.
    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_question_nobody_can_answer_is_told() {
        let c = Chat::new();
        let begin = async |stdin: bool| {
            let r = c.run(json!({ "command": "[Console]::Write('Enter host password for user abc:'); Start-Sleep -Seconds 90", "shell": "powershell", "stdin": stdin, "yield_time_ms": 250 })).await;
            let id = session(&r.output);
            // (PowerShell takes its time to start.)
            let watch = c.state.exec_sessions.watch(&id).await.unwrap();
            for _ in 0..300 {
                if watch.asks().is_some_and(|q| !q.is_empty()) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            (c.run(json!({ "session_id": id, "timeout_ms": 100 })).await.output, id)
        };
        let (closed, id) = begin(false).await;
        assert!(closed.contains("Its output ends with a question, \"Enter host password for user abc:\"") && closed.contains("nobody can type there"), "{closed}");
        let _ = c.state.exec_sessions.terminate(&id).await;
        // One whose stdin is open can be typed into.
        let (open, id) = begin(true).await;
        assert!(!open.contains("nobody can type there"), "{open}");
        let _ = c.state.exec_sessions.terminate(&id).await;
        // Without a word: only said once it has taken a while.
        let cx = ToolCtx { state: &c.state, cfg: &c.cfg, scope: &c.scope, session_key: "websocket:t", chat_id: "t", reader: "t", cancel: None, wakes: true, approved: true, closed: None, net: None };
        let said = |waited: f64| goes_on(&Woke::Time, &cx, "exec-1", false, waited, Some(String::new()), None);
        assert!(said(120.0).contains("It has printed nothing at all. ") && !said(20.0).contains("nothing at all"), "{}", said(120.0));
    }

    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn git_does_not_wait_for_an_editor() {
        let c = Chat::new();
        let git = "git init -q . && git config core.editor 'sleep 60' && git -c user.name=a -c user.email=a@b commit -q --allow-empty -m one && git -c user.name=a -c user.email=a@b commit -q --amend --allow-empty";
        let r = c.run(json!({ "command": git, "yield_time_ms": 40_000 })).await;
        assert!(r.output.contains("Exit code: 0"), "{}", r.output);
    }

    #[test]
    fn a_failure_is_explained() {
        std::env::set_var("PUNI_TEST_SHOP_API_KEY", "x");
        let ex = ExecToolConfig::default();
        let h = hints("KeyError: 'PUNI_TEST_SHOP_API_KEY'", Some("Git Bash"), Path::new(r"C:\a b"), &ex);
        assert_eq!(h[0], "ran in Git Bash, in C:/a b");
        assert!(h[1].contains("PUNI_TEST_SHOP_API_KEY is set on this PC") && h[1].contains("allowedEnvKeys"), "{h:?}");
        assert!(hints("boom", None, Path::new("C:/"), &ex).is_empty());
        assert!(hints("Python was not found; run without arguments to install", None, Path::new("C:/"), &ex)[0].starts_with("Python is "));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn typing_is_no_way_around_the_guard() {
        let root = std::env::temp_dir().join(format!("puni-typing-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        let mut cfg = Config::default();
        cfg.agents.defaults.workspace = root.to_string_lossy().into_owned();
        let state = AppState::new(cfg.clone(), crate::db::DbStore::open(&root.join("s.sqlite3")).unwrap());
        let scope = WorkspaceScope::new(&root.to_string_lossy(), true);
        let cx = |approved: bool| ToolCtx { state: &state, cfg: &cfg, scope: &scope, session_key: "websocket:t", chat_id: "t", reader: "t", cancel: None, wakes: false, approved, closed: None, net: None };
        // A program that reads nothing keeps a long text waiting, and nobody else.
        let deaf = exec(&cx(true), &json!({ "command": "ping -n 30 127.0.0.1", "stdin": true, "yield_time_ms": 300 })).await.output;
        let id = deaf.split("session_id: ").nth(1).and_then(|r| r.split_whitespace().next()).unwrap_or_else(|| panic!("{deaf}")).to_string();
        let text = "x".repeat(200_000);
        let long = json!({ "session_id": id, "input": text, "timeout_ms": 200 });
        let (context, other) = (cx(true), cx(true));
        let began = std::time::Instant::now();
        let (typed, beside) = tokio::join!(exec_session(&context, &long), async {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let r = exec(&other, &json!({ "command": "echo beside" })).await.output;
            (r, began.elapsed())
        });
        assert!(typed.output.contains("has not read all of that text"), "{}", typed.output);
        assert!(beside.0.contains("beside") && beside.1.as_secs() < 5, "{beside:?}");
        let ended = exec_session(&cx(true), &json!({ "session_id": id, "terminate": true })).await.output;
        assert!(began.elapsed().as_secs() < 20, "{ended}");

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
