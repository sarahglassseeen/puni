//! Shell sessions behind the `exec`, `exec_session` and `list_exec_sessions`
//! tools. `exec` starts a session and waits for it; a command that takes
//! longer keeps going in the background and reports back when it ends. Each
//! process tree lives in a Job Object, so terminate and timeouts kill
//! grandchildren too. A program that was opened (`Start-Process notepad`)
//! outlives a command that ended by itself.

use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Mutex, Notify};

use crate::coding::command_risk::Dialect;
use crate::tools::output;
use crate::tools::shell_env::decode_output;

/// How long `exec` waits before a command moves to the background.
pub const DEFAULT_YIELD_MS: u64 = 120_000;
pub const MAX_YIELD_MS: u64 = 600_000;
/// A look at a session that is still running.
pub const DEFAULT_POLL_MS: u64 = 5_000;
pub const DEFAULT_WAIT_FOR_MS: u64 = 30_000;
pub const DEFAULT_UNTIL_EXIT_MS: u64 = 600_000;
pub const MAX_WAIT_MS: u64 = 1_800_000;
pub const DEFAULT_MAX_OUTPUT_CHARS: usize = 16_000;
pub const MAX_OUTPUT_CHARS: usize = 50_000;
/// Unread output kept per session; older text is dropped (and counted).
const MAX_PENDING_CHARS: usize = 2_000_000;
/// CreateProcess takes 32,767 characters; longer commands go through a file.
const MAX_COMMAND_LINE: usize = 24_000;

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ShellKind {
    /// Windows PowerShell 5.1.
    PowerShell,
    /// PowerShell 7 or newer.
    Pwsh(PathBuf),
    Cmd,
    /// Git for Windows' bash.
    Bash(PathBuf),
}

impl ShellKind {
    pub fn label(&self) -> &'static str {
        match self {
            ShellKind::PowerShell => "Windows PowerShell 5.1",
            ShellKind::Pwsh(_) => "PowerShell 7",
            ShellKind::Cmd => "cmd.exe",
            ShellKind::Bash(_) => "Git Bash",
        }
    }
}

pub struct ExecSpec {
    pub command: String,
    pub shell: ShellKind,
    pub cwd: PathBuf,
    /// Full environment for the child (the parent's is cleared).
    pub env: Vec<(String, String)>,
    /// Hard runtime limit; `None` = unlimited.
    pub max_runtime: Option<Duration>,
    /// Seconds of output silence that count as idle; 0 disables.
    pub idle_timeout: u64,
    pub idle_terminate: bool,
    pub keep_stdin: bool,
    /// The session (chat) the command belongs to; empty for the user's own.
    pub owner: String,
}

#[derive(Default)]
struct Output {
    pending: String,
    dropped: usize,
    last_output: Option<Instant>,
    /// It has printed what servers print when they are up.
    ready: bool,
}

#[derive(Default, Clone)]
struct Finish {
    exit_code: Option<i32>,
    reason: String, // exit | max_runtime | idle_timeout | terminated | execution_error
}

struct Session {
    command: String,
    cwd: String,
    owner: String,
    started: Instant,
    max_runtime: Option<Duration>,
    idle_timeout: u64,
    out: Arc<std::sync::Mutex<Output>>,
    finish: Arc<std::sync::Mutex<Option<Finish>>>,
    changed: Arc<Notify>,
    stdin: Option<tokio::process::ChildStdin>,
    kill: Arc<Notify>,
    /// What happens with the result when nobody collects it.
    report: Report,
    /// A task waits for the end and reports it.
    reported: bool,
}

/// What to do when a background command ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Report {
    /// Tell the model at once (a new turn when the chat is idle).
    Wake,
    /// The user stopped the turn: tell it with their next message.
    Hold,
    /// The chat started over: nobody wants to know.
    Drop,
}

pub struct Poll {
    pub output: String,
    pub dropped_chars: usize,
    pub done: bool,
    pub exit_code: Option<i32>,
    pub reason: String,
    pub elapsed_s: f64,
    pub remaining_s: Option<f64>,
    pub idle_s: f64,
    pub idle_timeout: u64,
    pub stdin_closed: bool,
}

/// A background command that ended before anybody collected its result.
pub struct Finished {
    pub command: String,
    pub owner: String,
    pub report: Report,
    pub poll: Poll,
}

/// What is known of a running command, to judge what is typed into it.
#[derive(Debug, Clone)]
pub struct Typing {
    /// As the model wrote it.
    pub command: String,
    pub dialect: Dialect,
    /// Where a shell in it stands by now; `None` when that cannot be told.
    pub cwd: Option<PathBuf>,
    /// The line that was begun and not sent off yet.
    pub begun: String,
}

/// By session id. Not in the manager: whether a call needs a question is
/// decided where nothing can be waited for.
static TYPING: std::sync::Mutex<BTreeMap<String, Typing>> = std::sync::Mutex::new(BTreeMap::new());

pub fn typing(id: &str) -> Option<Typing> {
    TYPING.lock().unwrap_or_else(|p| p.into_inner()).get(id).cloned()
}

pub fn set_typing(id: &str, t: Typing) {
    TYPING.lock().unwrap_or_else(|p| p.into_inner()).insert(id.to_string(), t);
}

#[derive(Default)]
pub struct ExecSessionManager {
    sessions: Mutex<HashMap<String, Session>>,
    /// The last sessions that are gone: id → what became of them.
    gone: std::sync::Mutex<VecDeque<(String, String)>>,
}

/// How long to wait before returning.
pub enum Wait {
    /// Return after this many ms, or earlier when the process exits.
    Yield(u64),
    /// Return when `text` appears in new output, the process exits, or `ms` pass.
    For(String, u64),
    /// Return when the process exits or `ms` pass.
    UntilExit(u64),
}

/// To wait for a session without holding the manager.
#[derive(Clone)]
pub struct Watch {
    out: Arc<std::sync::Mutex<Output>>,
    finish: Arc<std::sync::Mutex<Option<Finish>>>,
    changed: Arc<Notify>,
}

impl Watch {
    pub fn is_done(&self) -> bool {
        self.finish.lock().map(|f| f.is_some()).unwrap_or(true)
    }

    /// Whether unread output satisfies `f`.
    pub fn output_has(&self, f: impl Fn(&str) -> bool) -> bool {
        self.out.lock().map(|o| f(&o.pending)).unwrap_or(false)
    }

    /// Waits for new output or the end, at most until `until`.
    pub async fn change(&self, until: tokio::time::Instant) {
        let notified = self.changed.notified();
        if self.is_done() {
            return;
        }
        // A missed wake-up costs at most this long.
        let soon = tokio::time::Instant::now() + Duration::from_millis(500);
        let _ = tokio::time::timeout_at(until.min(soon), notified).await;
    }

    pub async fn done(&self) {
        while !self.is_done() {
            self.change(tokio::time::Instant::now() + Duration::from_secs(3600)).await;
        }
    }
}

/// Reports the true result of a PowerShell command. Left to itself, 5.1 says
/// 0 for `cargo check; Write-Output done` on broken code, 1 for every failing
/// program whatever its code, and 1 for a program that worked but wrote to
/// stderr under `2>&1`. (`__t`: the state of a rewritten `&&` chain.)
const POWERSHELL_END: &str = "$__q=$?; if($LASTEXITCODE){exit $LASTEXITCODE}; if($__t -eq $false){exit 1}; if(-not $__q -and -not ($null -ne $LASTEXITCODE -and $Error.Count -and $Error[0].FullyQualifiedErrorId -like 'NativeCommandError*')){exit 1}";
const POWERSHELL_START: &str = "$OutputEncoding = [Console]::OutputEncoding = [Console]::InputEncoding = New-Object System.Text.UTF8Encoding $false; $ProgressPreference = 'SilentlyContinue'";

/// The program and its arguments; the last one of `cmd.exe` must not be quoted.
fn wrap_command(spec: &ExecSpec) -> std::io::Result<(PathBuf, Vec<String>, Option<String>)> {
    let script_file = |ext: &str, text: &str| -> std::io::Result<String> {
        let dir = std::env::temp_dir().join("puni-exec");
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{}.{ext}", uuid::Uuid::new_v4().simple()));
        std::fs::write(&path, text)?;
        Ok(path.to_string_lossy().into_owned())
    };
    Ok(match &spec.shell {
        ShellKind::PowerShell | ShellKind::Pwsh(_) => {
            let program = match &spec.shell {
                ShellKind::Pwsh(p) => p.clone(),
                _ => PathBuf::from("powershell.exe"),
            };
            let script = format!("{POWERSHELL_START}\n{}\n{POWERSHELL_END}", spec.command);
            let script = if script.len() > MAX_COMMAND_LINE {
                let file = script_file("ps1", &format!("\u{feff}{}", spec.command))?;
                format!("{POWERSHELL_START}\n. '{}'\n{POWERSHELL_END}", file.replace('\'', "''"))
            } else {
                script
            };
            (program, vec!["-NoLogo".into(), "-NoProfile".into(), "-NonInteractive".into(), "-ExecutionPolicy".into(), "Bypass".into(), "-Command".into(), script], None)
        }
        ShellKind::Cmd => {
            let body = if spec.command.len() > 7_000 { format!("\"{}\"", script_file("cmd", &format!("@echo off\r\n{}", spec.command.replace("\r\n", "\n").replace('\n', "\r\n")))?) } else { spec.command.replace(['\r', '\n'], " ") };
            (PathBuf::from("cmd.exe"), Vec::new(), Some(format!("/D /S /C \"chcp 65001>nul & {body}\"")))
        }
        ShellKind::Bash(path) => {
            // A failed test run stays failed behind `| tail`.
            let script = format!("set -o pipefail\n{}", spec.command.replace("\r\n", "\n"));
            let args = if script.len() > MAX_COMMAND_LINE { vec![script_file("sh", &script)?.replace('\\', "/")] } else { vec!["-c".into(), script] };
            (path.clone(), args, None)
        }
    })
}

/// Text of the bytes read so far: whole lines, plus the start of the next
/// one as far as its characters are complete.
fn take_text(carry: &mut Vec<u8>, end: bool) -> String {
    let mut out = String::new();
    if let Some(last) = carry.iter().rposition(|b| *b == b'\n') {
        for line in carry[..=last].split_inclusive(|b| *b == b'\n') {
            out.push_str(&decode_output(line));
        }
        carry.drain(..=last);
    }
    let valid = match std::str::from_utf8(carry) {
        Err(e) if e.error_len().is_none() && !end => e.valid_up_to(),
        _ => carry.len(),
    };
    let rest: Vec<u8> = carry.drain(..valid).collect();
    out.push_str(&decode_output(&rest));
    out
}

impl ExecSessionManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn start(&self, spec: ExecSpec) -> Result<String, String> {
        let (program, args, raw) = wrap_command(&spec).map_err(|e| format!("Could not prepare the command: {e}"))?;
        let mut cmd = tokio::process::Command::new(program);
        cmd.args(&args);
        #[cfg(windows)]
        if let Some(raw) = &raw {
            cmd.raw_arg(raw);
        }
        #[cfg(not(windows))]
        let _ = &raw;
        cmd.current_dir(&spec.cwd)
            .env_clear()
            .envs(spec.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .stdin(if spec.keep_stdin { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if matches!(spec.shell, ShellKind::Bash(_)) {
            cmd.env("LANG", "C.UTF-8").env("LC_ALL", "C.UTF-8");
        }
        crate::proc::hide(&mut cmd);
        let mut child = cmd.spawn().map_err(|e| format!("Failed starting {}: {e}", spec.shell.label()))?;
        let job = crate::proc::Job::assign(&child);
        let stdin = child.stdin.take();
        let out = Arc::new(std::sync::Mutex::new(Output { last_output: Some(Instant::now()), ..Default::default() }));
        let finish = Arc::new(std::sync::Mutex::new(None::<Finish>));
        let changed = Arc::new(Notify::new());
        let kill = Arc::new(Notify::new());

        let mut readers = Vec::new();
        for pipe in [child.stdout.take().map(|p| Box::new(p) as Box<dyn tokio::io::AsyncRead + Unpin + Send>), child.stderr.take().map(|p| Box::new(p) as Box<_>)].into_iter().flatten() {
            let out = out.clone();
            let changed = changed.clone();
            let finish = finish.clone();
            readers.push(tokio::spawn(async move {
                let mut pipe = pipe;
                let mut buf = vec![0u8; 16_384];
                let mut carry: Vec<u8> = Vec::new();
                loop {
                    let n = match pipe.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    // A program the command opened goes on talking: it is
                    // listened to (or it may stumble), but nobody reads it.
                    if finish.lock().is_ok_and(|f| f.is_some()) {
                        continue;
                    }
                    carry.extend_from_slice(&buf[..n]);
                    let text = take_text(&mut carry, false);
                    if let Ok(mut o) = out.lock() {
                        o.ready = o.ready || crate::tools::shell_pick::says_ready(&text);
                        o.pending.push_str(&text);
                        o.last_output = Some(Instant::now());
                        if o.pending.len() > MAX_PENDING_CHARS {
                            let mut cut = o.pending.len() - MAX_PENDING_CHARS;
                            while !o.pending.is_char_boundary(cut) {
                                cut += 1;
                            }
                            o.dropped += o.pending[..cut].chars().count();
                            o.pending.drain(..cut);
                        }
                    }
                    changed.notify_waiters();
                }
                if !carry.is_empty() {
                    if let Ok(mut o) = out.lock() {
                        o.pending.push_str(&take_text(&mut carry, true));
                    }
                }
            }));
        }

        // Monitor: exit, terminate, hard runtime, idle.
        {
            let (out, finish, changed, kill) = (out.clone(), finish.clone(), changed.clone(), kill.clone());
            let deadline = spec.max_runtime.map(|d| tokio::time::Instant::now() + d);
            let (idle, idle_terminate) = (spec.idle_timeout, spec.idle_terminate);
            tokio::spawn(async move {
                let kill_tree = |job: &Option<crate::proc::Job>| {
                    if let Some(j) = job {
                        j.terminate();
                    }
                };
                let reason;
                let mut code = None;
                loop {
                    let tick = tokio::time::sleep(Duration::from_millis(500));
                    let runtime = async {
                        match deadline {
                            Some(d) => tokio::time::sleep_until(d).await,
                            None => std::future::pending::<()>().await,
                        }
                    };
                    tokio::select! {
                        st = child.wait() => {
                            code = st.ok().and_then(|s| s.code());
                            reason = "exit";
                            break;
                        }
                        _ = kill.notified() => {
                            kill_tree(&job);
                            let _ = child.kill().await;
                            reason = "terminated";
                            break;
                        }
                        _ = runtime => {
                            kill_tree(&job);
                            let _ = child.kill().await;
                            reason = "max_runtime";
                            break;
                        }
                        _ = tick => {
                            if idle > 0 && idle_terminate {
                                let silent = out.lock().ok().and_then(|o| o.last_output).map(|t| t.elapsed().as_secs()).unwrap_or(0);
                                if silent >= idle {
                                    kill_tree(&job);
                                    let _ = child.kill().await;
                                    reason = "idle_timeout";
                                    break;
                                }
                            }
                        }
                    }
                }
                // Let the readers drain; a grandchild may still hold the pipes,
                // so end it after a grace period. What the command opened in a
                // window of its own stays: `notepad` holds them, too.
                let drained = tokio::time::timeout(Duration::from_secs(2), futures_util::future::join_all(readers)).await.is_ok();
                if let Some(job) = job {
                    if reason == "exit" && (drained || job.has_window_program()) {
                        job.release();
                    } else {
                        job.terminate();
                    }
                }
                if let Ok(mut f) = finish.lock() {
                    *f = Some(Finish { exit_code: code, reason: reason.to_string() });
                }
                changed.notify_waiters();
            });
        }

        let id = format!("exec-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        self.sessions.lock().await.insert(
            id.clone(),
            Session {
                command: spec.command.clone(),
                cwd: spec.cwd.to_string_lossy().trim_start_matches(r"\\?\").to_string(),
                owner: spec.owner,
                started: Instant::now(),
                max_runtime: spec.max_runtime,
                idle_timeout: spec.idle_timeout,
                out,
                finish,
                changed,
                stdin,
                kill,
                report: Report::Wake,
                reported: false,
            },
        );
        Ok(id)
    }

    pub async fn watch(&self, id: &str) -> Option<Watch> {
        self.sessions.lock().await.get(id).map(|s| Watch { out: s.out.clone(), finish: s.finish.clone(), changed: s.changed.clone() })
    }

    fn unknown(&self, id: &str) -> String {
        let gone = self.gone.lock().unwrap_or_else(|p| p.into_inner());
        match gone.iter().find(|(g, _)| g == id) {
            Some((_, what)) => format!("Session {id} is over: {what}. Its result was given already."),
            None => format!("Unknown exec session '{id}'. Use list_exec_sessions to see active sessions."),
        }
    }

    /// Writes to a session's stdin, and closes it when asked to.
    pub async fn send(&self, id: &str, input: Option<&str>, close: bool) -> Result<(), String> {
        let mut sessions = self.sessions.lock().await;
        let Some(s) = sessions.get_mut(id) else { return Err(self.unknown(id)) };
        if let Some(text) = input {
            let stdin = s.stdin.as_mut().ok_or("stdin is closed for this session (start the command again with stdin=true to type into it)")?;
            stdin.write_all(text.as_bytes()).await.map_err(|e| format!("Failed writing to stdin: {e}"))?;
            let _ = stdin.flush().await;
        }
        if close {
            s.stdin = None;
        }
        Ok(())
    }

    /// Optionally write stdin, wait, then return new output. A finished
    /// session is removed once its final output has been returned.
    pub async fn interact(&self, id: &str, input: Option<&str>, close_stdin: bool, wait: Wait) -> Result<Poll, String> {
        self.send(id, input, close_stdin).await?;
        let Some(watch) = self.watch(id).await else { return Err(self.unknown(id)) };
        let (ms, needle) = match &wait {
            Wait::Yield(ms) | Wait::UntilExit(ms) => (*ms, None),
            Wait::For(t, ms) => (*ms, Some(t.clone())),
        };
        let deadline = tokio::time::Instant::now() + Duration::from_millis(ms);
        while !watch.is_done() && tokio::time::Instant::now() < deadline {
            if needle.as_ref().is_some_and(|n| watch.output_has(|o| o.contains(n.as_str()))) {
                break;
            }
            watch.change(deadline).await;
        }
        self.collect(id).await
    }

    /// The output since the last look, and how the command stands.
    pub async fn collect(&self, id: &str) -> Result<Poll, String> {
        let mut sessions = self.sessions.lock().await;
        let Some(s) = sessions.get(id) else { return Err(self.unknown(id)) };
        let poll = poll_of(s)?;
        if poll.done {
            let what = end_of(&poll);
            sessions.remove(id);
            self.remember_gone(id, what);
        }
        Ok(poll)
    }

    fn remember_gone(&self, id: &str, what: String) {
        TYPING.lock().unwrap_or_else(|p| p.into_inner()).remove(id);
        let mut gone = self.gone.lock().unwrap_or_else(|p| p.into_inner());
        gone.push_back((id.to_string(), what));
        while gone.len() > 50 {
            gone.pop_front();
        }
    }

    /// Takes a session that ended and whose result nobody collected.
    pub async fn take_finished(&self, id: &str) -> Option<Finished> {
        let mut sessions = self.sessions.lock().await;
        let s = sessions.get(id)?;
        if !s.finish.lock().map(|f| f.is_some()).unwrap_or(true) {
            return None;
        }
        let poll = poll_of(s).ok()?;
        let s = sessions.remove(id)?;
        self.remember_gone(id, end_of(&poll));
        Some(Finished { command: s.command, owner: s.owner, report: s.report, poll })
    }

    /// Changes what happens when the commands of a chat end.
    pub async fn set_report(&self, owner: &str, report: Report) {
        for s in self.sessions.lock().await.values_mut().filter(|s| s.owner == owner && s.report != Report::Drop) {
            s.report = report;
        }
    }

    /// Somebody tells the chat when this session ends.
    pub async fn will_report(&self, id: &str) {
        if let Some(s) = self.sessions.lock().await.get_mut(id) {
            s.reported = true;
        }
    }

    /// A command of this chat still runs whose end will be reported: not a
    /// server, which never ends by itself.
    pub async fn working_for(&self, owner: &str) -> bool {
        self.sessions.lock().await.values().any(|s| {
            s.owner == owner
                && s.reported
                && s.report == Report::Wake
                && s.finish.lock().is_ok_and(|f| f.is_none())
                && !crate::tools::shell_pick::is_server(&s.command)
                && !s.out.lock().is_ok_and(|o| o.ready)
        })
    }

    pub async fn terminate(&self, id: &str) -> Result<Poll, String> {
        {
            let sessions = self.sessions.lock().await;
            let Some(s) = sessions.get(id) else { return Err(self.unknown(id)) };
            s.kill.notify_one();
        }
        self.interact(id, None, false, Wait::UntilExit(5_000)).await
    }

    /// The sessions of `owner` (of everyone for `None`).
    pub async fn list(&self, owner: Option<&str>) -> Value {
        let sessions = self.sessions.lock().await;
        let mut rows: Vec<(Instant, Value)> = sessions
            .iter()
            .filter(|(_, s)| owner.is_none_or(|o| s.owner == o))
            .map(|(id, s)| {
                let fin = s.finish.lock().ok().and_then(|f| f.clone());
                (
                    s.started,
                    json!({
                        "session_id": id,
                        "command": s.command.chars().take(300).collect::<String>(),
                        "cwd": s.cwd,
                        "running": fin.is_none(),
                        "exit_code": fin.and_then(|f| f.exit_code),
                        "elapsed_s": (s.started.elapsed().as_secs_f64() * 10.0).round() / 10.0,
                    }),
                )
            })
            .collect();
        rows.sort_by_key(|r| r.0);
        json!({ "sessions": rows.into_iter().map(|r| r.1).collect::<Vec<_>>() })
    }

    /// Kill every session (app shutdown).
    pub async fn shutdown(&self) {
        for s in self.sessions.lock().await.values() {
            s.kill.notify_one();
        }
    }
}

fn poll_of(s: &Session) -> Result<Poll, String> {
    let fin = s.finish.lock().ok().and_then(|f| f.clone());
    let (pending, dropped, idle_s) = {
        let mut o = s.out.lock().map_err(|_| "output lock poisoned")?;
        let idle_s = o.last_output.map(|t| t.elapsed().as_secs_f64()).unwrap_or(0.0);
        (std::mem::take(&mut o.pending), std::mem::replace(&mut o.dropped, 0), idle_s)
    };
    let elapsed = s.started.elapsed();
    Ok(Poll {
        output: output::tidy(&pending).trim_end().trim_start_matches('\n').to_string(),
        dropped_chars: dropped,
        done: fin.is_some(),
        exit_code: fin.as_ref().and_then(|f| f.exit_code),
        reason: fin.map(|f| f.reason).unwrap_or_default(),
        elapsed_s: elapsed.as_secs_f64(),
        remaining_s: s.max_runtime.map(|m| m.saturating_sub(elapsed).as_secs_f64()),
        idle_s,
        idle_timeout: s.idle_timeout,
        stdin_closed: s.stdin.is_none(),
    })
}

/// "exit code 0", "it was terminated" …
pub fn end_of(p: &Poll) -> String {
    match (p.reason.as_str(), p.exit_code) {
        ("max_runtime", _) => "it was ended at its time limit".into(),
        ("idle_timeout", _) => "it was ended because it printed nothing for too long".into(),
        ("terminated", _) => "it was terminated".into(),
        (_, Some(c)) => format!("exit code {c}"),
        _ => "it ended".into(),
    }
}

pub fn format_poll(id: &str, p: &Poll, max_chars: usize) -> String {
    let mut parts: Vec<String> = Vec::new();
    if p.dropped_chars > 0 {
        parts.push(format!("({} characters at the beginning were dropped)", p.dropped_chars));
    }
    if !p.output.is_empty() {
        // Errors and totals come last: a failed command shows more of its end.
        let failed = p.done && p.exit_code != Some(0);
        parts.push(output::fit(&p.output, max_chars.clamp(1_000, MAX_OUTPUT_CHARS), if failed { 0.3 } else { 0.45 }));
    } else if p.done {
        parts.push("(no output)".into());
    }
    match p.reason.as_str() {
        "max_runtime" => parts.push("Error: Command timed out; session was terminated. Reason: max_runtime.".into()),
        "idle_timeout" => parts.push("Error: Output silence limit reached; session was terminated. Reason: idle_timeout.".into()),
        "terminated" => parts.push("Session terminated. Reason: terminated.".into()),
        _ => {}
    }
    if p.done {
        match p.exit_code {
            Some(c) => parts.push(format!("Exit code: {c}")),
            None if p.reason == "exit" => parts.push("Exit code: unknown".into()),
            None => {}
        }
    } else {
        parts.push(format!("Process running. session_id: {id}"));
        if p.idle_timeout > 0 && p.idle_s >= p.idle_timeout as f64 {
            parts.push(format!("Output silent for {:.0}s; this does not prove a stall.", p.idle_s));
        }
        if let Some(r) = p.remaining_s.filter(|r| *r < 600.0) {
            parts.push(format!("Runtime remaining: {r:.0}s"));
        }
    }
    parts.push(format!("Elapsed: {:.1}s", p.elapsed_s));
    parts.join("\n")
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    fn spec(cmd: &str) -> ExecSpec {
        with(cmd, ShellKind::PowerShell)
    }

    fn with(cmd: &str, shell: ShellKind) -> ExecSpec {
        ExecSpec {
            command: cmd.into(),
            shell,
            cwd: std::env::temp_dir(),
            env: std::env::vars().collect(),
            max_runtime: Some(Duration::from_secs(60)),
            idle_timeout: 0,
            idle_terminate: false,
            keep_stdin: true,
            owner: "t".into(),
        }
    }

    async fn run(m: &ExecSessionManager, s: ExecSpec) -> Poll {
        let id = m.start(s).await.unwrap();
        m.interact(&id, None, true, Wait::UntilExit(40_000)).await.unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn yield_then_poll_and_terminate() {
        let m = ExecSessionManager::new();
        let id = m.start(spec("Write-Output 'xin chào'; Start-Sleep -Seconds 1; Write-Output done")).await.unwrap();
        let p = m.interact(&id, None, false, Wait::Yield(200)).await.unwrap();
        assert!(!p.done);
        let p = m.interact(&id, None, false, Wait::UntilExit(20_000)).await.unwrap();
        assert!(p.done, "{}", format_poll(&id, &p, 10_000));
        assert_eq!(p.exit_code, Some(0));
        assert!(m.interact(&id, None, false, Wait::Yield(1)).await.err().unwrap().contains("is over: exit code 0"));
        // Unicode survived and the first poll's output may already be taken.
        let id2 = m.start(spec("Start-Sleep -Seconds 30")).await.unwrap();
        let p = m.terminate(&id2).await.unwrap();
        assert!(p.done && p.reason == "terminated", "{}", format_poll(&id2, &p, 10_000));
        assert!(m.list(None).await["sessions"].as_array().unwrap().is_empty());

        let id3 = m.start(spec("$l = [Console]::In.ReadLine(); Write-Output \"got $l\"")).await.unwrap();
        let p = m.interact(&id3, Some("hello\n"), true, Wait::UntilExit(20_000)).await.unwrap();
        assert!(p.output.contains("got hello"), "{}", format_poll(&id3, &p, 10_000));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn powershell_tells_the_true_exit_code() {
        let m = ExecSessionManager::new();
        let chain = crate::tools::shell_pick::chains_for_ps51;
        let cases: Vec<(String, i32)> = vec![
            ("cmd /c exit 7".into(), 7),
            ("cmd /c exit 7; Write-Output done".into(), 7),
            ("cmd /c 'echo warn 1>&2 & exit 0' 2>&1".into(), 0),
            ("cmd /c 'echo warn 1>&2 & exit 3' 2>&1 | Select-Object -Last 5".into(), 3),
            ("Get-Item C:\\nope".into(), 1),
            ("cmd /c exit 0 # comment".into(), 0),
            ("exit 5".into(), 5),
            ("Write-Output hi".into(), 0),
            ("cmd /c exit 0; Get-Item C:\\nope".into(), 1),
            (chain("cmd /c exit 0 && cmd /c exit 4 && cmd /c exit 9"), 4),
            (chain("cmd /c exit 3 || Write-Output saved"), 0),
            (chain("cmd /c 'echo warn 1>&2 & exit 0' 2>&1 && Write-Output next"), 0),
            (chain("Get-Item C:\\nope && Write-Output no"), 1),
            (chain("cmd /c exit 2 && Write-Output no; Write-Output after"), 2),
            (chain("Get-Item C:\\nope -ErrorAction SilentlyContinue && Write-Output no; Write-Output after"), 0),
        ];
        let runs = cases.iter().map(|(c, _)| run(&m, spec(c)));
        let got = futures_util::future::join_all(runs).await;
        for ((c, want), p) in cases.iter().zip(&got) {
            assert_eq!(p.exit_code, Some(*want), "{c}\n{}", p.output);
        }
        assert!(got[10].output.contains("saved") && got[11].output.contains("next") && got[13].output.contains("after") && !got[13].output.contains("no\n"), "{}", got[13].output);
        // A command longer than a command line.
        let long = format!("$t = @'\n{}\n'@\nWrite-Output $t.Length; cmd /c exit 6", "x".repeat(40_000));
        let p = run(&m, spec(&long)).await;
        assert_eq!((p.exit_code, p.output.trim()), (Some(6), "40000"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn other_shells() {
        let m = ExecSessionManager::new();
        let p = run(&m, with("echo \"a b\" & exit /b 3", ShellKind::Cmd)).await;
        assert_eq!((p.output.trim(), p.exit_code), ("\"a b\"", Some(3)));
        if let Some(bash) = crate::tools::shell_env::shells().bash {
            let b = || ShellKind::Bash(bash.clone());
            let p = run(&m, with("cat <<'EOF' | head -1\nxin chào \"bạn\"\nhai\nEOF", b())).await;
            assert_eq!((p.output.trim(), p.exit_code), ("xin chào \"bạn\"", Some(0)));
            let p = run(&m, with("(echo fail; exit 4) | tail -5", b())).await;
            assert_eq!((p.output.trim(), p.exit_code), ("fail", Some(4)), "the failure is not hidden by tail");
            let p = run(&m, with("false && echo no || echo yes", b())).await;
            assert_eq!(p.output.trim(), "yes");
        }
    }

    /// A window program without a window, which answers as long as it lives.
    struct Opened(PathBuf);

    impl Opened {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("puni-opened-{}", uuid::Uuid::new_v4().simple()));
            std::fs::create_dir_all(&dir).unwrap();
            let ask = "Set f = CreateObject(\"Scripting.FileSystemObject\")\r\nhere = f.GetParentFolderName(WScript.ScriptFullName)\r\nf.CreateTextFile(here & \"\\up\").Close\r\nFor i = 1 To 400\r\nWScript.Sleep 50\r\nIf f.FileExists(here & \"\\ask\") Then\r\nf.CreateTextFile(here & \"\\alive\").Close\r\nWScript.Quit\r\nEnd If\r\nNext\r\n";
            std::fs::write(dir.join("o.vbs"), ask).unwrap();
            Self(dir)
        }

        fn script(&self) -> String {
            self.0.join("o.vbs").to_string_lossy().into_owned()
        }

        async fn appears(&self, name: &str, tries: u32) -> bool {
            for _ in 0..tries {
                if self.0.join(name).exists() {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            false
        }

        async fn alive(&self) -> bool {
            std::fs::write(self.0.join("ask"), "").unwrap();
            self.appears("alive", 40).await
        }
    }

    impl Drop for Opened {
        fn drop(&mut self) {
            let _ = std::fs::write(self.0.join("ask"), "");
            std::thread::sleep(Duration::from_millis(150));
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn what_a_command_opened_outlives_it_but_not_its_end_by_force() {
        let m = ExecSessionManager::new();
        // Without the command's pipes, and (opened directly) with them.
        let (a, b) = (Opened::new(), Opened::new());
        let start = format!("Start-Process wscript -ArgumentList '//B','{}'", a.script());
        let (pa, pb) = tokio::join!(run(&m, spec(&start)), run(&m, with(&format!("start \"\" wscript //B \"{}\"", b.script()), ShellKind::Cmd)));
        assert_eq!((pa.exit_code, pb.exit_code), (Some(0), Some(0)), "{} {}", pa.output, pb.output);
        assert!(pb.elapsed_s < 8.0, "the opened program does not hold the result up: {}", pb.elapsed_s);
        assert!(a.appears("up", 100).await && b.appears("up", 100).await);
        let (alive_a, alive_b) = tokio::join!(a.alive(), b.alive());
        assert!(alive_a && alive_b, "{alive_a} {alive_b}");
        // Stop ends all of it.
        let c = Opened::new();
        let id = m.start(spec(&format!("Start-Process wscript -ArgumentList '//B','{}'; Start-Sleep -Seconds 30", c.script()))).await.unwrap();
        assert!(c.appears("up", 300).await);
        assert_eq!(m.terminate(&id).await.unwrap().reason, "terminated");
        assert!(!c.alive().await);
        // So does a time limit.
        let d = Opened::new();
        let mut limited = spec(&format!("Start-Process wscript -ArgumentList '//B','{}'; Start-Sleep -Seconds 30", d.script()));
        limited.max_runtime = Some(Duration::from_secs(6));
        assert_eq!(run(&m, limited).await.reason, "max_runtime");
        assert!(d.0.join("up").exists() && !d.alive().await);
        // A console program left behind with the pipes is ended, as before.
        let p = run(&m, with("start /b ping -n 30 127.0.0.1", ShellKind::Cmd)).await;
        assert!(p.done && p.elapsed_s < 10.0, "{}", p.elapsed_s);
    }

    #[test]
    fn text_is_decoded_line_by_line() {
        let mut c = "xin ch".as_bytes().to_vec();
        c.extend([0xC3]); // the first half of "à"
        assert_eq!(take_text(&mut c, false), "xin ch");
        c.extend([0xA0, b'o', b'\n']);
        assert_eq!(take_text(&mut c, false), "ào\n");
        assert!(c.is_empty());
    }
}
