//! Approval mode (`tools.coding.approval`): asks the user before the agent
//! runs shell commands, changes files or hands work to a coding CLI. Modes,
//! as in aizen and Claude Code:
//!
//! - `auto` (default): no questions, except for what cannot be undone
//!   (`git reset --hard`, deleting source folders, PUNI's own settings …).
//! - `smart`: commands that only look (`git status`, `ls`, `cargo check` …)
//!   and file edits (they have checkpoints, see `/rewind`) run; other shell
//!   commands, `coding_agent` and MCP calls that change something ask.
//! - `ask`: every shell command, file change, `coding_agent` and MCP call asks.
//!
//! "Allow for this chat" covers what was asked, not the whole tool: for a
//! command its beginning (`cargo test`, `npm run build`), never for programs
//! that run anything they are given (python, node, powershell). Text typed into
//! a running shell is judged like a command, text for another program asked
//! about per program.
//!
//! Turns of a local chat ask: those the user started, and those the end of
//! his background command or helper started, which go on with his work.
//! Channel chats and scheduled work (cron, triggers, the heartbeat) have nobody
//! to ask: they run as in `auto`, and what cannot be undone is refused there.
//! The question is an `approval_request` event; the GUI answers with
//! [`answer`]. Without an answer in 10 minutes ([`NOBODY_ANSWERED`]), or when
//! the turn is stopped, the call is denied. Whoever did not answer is away:
//! what has to be asked is refused at once then, until he writes again
//! (`turn_tools::Host::is_away`).

use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::oneshot;

use super::command_risk::{self, Reader, Risk};
use crate::config::ExecToolConfig;
use crate::state::WorkspaceScope;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Once,
    /// Allow this (see [`Waiting::remember`]) for the rest of the chat.
    Session,
    Deny,
}

struct Pending {
    chat_id: String,
    view: Waiting,
    tx: oneshot::Sender<Answer>,
}

/// A question as the GUI shows it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Waiting {
    pub id: String,
    pub tool: String,
    /// What the call will do, in one line (or the whole command).
    pub summary: String,
    /// Why it is asked although the mode asks little: what would be lost
    /// ("deletes a folder"), or a whole sentence when a rule of the owner wants
    /// it. That one begins with a capital letter.
    pub why: String,
    /// What "allow for this chat" would cover ("cargo test"); empty when this
    /// has to be asked every time.
    pub remember: String,
    /// File tools: what they change, as the lines of a diff.
    pub detail: String,
}

static PENDING: Mutex<Option<HashMap<String, Pending>>> = Mutex::new(None);

/// Answers a pending question (from the GUI). Returns false when it is gone.
pub fn answer(id: &str, a: Answer) -> bool {
    let p = PENDING.lock().unwrap().as_mut().and_then(|m| m.remove(id));
    p.is_some_and(|p| p.tx.send(a).is_ok())
}

/// Questions waiting in a chat, oldest first.
pub fn pending(chat_id: &str) -> Vec<Waiting> {
    let guard = PENDING.lock().unwrap();
    let mut v: Vec<Waiting> = guard.as_ref().map(|m| m.values().filter(|p| p.chat_id == chat_id).map(|p| p.view.clone()).collect()).unwrap_or_default();
    v.sort_by(|a, b| a.id.cmp(&b.id));
    v
}

/// Questions waiting across all chats as `(chat_id, view)`, oldest first.
pub fn all_pending() -> Vec<(String, Waiting)> {
    let guard = PENDING.lock().unwrap_or_else(|p| p.into_inner());
    let mut v: Vec<(String, Waiting)> = guard
        .as_ref()
        .map(|m| m.values().map(|p| (p.chat_id.clone(), p.view.clone())).collect())
        .unwrap_or_default();
    v.sort_by(|a, b| a.1.id.cmp(&b.1.id));
    v
}

/// The chat id owning a pending approval request, if it is still waiting.
pub fn chat_of(id: &str) -> Option<String> {
    PENDING.lock().unwrap_or_else(|p| p.into_inner()).as_ref()?.get(id).map(|p| p.chat_id.clone())
}

/// Tools that change things.
fn gated(tool: &str) -> bool {
    matches!(tool, "exec" | "write_file" | "edit_file" | "apply_patch" | "coding_agent" | "call_tool" | "run_cli_app") || tool.starts_with("mcp_")
}

fn is_file_tool(tool: &str) -> bool {
    matches!(tool, "write_file" | "edit_file" | "apply_patch")
}

/// A shell command that only looks (see [`command_risk`]), in the shell it asks for.
pub fn is_read_only_command(cmd: &str, shell: Option<&str>) -> bool {
    let dialect = crate::tools::shell_pick::pick(cmd, shell).map(|p| p.dialect()).unwrap_or(command_risk::Dialect::PowerShell);
    command_risk::classify(cmd, dialect, None) == Risk::ReadOnly
}

/// Files whose change reaches beyond the task: they decide what runs later,
/// who may sign in, or how PUNI itself behaves.
pub fn protected_path(path: &Path) -> Option<&'static str> {
    // (`\\localhost\C$\…` and a short name are the same file.)
    let clean = crate::workspaces::clean_win_path(&crate::rules::real_path(path)).replace('/', "\\").to_lowercase();
    let data = crate::workspaces::clean_win_path(&crate::config::data_dir()).replace('/', "\\").to_lowercase();
    if let Some(rest) = clean.strip_prefix(&data).and_then(|r| r.strip_prefix('\\')) {
        // (The copies PUNI keeps of config.json may become the settings again.
        // The devices of PUNI Remote may command it, and a program in `crew` or
        // `facade` is started by it: `crew::candidate_dirs`.)
        let settings = rest == "desktop.json" || rest.starts_with("config.") && rest.ends_with(".json");
        if settings || ["auth", "plugin-data", "remote", "crew", "facade"].iter().any(|d| rest.strip_prefix(d).is_some_and(|r| r.is_empty() || r.starts_with('\\'))) {
            return Some("changes PUNI's own settings or sign-ins");
        }
        // The owner's rules and which project rules they approved: changed in Settings only.
        if rest == "rules.md" || rest == "rules-trust.json" || rest == "rules-held.md" {
            return Some("changes the owner's rules");
        }
    }
    let name = clean.rsplit('\\').next().unwrap_or("");
    if clean.contains("\\.git\\") {
        return Some("changes Git's own files (hooks there run by themselves)");
    }
    if clean.contains("\\.ssh\\") || clean.contains("\\.aws\\") || clean.contains("\\.gnupg\\") || clean.contains("\\.kube\\") {
        return Some("changes keys or sign-in files");
    }
    if clean.contains("\\start menu\\programs\\startup\\") || name == "profile.ps1" || name.ends_with("_profile.ps1") || matches!(name, ".bashrc" | ".bash_profile" | ".profile" | ".zshrc" | ".gitconfig") {
        return Some("changes what runs by itself at sign-in or in every shell");
    }
    let windir = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into()).to_lowercase();
    if clean.starts_with(&format!("{windir}\\")) {
        return Some("changes a file of Windows");
    }
    None
}

/// What a call is judged by.
pub struct Gate<'a> {
    pub mode: &'a str,
    pub scope: &'a WorkspaceScope,
    pub exec: &'a ExecToolConfig,
    /// The user is there and can answer.
    pub can_ask: bool,
    /// What was allowed for this chat (session metadata `approved_tools`).
    pub allowed: &'a [String],
    /// The MCP server says this tool only reads.
    pub mcp_reads: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    Run,
    Ask {
        why: String,
        /// What to remember when the user allows it for the chat.
        remember: Vec<String>,
    },
    /// The tool result to give instead.
    Refuse(String),
}

const EXEC: &str = "exec: ";
/// Every command that only looks, whatever it is.
pub const LOOKING: &str = "commands that only look";
pub const FILES: &str = "file changes";
/// Text typed into one running command: "typing into psql db (exec-1a2b3c4d)".
pub const TYPING: &str = "typing into ";

/// The beginnings of commands among what was allowed.
fn commands_in(allowed: &[String]) -> Vec<String> {
    allowed.iter().filter_map(|a| a.strip_prefix(EXEC).map(str::to_string)).collect()
}

/// Whether a call may run, has to be asked, or is refused.
pub fn decide(g: &Gate, tool: &str, args: &Value) -> Decision {
    // The check of a scheduled job is a command, tried at once and run ever after.
    if let Some(check) = args.get("check").filter(|c| tool == "cron" && c.as_str().is_some_and(|c| !c.trim().is_empty())) {
        return decide(g, "exec", &serde_json::json!({ "command": check }));
    }
    let ask = |why: String, remember: Vec<String>| {
        if g.can_ask {
            Decision::Ask { why, remember }
        } else {
            Decision::Run
        }
    };
    let final_ask = |why: &str| {
        if g.can_ask {
            Decision::Ask { why: why.to_string(), remember: Vec::new() }
        } else {
            Decision::Refuse(format!("Error: refused: it {why}, and nobody can be asked here. Find a way that can be undone, or tell the user what to do."))
        }
    };
    if tool == "exec" {
        let s = |k: &str| args.get(k).and_then(Value::as_str);
        let command = s("command").unwrap_or("");
        // A command that would change PUNI's settings, sign-ins or the owner's
        // rules, as the file tools would: asked, or refused where nobody can be.
        if !is_read_only_command(command, s("shell")) {
            let dialect = crate::tools::shell_pick::pick(command, s("shell")).map(|p| p.dialect()).unwrap_or(command_risk::Dialect::PowerShell);
            let cwd = s("working_dir").filter(|d| !d.trim().is_empty()).and_then(|d| crate::workspaces::resolve_scoped_path(d.trim(), g.scope).ok()).unwrap_or_else(|| std::path::PathBuf::from(&g.scope.project_path));
            let touched = command_risk::touched_paths(command, dialect, Some(&cwd));
            // A wildcard also stands for what it matches: `<data>/*.json`.
            let until = std::time::Instant::now() + super::command_files::LOOK;
            let mut each = touched.iter().flat_map(|p| {
                let itself = p.to_string_lossy().contains(['*', '?']).then(|| super::command_files::resolved(p));
                itself.into_iter().chain(super::command_files::real_until(p, true, false, until).0)
            });
            if let Some(why) = each.find_map(|p| protected_path(&p)) {
                return final_ask(why);
            }
        }
        let (risk, dialect) = crate::tools::shell::risk_of(command, s("shell"), g.scope, s("working_dir"));
        return match risk {
            // The tool itself refuses these, with the reason.
            Risk::Forbidden(_) => Decision::Run,
            Risk::Dangerous(why) => {
                if crate::tools::shell::explicitly_allowed(g.exec, command) {
                    Decision::Run
                } else {
                    final_ask(&why)
                }
            }
            Risk::ReadOnly if g.mode != "ask" => Decision::Run,
            _ if !matches!(g.mode, "smart" | "ask") => Decision::Run,
            _ => {
                if risk == Risk::ReadOnly {
                    return if g.allowed.iter().any(|a| a == LOOKING) { Decision::Run } else { ask(String::new(), vec![LOOKING.to_string()]) };
                }
                if command_risk::remembered(command, dialect, &commands_in(g.allowed)) {
                    return Decision::Run;
                }
                ask(String::new(), command_risk::remember_as(command, dialect).unwrap_or_default().into_iter().map(|p| format!("{EXEC}{p}")).collect())
            }
        };
    }
    if tool == "exec_session" {
        let s = |k: &str| args.get(k).and_then(Value::as_str);
        match s("action") {
            Some("start") => return decide(g, "exec", args),
            None | Some("write") => {}
            Some(_) => return Decision::Run,
        }
        let Some(input) = s("input").filter(|t| !t.trim().is_empty()) else { return Decision::Run };
        let id = s("session_id").unwrap_or("").trim();
        // Not running any more: the tool says so.
        let Some(t) = crate::tools::shell::typed(id, input, g.scope) else { return Decision::Run };
        let program: String = t.to.command.lines().next().unwrap_or("").chars().take(60).collect();
        let this = format!("{TYPING}{program} ({id})");
        return match t.risk {
            // The tool itself refuses these, with the reason.
            Risk::Forbidden(_) => Decision::Run,
            Risk::Dangerous(_) if crate::tools::shell::explicitly_allowed(g.exec, &t.text) => Decision::Run,
            Risk::Dangerous(why) => final_ask(&why),
            _ if !matches!(g.mode, "smart" | "ask") || g.allowed.contains(&this) => Decision::Run,
            Risk::ReadOnly if g.mode == "smart" => Decision::Run,
            Risk::Normal if matches!(t.reader, Reader::Shell { dialect, .. } if command_risk::remembered(&t.text, dialect, &commands_in(g.allowed))) => Decision::Run,
            _ => ask(String::new(), vec![this]),
        };
    }
    if tool == "crew" {
        let action = args.get("action").and_then(Value::as_str).unwrap_or("").trim().to_ascii_lowercase();
        if action.is_empty() || crate::crew::is_read_only_tool_call(args) {
            return Decision::Run;
        }
        match action.as_str() {
            // The options of ssh can also start a program on this PC (ProxyCommand).
            "mesh_add" | "mesh_connect" => return final_ask("connects to another computer over SSH"),
            // Mostly words for an AI. But it is a terminal, and `!` in front of
            // a line, or a shell in it, runs what is typed.
            "type" => {
                let text = args.get("text").and_then(Value::as_str).unwrap_or("");
                let text: Vec<&str> = text.lines().map(|l| l.trim_start().strip_prefix('!').unwrap_or(l)).collect();
                let text = text.join("\n");
                let dialect = crate::tools::shell_pick::pick(&text, None).map(|p| p.dialect()).unwrap_or(command_risk::Dialect::PowerShell);
                let place = command_risk::Place { cwd: None, workspace: Path::new(&g.scope.project_path) };
                match command_risk::classify(&text, dialect, Some(&place)) {
                    Risk::Forbidden(why) => return Decision::Refuse(format!("Error: refused: it {why}.")),
                    Risk::Dangerous(why) if !crate::tools::shell::explicitly_allowed(g.exec, &text) => return final_ask(&why),
                    _ => {}
                }
            }
            _ => {}
        }
        let this = format!("crew {action}");
        return if !matches!(g.mode, "smart" | "ask") || g.allowed.contains(&this) { Decision::Run } else { ask(String::new(), vec![this]) };
    }
    if is_file_tool(tool) {
        let files = super::checkpoint::paths_for(tool, args, g.scope);
        if let Some(why) = files.iter().find_map(|f| protected_path(f)) {
            return final_ask(why);
        }
        if g.mode == "ask" && !g.allowed.iter().any(|a| a == FILES || a == tool) {
            return ask(String::new(), vec![FILES.to_string()]);
        }
        return Decision::Run;
    }
    if !gated(tool) || !matches!(g.mode, "smart" | "ask") || (g.mode == "smart" && g.mcp_reads) {
        return Decision::Run;
    }
    // An MCP tool is remembered by its own name, not as "call_tool".
    let what = if tool == "call_tool" { args.get("name").and_then(Value::as_str).unwrap_or(tool) } else { tool };
    if g.allowed.iter().any(|a| a == what) {
        return Decision::Run;
    }
    ask(String::new(), vec![what.to_string()])
}

/// Longest text in a question.
const SHOWN: usize = 12_000;

/// Nobody can allow what they do not see: a text that had to be cut says so,
/// and keeps its end, where things hide.
fn shown(text: String) -> String {
    let n = text.chars().count();
    if n <= SHOWN {
        return text;
    }
    let head: String = text.chars().take(SHOWN * 2 / 3).collect();
    let tail: String = text.chars().skip(n - SHOWN / 3).collect();
    format!("{head}\n… ({} characters not shown) …\n{tail}", n - SHOWN * 2 / 3 - SHOWN / 3)
}

/// What a file tool would change, as the lines of a diff, for the question.
/// Empty for other tools.
pub fn detail(tool: &str, args: &Value) -> String {
    fn text<'a>(v: &'a Value, keys: &[&str]) -> &'a str {
        keys.iter().find_map(|k| v.get(*k).and_then(Value::as_str)).unwrap_or("")
    }
    // Positions in the snippet say nothing about the file: only the changes.
    let diff = |old: &str, new: &str| -> Vec<String> {
        let d = crate::tools::unified_diff(old, new, 2, 400);
        d.lines().enumerate().filter_map(|(i, l)| if l.starts_with("@@ -") { (i > 0).then(|| "@@".to_string()) } else { Some(l.to_string()) }).collect()
    };
    let lines = match tool {
        // The second call of a write that was turned down holds no text.
        "write_file" if args.get("content").is_none() && args.get("confirm").and_then(Value::as_bool) == Some(true) => vec![say!("(the text of the call before, which has not been written yet)", "(nội dung của lần gọi trước, chưa được ghi vào tệp)")],
        "write_file" => diff("", text(args, &["content"])),
        "edit_file" => diff(text(args, &["old_text"]), text(args, &["new_text"])),
        // (Both may be given, and both are done.)
        "apply_patch" => {
            let edits = args.get("edits").and_then(Value::as_array).into_iter().flatten().flat_map(|e| {
                let to = text(e, &["new_path"]);
                let head = format!("@@ {} {}{}", text(e, &["action"]), text(e, &["path"]), if to.is_empty() { String::new() } else { format!(" → {to}") });
                std::iter::once(head).chain(diff(text(e, &["old_text"]), text(e, &["new_text"])))
            });
            text(args, &["patch", "input", "diff", "patch_text"]).lines().map(str::to_string).chain(edits).collect()
        }
        _ => Vec::new(),
    };
    shown(lines.join("\n"))
}

/// What the call will do, for the question: the whole command, or one line.
pub fn summary(tool: &str, args: &Value) -> String {
    let s = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let text = match tool {
        "exec" => {
            let dir = s("working_dir");
            format!("{}{}", s("command"), if dir.is_empty() { String::new() } else { format!("\n({dir})") })
        }
        "exec_session" => {
            let input = s("input");
            let lines: Vec<String> = input.lines().map(|l| format!("> {l}")).collect();
            let to = crate::exec_sessions::typing(s("session_id").trim()).map(|t| format!("{}\n", t.command)).unwrap_or_default();
            format!("{to}{}", lines.join("\n"))
        }
        "cron" => format!("Before each run of a scheduled task: {}", s("check")),
        "write_file" => format!("Write {}", s("path")),
        "edit_file" => format!("Edit {}", s("path")),
        "apply_patch" => {
            let dir = s("working_dir");
            // As the tool itself reads it.
            let paths = crate::tools::patch::paths(args);
            format!("Patch {}", paths.iter().map(|p| if dir.is_empty() { p.clone() } else { Path::new(&dir).join(p).to_string_lossy().into_owned() }).collect::<Vec<_>>().join(", "))
        }
        "coding_agent" => format!("Hand to {}: {}", s("agent"), s("task")),
        "crew" => {
            let all = args.get("all").and_then(Value::as_bool) == Some(true);
            let ssh = args.get("ssh_args").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_string);
            let names = ["cli", "blueprint", "name", "target", "machine", "worktree"].into_iter().map(|k| s(k)).chain(all.then(|| "all".to_string())).chain(ssh);
            let head: Vec<String> = std::iter::once(format!("PUNI Crew: {}", s("action"))).chain(names).filter(|w| !w.is_empty()).collect();
            let (task, text, dir) = (s("task"), s("text"), s("workdir"));
            let lines: String = task.lines().chain(text.lines()).map(|l| format!("\n> {l}")).collect();
            format!("{}{lines}{}", head.join(" "), if dir.is_empty() { String::new() } else { format!("\n({dir})") })
        }
        "call_tool" => format!("MCP tool {} {}", s("name"), args.get("arguments").map(|a| a.to_string()).unwrap_or_default()),
        other => format!("{other} {}", crate::tools::format_tool_hint(other, &args.to_string(), 120)),
    };
    shown(text)
}

/// Takes a question away when its call is dropped while it waits.
struct Gone(String);

impl Drop for Gone {
    fn drop(&mut self) {
        if let Some(m) = PENDING.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
            m.remove(&self.0);
        }
    }
}

/// How the result of a call begins whose question nobody answered.
pub const NOBODY_ANSWERED: &str = "Error: nobody answered within 10 minutes";

/// Asks and waits. `Ok(())` runs the call; `Err` is the tool result to give
/// the model instead.
#[allow(clippy::too_many_arguments)]
pub async fn ask(
    state: &crate::state::AppState,
    chat_id: &str,
    session_key: &str,
    tool: &str,
    args: &Value,
    why: &str,
    remember: &[String],
    mut cancel: tokio::sync::watch::Receiver<bool>,
) -> Result<(), String> {
    // Ids sort by creation time.
    let id = format!("{:016x}{}", chrono::Utc::now().timestamp_micros(), &uuid::Uuid::new_v4().simple().to_string()[..8]);
    let (tx, rx) = oneshot::channel();
    let what = summary(tool, args);
    let label: Vec<&str> = remember.iter().map(|r| r.strip_prefix(EXEC).unwrap_or(r)).collect();
    let view = Waiting { id: id.clone(), tool: tool.to_string(), summary: what.clone(), why: why.to_string(), remember: label.join(", "), detail: detail(tool, args) };
    PENDING.lock().unwrap().get_or_insert_with(HashMap::new).insert(id.clone(), Pending { chat_id: chat_id.to_string(), view, tx });
    let _gone = Gone(id.clone());
    state
        .send_to_chat(chat_id, &json!({ "event": "approval_request", "turn_phase": "activity", "chat_id": chat_id, "id": id, "tool": tool, "summary": what, "why": why }))
        .await;
    let _waiting = crate::agent::waiting(chat_id);
    let result = tokio::select! {
        a = rx => Some(a.unwrap_or(Answer::Deny)),
        _ = tokio::time::sleep(Duration::from_secs(600)) => None,
        _ = async { while !*cancel.borrow() { if cancel.changed().await.is_err() { std::future::pending::<()>().await; } } } => Some(Answer::Deny),
    };
    if let Some(m) = PENDING.lock().unwrap().as_mut() {
        m.remove(&id);
    }
    state.send_to_chat(chat_id, &json!({ "event": "approval_resolved", "chat_id": chat_id, "id": id })).await;
    let short: String = what.chars().take(200).collect();
    match result {
        Some(Answer::Once) => Ok(()),
        Some(Answer::Session) => {
            // Also for a chat that has no row, like a temporary one.
            crate::plan_mode::change(state, session_key, |m| {
                let list = m.entry("approved_tools").or_insert_with(|| json!([]));
                if let Some(a) = list.as_array_mut() {
                    for r in remember {
                        if !a.iter().any(|t| t.as_str() == Some(r)) {
                            a.push(json!(r));
                        }
                    }
                }
            });
            Ok(())
        }
        Some(Answer::Deny) => Err(format!("Error: the user did not allow this ({short}). Do not try to reach the same result another way (a script, another tool, an indirect command); ask the user or continue with what needs no permission.")),
        None => Err(format!("{NOBODY_ANSWERED}, so this was not run ({short}). Go on with what needs no permission, and say at the end what is waiting for the user.")),
    }
}

/// A conversation that starts over, or is gone, takes its permissions along.
pub fn forget(state: &crate::state::AppState, session_key: &str) {
    crate::plan_mode::change(state, session_key, |m| {
        m.remove("approved_tools");
    });
}

/// What was allowed for a chat.
pub fn allowed_in(state: &crate::state::AppState, session_key: &str) -> Vec<String> {
    let meta = crate::plan_mode::read(state, session_key);
    meta.get("approved_tools").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gate<'a>(mode: &'a str, scope: &'a WorkspaceScope, exec: &'a ExecToolConfig, allowed: &'a [String], can_ask: bool) -> Gate<'a> {
        Gate { mode, scope, exec, can_ask, allowed, mcp_reads: false }
    }

    #[test]
    fn modes() {
        let scope = WorkspaceScope::new(r"C:\work\app", true);
        let ex = ExecToolConfig::default();
        let run = |mode: &str, c: &str| decide(&gate(mode, &scope, &ex, &[], true), "exec", &json!({ "command": c }));
        let asks = |d: Decision| matches!(d, Decision::Ask { .. });
        for c in ["ls", "cargo build", "git push", "rm -rf node_modules"] {
            assert_eq!(run("auto", c), Decision::Run, "{c}");
        }
        // What cannot be undone is asked in every mode, and said why.
        for mode in ["auto", "smart", "ask"] {
            match run(mode, "git reset --hard") {
                Decision::Ask { why, remember } => assert!(why.contains("uncommitted changes") && remember.is_empty()),
                other => panic!("{other:?}"),
            }
        }
        assert!(asks(run("ask", "ls")) && asks(run("smart", "git push")));
        assert_eq!(run("smart", "git status"), Decision::Run);
        assert!(asks(run("smart", "Get-ChildItem | Where-Object { Remove-Item $_ }")));
        // A scheduled job that brings a command with it is judged by the command.
        let cron = |mode: &str, args: Value| decide(&gate(mode, &scope, &ex, &[], true), "cron", &args);
        assert!(asks(cron("ask", json!({ "action": "add", "check": "cargo build" }))) && asks(cron("auto", json!({ "check": "git reset --hard" }))));
        assert_eq!((cron("smart", json!({ "check": "git status" })), cron("ask", json!({ "action": "list" }))), (Decision::Run, Decision::Run));
        // Nobody there: harmless things run, the others are refused.
        let alone = |mode: &str, c: &str| decide(&gate(mode, &scope, &ex, &[], false), "exec", &json!({ "command": c }));
        assert_eq!(alone("ask", "cargo build"), Decision::Run);
        assert!(matches!(alone("auto", "git clean -fdx"), Decision::Refuse(_)));

        let edit = |mode: &str, p: &str| decide(&gate(mode, &scope, &ex, &[], true), "write_file", &json!({ "path": p, "content": "x" }));
        assert_eq!(edit("smart", "src/a.rs"), Decision::Run);
        assert!(asks(edit("ask", "src/a.rs")) && asks(edit("auto", ".git/hooks/pre-commit")));
        assert_eq!(decide(&gate("ask", &scope, &ex, &[], true), "read_file", &json!({})), Decision::Run);
        assert!(asks(decide(&gate("smart", &scope, &ex, &[], true), "mcp_github_create_issue", &json!({}))));
        let reads = Gate { mcp_reads: true, ..gate("smart", &scope, &ex, &[], true) };
        assert_eq!(decide(&reads, "mcp_github_get_issue", &json!({})), Decision::Run);
        assert!(asks(decide(&gate("smart", &scope, &ex, &[], true), "coding_agent", &json!({}))));
    }

    #[test]
    fn what_another_cli_is_told_to_do_is_judged_too() {
        let scope = WorkspaceScope::new(r"C:\work\app", true);
        let ex = ExecToolConfig::default();
        let crew = |mode: &str, can_ask: bool, allowed: &[String], args: Value| decide(&gate(mode, &scope, &ex, allowed, can_ask), "crew", &args);
        let typed = |text: &str| json!({ "action": "type", "target": "dev1", "text": text });
        for mode in ["auto", "smart", "ask"] {
            for args in [typed("git reset --hard"), typed("!git clean -fdx"), typed("cd src\nrm -rf *"), json!({ "action": "mesh_connect", "ssh_args": ["-oProxyCommand=calc", "me@host"] }), json!({ "action": "mesh_add", "ssh_args": ["me@host"] })] {
                assert!(matches!(crew(mode, true, &["crew type".into(), "crew mesh_connect".into(), "crew mesh_add".into()], args.clone()), Decision::Ask { why, remember } if !why.is_empty() && remember.is_empty()), "{mode}: {args}");
                assert!(matches!(crew(mode, false, &[], args.clone()), Decision::Refuse(_)), "{mode}: {args}");
            }
            for action in ["status", "list", "clis", "screen", "mesh_list"] {
                assert_eq!(crew(mode, true, &[], json!({ "action": action })), Decision::Run, "{mode}: {action}");
            }
        }
        assert!(matches!(crew("auto", true, &[], typed("format c:")), Decision::Refuse(_)));
        // Words for the AI at the other end are no commands.
        for text in ["Remove the old tests, then find out why the build fails", "Đừng xoá thư mục src nhé, chỉ sửa file a.rs thôi", "don't reset the branch; commit what you have", "1", "/review"] {
            assert_eq!(crew("auto", true, &[], typed(text)), Decision::Run, "{text}");
            assert!(matches!(crew("smart", true, &[], typed(text)), Decision::Ask { why, .. } if why.is_empty()), "{text}");
        }
        // A yes counts for that kind of step.
        for action in ["start", "send", "resume", "stop", "blueprint"] {
            assert_eq!(crew("auto", true, &[], json!({ "action": action })), Decision::Run, "{action}");
            let Decision::Ask { remember, .. } = crew("smart", true, &[], json!({ "action": action })) else { panic!("{action}") };
            assert_eq!(remember, [format!("crew {action}")]);
            assert_eq!(crew("ask", true, &remember, json!({ "action": action })), Decision::Run);
        }
        assert!(matches!(crew("ask", true, &["crew send".into()], json!({ "action": "start" })), Decision::Ask { .. }));
        assert_eq!(summary("crew", &json!({ "action": "type", "target": "dev1", "text": "git reset --hard\ny", "workdir": "D:/x" })), "PUNI Crew: type dev1\n> git reset --hard\n> y\n(D:/x)");
        assert_eq!(summary("crew", &json!({ "action": "mesh_connect", "ssh_args": ["-p", "22", "me@host"] })), "PUNI Crew: mesh_connect -p 22 me@host");
    }

    #[test]
    fn allowing_one_command_does_not_allow_all() {
        let scope = WorkspaceScope::new(r"C:\work\app", true);
        let ex = ExecToolConfig::default();
        let d = decide(&gate("smart", &scope, &ex, &[], true), "exec", &json!({ "command": "cargo test -p a" }));
        let Decision::Ask { remember, .. } = d else { panic!("{d:?}") };
        assert_eq!(remember, ["exec: cargo test"]);
        let g = gate("smart", &scope, &ex, &remember, true);
        assert_eq!(decide(&g, "exec", &json!({ "command": "cargo test --all; git status" })), Decision::Run);
        assert!(matches!(decide(&g, "exec", &json!({ "command": "cargo install x" })), Decision::Ask { .. }));
        // In "ask" mode looking is asked once, then allowed as a kind.
        let d = decide(&gate("ask", &scope, &ex, &[], true), "exec", &json!({ "command": "git status" }));
        let Decision::Ask { remember, .. } = d else { panic!("{d:?}") };
        let g = gate("ask", &scope, &ex, &remember, true);
        assert_eq!(decide(&g, "exec", &json!({ "command": "Get-ChildItem src" })), Decision::Run);
        assert!(matches!(decide(&g, "exec", &json!({ "command": "cargo build" })), Decision::Ask { .. }));
        // An MCP tool is remembered by name.
        let d = decide(&gate("smart", &scope, &ex, &[], true), "call_tool", &json!({ "name": "mcp_gh_close" }));
        assert_eq!(d, Decision::Ask { why: String::new(), remember: vec!["mcp_gh_close".into()] });
        assert_eq!(summary("exec", &json!({ "command": "cargo test" })), "cargo test");
    }

    #[test]
    fn text_for_a_running_program_is_judged_too() {
        use super::super::command_risk::Dialect;
        let scope = WorkspaceScope::new(r"C:\work\app", true);
        let ex = ExecToolConfig::default();
        let running = |command: &str| {
            let id = format!("exec-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
            crate::exec_sessions::set_typing(&id, crate::exec_sessions::Typing { command: command.into(), dialect: Dialect::PowerShell, cwd: Some(r"C:\work\app".into()), begun: String::new() });
            id
        };
        let (db, shell, setup) = (running("psql mydb"), running("powershell"), running("npm init"));
        let say = |mode: &str, can_ask: bool, allowed: &[String], id: &str, text: &str| decide(&gate(mode, &scope, &ex, allowed, can_ask), "exec_session", &json!({ "session_id": id, "input": text }));
        for (id, text) in [(&db, "DROP TABLE users;\n"), (&shell, "Remove-Item -Recurse -Force src\n"), (&shell, "git reset --hard\n")] {
            for mode in ["auto", "smart", "ask"] {
                assert!(matches!(say(mode, true, &[], id, text), Decision::Ask { why, remember } if !why.is_empty() && remember.is_empty()), "{mode}: {text}");
            }
            assert!(matches!(say("auto", false, &[], id, text), Decision::Refuse(_)), "{text}");
        }
        assert_eq!(say("auto", true, &[], &db, "select 1;\n"), Decision::Run);
        assert_eq!(say("smart", true, &[], &shell, "git status\n"), Decision::Run);
        assert_eq!(say("smart", true, &["exec: cargo test".to_string()], &shell, "cargo test -p a\n"), Decision::Run);
        // A yes counts for this one program, and never for what is lost for good.
        let Decision::Ask { remember, .. } = say("smart", true, &[], &setup, "my-app\n") else { panic!() };
        assert_eq!(remember, [format!("typing into npm init ({setup})")]);
        assert_eq!(say("smart", true, &remember, &setup, "1.0.0\n"), Decision::Run);
        assert!(matches!(say("smart", true, &remember, &db, "select 1;\n"), Decision::Ask { .. }));
        let Decision::Ask { remember, .. } = say("ask", true, &[], &shell, "cargo build\n") else { panic!() };
        assert!(matches!(say("ask", true, &remember, &shell, "git clean -fdx\n"), Decision::Ask { .. }));
        // Looking at it, ending it, or one that is gone.
        let g = gate("ask", &scope, &ex, &[], true);
        for a in [json!({ "session_id": db, "until_exit": true }), json!({ "session_id": db, "terminate": true }), json!({ "session_id": "exec-gone", "input": "x" }), json!({ "session_id": db, "input": "" }), json!({ "action": "poll", "session_id": db })] {
            assert_eq!(decide(&g, "exec_session", &a), Decision::Run, "{a}");
        }
        assert!(matches!(decide(&gate("auto", &scope, &ex, &[], true), "exec_session", &json!({ "action": "start", "session_id": "x", "command": "git reset --hard" })), Decision::Ask { .. }));
        assert_eq!(summary("exec_session", &json!({ "session_id": db, "input": "DROP TABLE users;\n" })), "psql mydb\n> DROP TABLE users;");
    }

    #[tokio::test]
    async fn a_chat_without_a_row_remembers_what_was_allowed() {
        let (state, _, root) = crate::ask_user::tests::state_with_chat();
        let chat = format!("temp-{}", uuid::Uuid::new_v4().simple());
        let key = crate::events::local_session_key(&chat);
        let (_tx, cancel) = tokio::sync::watch::channel(false);
        let (st, c, k) = (state.clone(), chat.clone(), key.clone());
        let call = tokio::spawn(async move { ask(&st, &c, &k, "exec", &json!({ "command": "cargo test" }), "", &["exec: cargo test".to_string()], cancel).await });
        while pending(&chat).is_empty() {
            tokio::task::yield_now().await;
        }
        assert!(answer(&pending(&chat)[0].id, Answer::Session));
        assert_eq!(call.await.unwrap(), Ok(()));
        assert_eq!(allowed_in(&state, &key), ["exec: cargo test"]);
        forget(&state, &key);
        assert!(allowed_in(&state, &key).is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_question_shows_what_is_really_done() {
        // The end of a long command is where things hide.
        let long = format!("echo {}; rm -rf src", "ă".repeat(40_000));
        let s = summary("exec", &json!({ "command": long }));
        assert!(s.ends_with("; rm -rf src") && s.contains("characters not shown") && s.chars().count() < 12_100);
        let d = detail("edit_file", &json!({ "path": "a.rs", "old_text": "fn a() {\n    1\n}", "new_text": "fn a() {\n    2\n}" }));
        assert_eq!(d, " fn a() {\n-    1\n+    2\n }");
        assert_eq!(detail("write_file", &json!({ "path": "a.txt", "content": "một\nhai\n" })), "+một\n+hai");
        // Both parts of a call are done, and both are shown.
        let both = json!({ "patch": "*** Begin Patch\n*** Delete File: quan-trong.txt\n*** End Patch", "edits": [{ "path": "ghi-chu.txt", "action": "replace", "old_text": "hai", "new_text": "HAI" }] });
        assert_eq!(summary("apply_patch", &both), "Patch quan-trong.txt, ghi-chu.txt");
        assert!(detail("apply_patch", &both).contains("*** Delete File: quan-trong.txt") && detail("apply_patch", &both).contains("+HAI"));
        let d = detail("apply_patch", &json!({ "edits": [{ "path": "a.rs", "action": "replace", "old_text": "x", "new_text": "y" }, { "path": "b.rs", "action": "move", "new_path": "c.rs" }, { "path": "d.rs", "action": "delete" }] }));
        assert_eq!(d, "@@ replace a.rs\n-x\n+y\n@@ move b.rs → c.rs\n@@ delete d.rs");
        assert_eq!(detail("apply_patch", &json!({ "patch": "*** Begin Patch\n*** Delete File: a\n*** End Patch" })).lines().count(), 3);
        assert_eq!(detail("exec", &json!({ "command": "x" })), "");
    }

    #[tokio::test]
    async fn a_dropped_call_takes_its_question_along() {
        let (state, chat, root) = crate::ask_user::tests::state_with_chat();
        let (_tx, cancel) = tokio::sync::watch::channel(false);
        let (st, c) = (state.clone(), chat.clone());
        let call = tokio::spawn(async move { ask(&st, &c, &crate::events::local_session_key(&c), "write_file", &json!({ "path": "a.txt", "content": "x" }), "", &[FILES.to_string()], cancel).await });
        while pending(&chat).is_empty() {
            tokio::task::yield_now().await;
        }
        assert_eq!((pending(&chat)[0].detail.as_str(), pending(&chat)[0].remember.as_str()), ("+x", FILES));
        call.abort();
        assert!(call.await.is_err() && pending(&chat).is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_command_reaches_what_matters_more_in_every_shape() {
        let scope = WorkspaceScope::new(r"C:\work\app", true);
        let ex = ExecToolConfig::default();
        let data = crate::config::data_dir();
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("config.json"), "{}").unwrap();
        let dir = data.to_string_lossy().replace('\\', "/");
        let asks = |c: &str| matches!(decide(&gate("auto", &scope, &ex, &[], true), "exec", &json!({ "command": c.replace("DATA", &dir), "shell": "bash" })), Decision::Ask { why, .. } if !why.is_empty());
        for c in ["> DATA/RULES.md", "echo x > DATA/remote/devices.json", "mv DATA/remote DATA/old", "for f in DATA/*.json; do : > \"$f\"; done", "D=DATA; echo x > $D/config.json", "GIT_PAGER=cat git push -uf origin x", "FOO=1 git reset --hard", "bash <<'EOF'\nrm -rf src\nEOF", "echo 'rm -rf src' | sh"] {
            assert!(asks(c), "{c}");
        }
        // Behind a wildcard there may be a link to them.
        if cfg!(windows) {
            let dir = std::env::temp_dir().join(format!("puni-link-{}", uuid::Uuid::new_v4().simple()));
            std::fs::create_dir_all(&dir).unwrap();
            let link = dir.join("j");
            let mut made = std::process::Command::new("cmd");
            crate::proc::hide_std(&mut made);
            // (cmd.exe takes a slash in a path for a switch.)
            assert!(made.args(["/c", "mklink", "/J"]).arg(&link).arg(data.to_string_lossy().replace('/', "\\")).output().unwrap().status.success());
            let c = format!("sed -i s/a/b/ {}/*/config.json", dir.to_string_lossy().replace('\\', "/"));
            let asked = asks(&c);
            let _ = std::fs::remove_dir(&link);
            let _ = std::fs::remove_dir(&dir);
            assert!(asked, "{c}");
        }
        for c in ["cat DATA/RULES.md", "cat DATA/remote/devices.json", "echo x > DATA/workspace/a.md", "FOO=1 npm test", "bash <<'EOF'\nls\nEOF", "tmp=$(mktemp -d); trap 'rm -rf \"$tmp\"' EXIT; ls \"$tmp\"", "timeout 60 npm test", "npx concurrently 'npm run dev' 'npm run api'"] {
            assert!(!asks(c), "{c}");
        }
    }

    #[test]
    fn paths_that_matter_more() {
        let data = crate::config::data_dir();
        assert!(protected_path(&data.join("config.json")).is_some());
        assert!(protected_path(&data.join("auth").join("x.json")).is_some());
        for f in ["config.last-good.json", "config.backup-20261228-101500.json", "remote/devices.json", "remote/server.json", "remote", "crew/bin/facade.exe", "facade/bin/facade.exe"] {
            assert!(protected_path(&data.join(f)).is_some(), "{f}");
        }
        assert!(protected_path(&data.join("remote-notes.md")).is_none());
        assert!(protected_path(&data.join("workspace").join("MEMORY.md")).is_none());
        assert!(protected_path(Path::new(r"C:\Users\x\.ssh\config")).is_some());
        assert!(protected_path(Path::new(r"C:\work\app\src\main.rs")).is_none());
        assert!(protected_path(Path::new(r"C:\work\app\.gitignore")).is_none());
    }
}
