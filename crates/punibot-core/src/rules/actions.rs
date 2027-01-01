//! What a call of a tool would break, found in code before it runs.
//!
//! A call is read once ([`Call`]): the commands it runs, taken apart as the
//! shell does, the files it changes, the text it writes or sends. Then every
//! check of the rules says yes or no. A refusal is final and names the rule;
//! nothing later can turn it into a permission. Checks behind "ask first"
//! ([`ask_first`]) go to the owner instead (`coding::approval`).

use serde_json::{json, Value};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use super::beyond;
use super::checks::{self, Check, GitStep, Item, Place, SOURCES};
use super::code::{self, Lang};
use super::reach::{link_itself, norm_path, outside, path_matches, Disk, Found, Home, Meets, Target};
use super::reply::percent_over;
use super::closed;
use super::line;
use super::locks;
use super::scripts::{self, line_of, Origin, Program, Source};
use super::text::{comparable, comparable_code, count_emoji, first_emoji, in_vietnamese, occurrences, truncate_chars, Edges};
use super::{holds_rules, in_app, real_path, rule_files, Guard, Kind, Rule, Settings, Violation};
use crate::coding::command_files::{effects, first_word, fits, knows, saved, written, Effect, Only, Put, Role};
use crate::coding::command_risk::{self, Dialect, Reader, Run};
use crate::coding::launchers;
use crate::config::Config;
use crate::state::{AppState, WorkspaceScope};

/// A call that changes something or sends something out: what must not
/// run while the rules cannot be read.
pub fn acts(state: &AppState, name: &str, args: &Value) -> bool {
    let (name, args) = unwrapped(name, args);
    let (name, args) = (name.as_str(), &args);
    // A server's own word that a tool only reads is not taken for it.
    if name.starts_with("mcp_") {
        return !(name.contains("_resource_") || name.contains("_prompt_")) || !crate::tools::reads_only(state, name, args);
    }
    if name == "exec_session" {
        // Waiting for a command or reading its output does nothing new.
        // Ending one is never held up by the rules.
        return exec_session_start(args).is_some() || !text_arg(args, &["input"]).is_empty();
    }
    !crate::tools::reads_only(state, name, args) && !matches!(name, "todo_write" | "skill" | "tool_search" | "memory" | "spawn" | "list_exec_sessions")
}

/// The call inside `call_tool`: it runs as that tool, and is judged as it.
pub fn unwrapped(name: &str, args: &Value) -> (String, Value) {
    if name == "call_tool" {
        if let Some(inner) = args.get("name").and_then(Value::as_str).filter(|n| !n.trim().is_empty()) {
            let a = args.get("arguments").or_else(|| args.get("args")).cloned().unwrap_or_else(|| json!({}));
            let a = match a {
                Value::String(t) => serde_json::from_str(&t).unwrap_or(Value::String(t)),
                a => a,
            };
            return (inner.trim().to_string(), a);
        }
    }
    (name.to_string(), args.clone())
}

/// The first of `keys` that holds a non-blank string: the tools read their
/// arguments that way (`command` "" with `cmd` set runs `cmd`).
fn text_arg(args: &Value, keys: &[&str]) -> String {
    keys.iter().find_map(|k| args.get(*k).and_then(Value::as_str).filter(|v| !v.trim().is_empty())).unwrap_or("").to_string()
}

/// exec_session's older form that starts a command: (command, working_dir).
fn exec_session_start(args: &Value) -> Option<(String, String)> {
    let command = text_arg(args, &["command", "cmd"]);
    let start = args.get("action").and_then(Value::as_str) == Some("start") || !command.is_empty() && text_arg(args, &["input"]).is_empty();
    (start && !command.is_empty()).then(|| (command, text_arg(args, &["working_dir"])))
}

/// Whether the call starts a command of its own (typing into a running one
/// does not).
pub(super) fn starts_command(name: &str, args: &Value) -> bool {
    name == "exec" || name == "exec_session" && exec_session_start(args).is_some()
}

/// A call that sends text into a chat channel rather than a chat of the app.
pub(super) fn sends_to_channel(name: &str, args: &Value) -> bool {
    match name {
        "message" => args.get("channel").and_then(Value::as_str).map(str::trim).is_some_and(|c| !c.is_empty() && c != "websocket" && c != "local"),
        // The session `to` names, as the caller found it (`session_key`).
        "send_session_message" => args.get("session_key").and_then(Value::as_str).is_some_and(|k| !k.trim().is_empty() && !in_app(k.trim())),
        _ => false,
    }
}

fn strings_of(v: &Value, out: &mut String) {
    match v {
        Value::String(s) => {
            out.push_str(s);
            out.push('\n');
        }
        Value::Array(a) => a.iter().for_each(|x| strings_of(x, out)),
        Value::Object(o) => o.values().for_each(|x| strings_of(x, out)),
        _ => {}
    }
}

/// A character that belongs to a word of a command: `Format-Table` and
/// `--format` are not the command `format`.
fn command_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '-' | '_' | '.')
}

/// `piece` in `hay` from `from` on, not inside a word at its ends.
fn find_word(hay: &str, piece: &str, from: usize) -> Option<usize> {
    let mut at = from;
    while let Some(i) = hay.get(at..)?.find(piece) {
        let start = at + i;
        let end = start + piece.len();
        let before = hay[..start].chars().next_back();
        let after = hay[end..].chars().next();
        let inner_first = piece.chars().next();
        let inner_last = piece.chars().next_back();
        let open = |c: Option<char>, inner: Option<char>| !(c.is_some_and(command_char) && inner.is_some_and(char::is_alphanumeric));
        if open(before, inner_first) && open(after, inner_last) {
            return Some(start);
        }
        at = start + piece.chars().next().map_or(1, char::len_utf8);
    }
    None
}

/// A command pattern: words in this order (`*` for anything between them),
/// case ignored, never inside another word: "rm" does not match "format".
pub fn command_matches(command: &str, pattern: &str) -> bool {
    let cmd = command.to_lowercase().split_whitespace().collect::<Vec<_>>().join(" ");
    let pat = pattern.to_lowercase().split_whitespace().collect::<Vec<_>>().join(" ");
    let pieces: Vec<&str> = pat.split('*').map(str::trim).filter(|p| !p.is_empty()).collect();
    if pieces.is_empty() {
        return false;
    }
    let mut at = 0;
    for p in pieces {
        match find_word(&cmd, p, at) {
            Some(i) => at = i + p.len(),
            None => return false,
        }
    }
    true
}

/// Tools that only look or ask: nothing they are given is written anywhere.
const ONLY_LOOK: &[&str] = &[
    "read_file", "list_dir", "find_files", "grep", "rg", "glob", "code_search", "lsp", "git", "web_search", "web_fetch", "history_search", "search_sessions", "read_session", "list_sessions", "skill", "tool_search", "list_exec_sessions", "my",
    "spawn", "coding_agent", "call_tool",
];

/// Argument names that hold what a call takes away or where it works, not
/// text it writes.
const NOT_WRITTEN: &[&str] = &["old_text", "old_string", "old_str", "old", "search", "find", "path", "file_path", "working_dir", "workdir", "cwd", "session_id", "session_key", "id", "job_id", "chat_id", "channel", "media", "action", "shell"];

fn strings_except(args: &Value, skip: &[&str]) -> String {
    let mut out = String::new();
    match args {
        Value::Object(o) => o.iter().filter(|(k, _)| !skip.contains(&k.as_str())).for_each(|(_, v)| strings_of(v, &mut out)),
        v => strings_of(v, &mut out),
    }
    out
}

/// The words of an attached file, as far as they can be read: text files,
/// PDF, DOCX, XLSX and PPTX (up to 20 MB; a PDF for at most 10 s).
fn attachment_text(p: &Path) -> Option<String> {
    let size = std::fs::metadata(p).ok().filter(|m| m.is_file())?.len();
    let ext = crate::tools::docs::ext_of(p);
    if matches!(ext.as_str(), "txt" | "md" | "csv" | "json" | "html" | "htm" | "xml" | "log" | "tsv" | "yaml" | "yml" | "ini" | "srt" | "rtf") && size < 2_000_000 {
        return std::fs::read(p).ok().and_then(|b| crate::tools::text_file::decode(&b).ok()).map(|(t, _)| t);
    }
    if size > 20_000_000 {
        return None;
    }
    if crate::tools::docs::is_office(&ext) {
        return crate::tools::docs::office_lines(p).ok().map(|l| l.into_iter().map(|l| l.text).collect::<Vec<_>>().join("\n"));
    }
    if ext == "pdf" {
        let bytes = std::fs::read(p).ok()?;
        let until = std::time::Instant::now() + Duration::from_secs(10);
        return crate::tools::docs::pdf_texts_in(&bytes, until).ok().map(|(pages, _)| pages.join("\n"));
    }
    None
}

pub(super) fn dialect_of(command: &str, shell: Option<&str>) -> Dialect {
    crate::tools::shell_pick::pick(command, shell).map(|p| p.dialect()).unwrap_or(Dialect::PowerShell)
}

/// A word that stands for anything: the loosest reading of a command, for
/// patterns inside other text (`subprocess.run(['git','push'])`).
pub(super) fn loose(command: &str) -> String {
    command
        .chars()
        .map(|c| if c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '*' | '/' | '\\' | ':') { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .map(|w| {
            let w = w.rsplit(['/', '\\']).next().unwrap_or(w);
            let low = w.to_ascii_lowercase();
            [".exe", ".cmd", ".bat", ".com"].iter().find_map(|e| low.strip_suffix(e).map(|_| &w[..w.len() - e.len()])).unwrap_or(w).to_string()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------- commands

/// One command a call runs, or a script it runs does.
pub(super) struct Command {
    pub text: String,
    /// It may change something (not only look).
    pub changes: bool,
    /// The folder it runs in.
    pub cwd: Option<PathBuf>,
    pub dialect: Dialect,
    /// What the shell makes of it, inner commands included.
    pub runs: Vec<Run>,
    /// What those do to files.
    files: Vec<Effect>,
    pub origin: Origin,
    /// What runs it, when it was not given with the call: `don.sh`.
    name: String,
    /// So many scripts lie between it and the call.
    pub depth: usize,
    /// Where the script stands it comes from.
    pub from: Option<Source>,
}

impl Command {
    pub(super) fn new(text: String, changes: bool, cwd: Option<PathBuf>, dialect: Dialect) -> Self {
        Self { changes, ..Self::of(text, cwd, dialect, Origin::Typed, String::new(), 0) }
    }

    pub(super) fn of(text: String, cwd: Option<PathBuf>, dialect: Dialect, origin: Origin, name: String, depth: usize) -> Self {
        let runs = command_risk::runs(&text, dialect, cwd.as_deref());
        let files = runs.iter().flat_map(|r| effects(r, cwd.as_deref())).chain(saved(&runs, cwd.as_deref())).collect();
        Self { text, changes: true, cwd, dialect, runs, files, origin, name, depth, from: None }
    }

    /// Given with the call itself: its text is the model's own.
    pub(super) fn typed(&self) -> bool {
        self.origin == Origin::Typed
    }

    /// The folder `r` runs in.
    fn folder<'a>(&'a self, r: &'a Run) -> Option<&'a Path> {
        r.cwd.as_deref().or(self.cwd.as_deref())
    }

    /// What to show of it: its text, or the line of a script and where it stands.
    fn shown(&self, r: Option<&Run>) -> String {
        if self.typed() {
            return self.text.clone();
        }
        format!("{} (in {})", r.map(line_of).unwrap_or_else(|| self.text.lines().next().unwrap_or("").to_string()), self.name)
    }
}

/// Text typed into a running command, with who reads it and where a shell in it
/// stands; `None` for that when the command is not known here.
fn typed_in(args: &Value) -> Option<(String, Option<(Reader, Option<PathBuf>)>)> {
    let input = text_arg(args, &["input"]);
    if input.is_empty() {
        return None;
    }
    let Some(t) = crate::exec_sessions::typing(&text_arg(args, &["session_id"])) else { return Some((input, None)) };
    // What was typed before without Enter belongs to the same line.
    Some((format!("{}{input}", t.begun), Some((command_risk::reader(&t.command, t.dialect), t.cwd))))
}

/// The language that reads what is typed into `python -i`, `node`.
fn typed_code(args: &Value) -> Option<(String, Lang, Option<PathBuf>)> {
    let (input, Some((Reader::Program, cwd))) = typed_in(args)? else { return None };
    let t = crate::exec_sessions::typing(&text_arg(args, &["session_id"]))?;
    let lang = command_risk::runs(&t.command, t.dialect, None).iter().rev().find_map(|r| Lang::of_program(&launchers::program(&r.head.text)))?;
    Some((input, lang, cwd))
}

/// The commands a call runs: exec's (also the older exec_session form that
/// starts one), text typed into a running one or into a crew member's
/// terminal, a scheduled job's check, a CLI app's, a command an MCP tool is
/// given.
pub(super) fn commands_of(name: &str, args: &Value, scope: &WorkspaceScope) -> Vec<Command> {
    let project = || Some(PathBuf::from(&scope.project_path));
    let folder = |d: &str| if d.trim().is_empty() { project() } else { crate::workspaces::resolve_scoped_path(d.trim(), scope).ok().or_else(|| Some(PathBuf::from(d.trim()))) };
    let shell = args.get("shell").and_then(Value::as_str);
    let run = |text: String, cwd: Option<PathBuf>| {
        let dialect = dialect_of(&text, shell);
        let changes = !crate::coding::approval::is_read_only_command(&text, shell);
        Command::new(text, changes, cwd, dialect)
    };
    let mut out = Vec::new();
    match name {
        "exec" => out.push(run(text_arg(args, &["command", "cmd"]), folder(&text_arg(args, &["working_dir", "workdir"])))),
        "exec_session" => {
            if let Some((command, dir)) = exec_session_start(args) {
                out.push(run(command, folder(&dir)));
            }
            if let Some((input, to)) = typed_in(args) {
                match to {
                    Some((Reader::Shell { dialect, here }, cwd)) => {
                        let mut c = Command::new(input, true, cwd.or_else(project), dialect);
                        // Its files are those of a container or another machine.
                        if !here {
                            c.files.clear();
                            c.runs.iter_mut().for_each(|r| r.away = true);
                        }
                        out.push(c);
                    }
                    // `\\! git push` of psql and mysql, `.shell git push` of sqlite3.
                    Some((Reader::Database, cwd)) => {
                        let lines = input.lines().filter_map(|l| ["\\!", ".shell ", ".system "].iter().find_map(|p| l.trim_start().strip_prefix(p)));
                        out.extend(lines.map(|l| Command::new(l.trim().to_string(), true, cwd.clone().or_else(project), dialect_of(l, None))));
                    }
                    // An answer to its question, or code: see `Call::new`.
                    Some((Reader::Program, _)) => {}
                    None => out.push(Command::new(input.clone(), true, project(), dialect_of(&input, None))),
                }
            }
        }
        "crew" if crew_action(args) == "type" => {
            let text = text_arg(args, &["text"]);
            out.push(Command::new(text.clone(), true, folder(&text_arg(args, &["workdir"])), dialect_of(&text, None)));
        }
        "cron" => out.push(run(text_arg(args, &["check"]), project())),
        "run_cli_app" => {
            let rest: Vec<&str> = args.get("args").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
            let text = format!("{} {}", text_arg(args, &["name"]), rest.join(" "));
            out.push(Command::new(text.clone(), true, folder(&text_arg(args, &["working_dir"])), dialect_of(&text, None)));
        }
        n if n.starts_with("mcp_") => {
            // `"command": "git", "args": ["push"]`, `"command": ["git", "push"]`
            let line = |v: &Value| match v {
                Value::Array(l) => l.iter().filter_map(Value::as_str).map(as_word).collect::<Vec<_>>().join(" "),
                _ => String::new(),
            };
            let behind = ["args", "arguments", "argv"].iter().filter_map(|k| args.get(*k)).map(line).find(|t| !t.is_empty()).unwrap_or_default();
            for k in ["command", "cmd", "script", "shell_command", "commandline", "command_line"] {
                let t = Some(text_arg(args, &[k])).filter(|t| !t.is_empty()).or_else(|| args.get(k).map(line)).unwrap_or_default();
                let t = if t.is_empty() || behind.is_empty() { t } else { format!("{t} {behind}") };
                if !t.is_empty() {
                    out.push(Command::new(t.clone(), true, project(), dialect_of(&t, None)));
                }
            }
        }
        _ => {}
    }
    out.retain(|c| !c.text.trim().is_empty());
    out
}

/// One word of a command line, as a shell has to read it.
fn as_word(w: &str) -> String {
    let plain = |c: char| c.is_alphanumeric() || r"-_./\:=@+,%~".contains(c);
    if !w.is_empty() && w.chars().all(plain) { w.to_string() } else { format!("'{}'", w.replace('\'', "''")) }
}

/// A word of a command or of a pattern.
#[derive(Debug, Clone, PartialEq)]
struct W {
    text: String,
    /// A variable: it may be anything.
    any: bool,
    option: bool,
}

impl W {
    fn switch(text: &str) -> Self {
        W { text: text.into(), any: false, option: true }
    }
}

/// How closely a command is compared with a pattern.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Spelling<'a> {
    /// Every way to say the same counts: what is forbidden stays forbidden.
    Any,
    /// Only as it is written: `docker compose` is not `docker-compose` for an
    /// owner who wants the one in place of the other. The words of both.
    Written(&'a str),
}

/// One spelling for the ways to write the same subcommand: `npm i`, `npm add`
/// and `npm install`; `git push -f`, `-uf`, `--force-with-lease` and `+main`.
fn canonical(program: &str, words: Vec<W>, how: Spelling) -> (String, Vec<W>) {
    let named = |n: &str| matches!(how, Spelling::Written(both) if both.split_whitespace().any(|w| w == n));
    let mut program = match program {
        p @ "pip3" if !named(p) => "pip",
        p @ ("python3" | "py" | "pythonw") if !named(p) => "python",
        p @ "nodejs" if !named(p) => "node",
        p @ "pwsh" if !named(p) => "powershell",
        p => p.trim_end_matches(".com"),
    }
    .to_string();
    let mut words = words;
    // The words that are neither options nor the values of those that stand in
    // front of the subcommand (`npm --prefix web install`).
    let valued = leading(&program);
    let at = |words: &[W], i: usize| (0..words.len()).filter(|k| !words[*k].option && !(*k > 0 && words[k - 1].option && valued.contains(&words[k - 1].text.as_str()))).nth(i);
    let add = |words: &mut Vec<W>, t: &str| if !words.iter().any(|w| w.text == t) { words.push(W::switch(t)) };
    // `--global`, `--location=global`: `-g`.
    if matches!(program.as_str(), "npm" | "pnpm" | "yarn" | "bun") && words.iter().any(|w| matches!(w.text.as_str(), "--global" | "--location=global")) {
        add(&mut words, "-g");
    }
    if program == "git" {
        // Git takes the beginning of a long option for the whole.
        const LONG: &[&str] = &["--force", "--force-with-lease", "--no-verify", "--hard", "--delete", "--mirror", "--rebase"];
        for w in words.iter_mut().filter(|w| w.option && w.text.starts_with("--") && w.text.len() > 4 && !w.text.contains('=')) {
            if let Some(l) = LONG.iter().find(|l| l.starts_with(&w.text) && !(w.text.as_str() == "--force" && **l != "--force")) {
                w.text = l.to_string();
            }
        }
    }
    if let Spelling::Written(_) = how {
        if let Some(k) = at(&words, 0) {
            let same = match (program.as_str(), words[k].text.as_str()) {
                ("npm", "clean-install" | "ic" | "install-clean") => "ci",
                ("npm", "i" | "in" | "ins" | "inst") => "install",
                ("npm" | "pnpm" | "yarn" | "bun", "run-script") => "run",
                (_, w) => w,
            }
            .to_string();
            words[k].text = same;
        }
        if program == "git" && words.iter().any(|w| w.text == "-r") {
            add(&mut words, "--rebase");
        }
        return (program, words);
    }
    // `git add --all`, `git add ./`, `docker compose down --volumes`: one of two
    // ways to write it.
    if program == "git" && at(&words, 0).is_some_and(|k| words[k].text == "add") {
        for w in words.iter_mut() {
            match w.text.as_str() {
                // (Everything is in small letters here.)
                "--all" if w.option => w.text = "-a".into(),
                "./" => w.text = ".".into(),
                _ => {}
            }
        }
    }
    if program.starts_with("docker") && words.iter().any(|w| w.text == "down") {
        words.iter_mut().filter(|w| w.option && w.text == "--volumes").for_each(|w| w.text = "-v".into());
    }
    // `git pull -r`, and with a way to do it (`--rebase=interactive`).
    let pulls = |words: &[W]| at(words, 0).is_some_and(|k| words[k].text == "pull");
    if program == "git" && pulls(&words) && words.iter().any(|w| w.option && (w.text == "-r" || w.text.starts_with("--rebase=") && w.text != "--rebase=false")) {
        add(&mut words, "--rebase");
    }
    if program == "docker" && at(&words, 0).is_some_and(|k| words[k].text == "compose") {
        let k = at(&words, 0).unwrap_or(0);
        words.remove(k);
        program = "docker-compose".into();
    }
    let Some(first) = at(&words, 0) else { return (program, words) };
    // `git subtree push`, `git lfs push` push as well.
    if program == "git" && matches!(words[first].text.as_str(), "subtree" | "lfs") && at(&words, 1).is_some_and(|k| words[k].text == "push") {
        words.remove(first);
    }
    let Some(first) = at(&words, 0) else { return (program, words) };
    let sub = words[first].text.clone();
    let to = match (program.as_str(), sub.as_str()) {
        ("git", "send-pack") => "push",
        ("npm", "i" | "in" | "ins" | "inst" | "add" | "ci" | "install-clean" | "clean-install" | "ic") => "install",
        ("npm", "t" | "tst") => "test",
        ("npm", "rm" | "r" | "un" | "remove" | "unlink") => "uninstall",
        ("npm" | "pnpm" | "yarn" | "bun", "run-script" | "rum" | "urn") => "run",
        ("pnpm" | "bun", "i") => "install",
        ("pnpm" | "bun", "rm" | "un" | "uninstall") => "remove",
        ("cargo", "b") => "build",
        ("cargo", "c") => "check",
        ("cargo", "t") => "test",
        ("cargo", "r") => "run",
        ("cargo", "rm") => "remove",
        _ => sub.as_str(),
    }
    .to_string();
    words[first].text = to.clone();
    // `npm run test` is `npm test`.
    if program == "npm" && to == "run" && at(&words, 1).is_some_and(|k| matches!(words[k].text.as_str(), "test" | "start" | "stop" | "restart")) {
        words.remove(first);
    }
    let holds = |words: &[W], l: char| words.iter().filter(|w| w.option).any(|w| letters("git", &to, &w.text).contains(l));
    match (program.as_str(), to.as_str()) {
        ("git", "push") => {
            // (`--mirror` writes over whatever is there.)
            let forced = holds(&words, 'f') || words.iter().any(|w| w.text.starts_with("--force") || w.text == "--mirror" || !w.option && w.text.starts_with('+') && w.text.len() > 1);
            if forced {
                add(&mut words, "--force");
            }
            if holds(&words, 'd') {
                add(&mut words, "--delete");
            }
        }
        ("git", "commit") => {
            // `-c core.hooksPath=/dev/null` keeps the hooks from running as well.
            if holds(&words, 'n') || words.iter().any(|w| w.text.starts_with("core.hookspath")) {
                add(&mut words, "--no-verify");
            }
        }
        ("git", "clean") if words.iter().any(|w| w.text == "--force") => add(&mut words, "-f"),
        _ => {}
    }
    (program, words)
}

/// Options a program takes in front of its subcommand, whose next word is their
/// value (small letters: patterns and commands are compared that way).
fn leading(program: &str) -> &'static [&'static str] {
    match program {
        "git" => &["-c", "--git-dir", "--work-tree", "--namespace", "--config-env", "--exec-path"],
        "npm" => &["--prefix", "-c", "--workspace", "-w", "--registry", "--loglevel", "--cache", "--userconfig"],
        "pnpm" | "yarn" | "bun" => &["--prefix", "-c", "--dir", "--cwd", "--filter", "-f", "--registry", "--loglevel", "--reporter"],
        "cargo" => &["--manifest-path", "--config", "-c", "-z", "--color"],
        "docker" | "podman" => &["-h", "--host", "-c", "--context", "--config", "-l", "--log-level"],
        "docker-compose" => &["-f", "--file", "-p", "--project-name", "--profile", "--env-file", "--project-directory"],
        "pip" => &["--proxy", "--timeout", "--retries", "--log", "--cache-dir", "--trusted-host", "--python"],
        "kubectl" | "helm" => &["-n", "--namespace", "--context", "--kubeconfig"],
        _ => &[],
    }
}

/// The letters of `-uf` that are switches. Behind one that takes a value the
/// rest of the word is that value (`-mno` is a message, not `-n`).
fn letters<'a>(program: &str, sub: &str, t: &'a str) -> &'a str {
    let Some(l) = t.strip_prefix('-').filter(|l| !l.starts_with('-')) else { return "" };
    let valued = match (program, sub) {
        ("git", "commit") => "mCcFtS",
        ("git", "push") => "o",
        ("git", "clean") => "e",
        ("git", "tag") => "mFu",
        // `-i.bak`, `-Ei.orig`, `-pi.bak`: the ending of the copy stands right behind it.
        ("sed" | "gsed", _) => "if",
        ("perl", _) => "iefm",
        // Elsewhere a longer word is an option of its own: `-force`, `-name`.
        _ if l.len() > 3 => return "",
        _ => "",
    };
    // (The one that takes the value is a switch as well.)
    let end = l.find(|c: char| !c.is_ascii_alphabetic() || valued.contains(c)).map_or(l.len(), |i| i + usize::from(l[i..].starts_with(|c: char| c.is_ascii_alphabetic())));
    &l[..end]
}

/// `-rf`, `-fd`: letters that are switches, each on its own.
fn cluster(t: &str) -> Option<&str> {
    t.strip_prefix('-').filter(|l| (1..=4).contains(&l.len()) && l.chars().all(|c| c.is_ascii_alphabetic()))
}

/// Whether the switch `want` of a pattern is among `words`, in any spelling.
fn has_switch(program: &str, words: &[W], want: &str) -> bool {
    if words.iter().any(|w| w.option && (w.text == want || w.text.split_once(['=', ':']).is_some_and(|(k, _)| k == want))) {
        return true;
    }
    let Some(wanted) = cluster(want) else { return false };
    let sub = words.iter().find(|w| !w.option).map_or("", |w| w.text.as_str());
    wanted.chars().all(|l| {
        words.iter().filter(|w| w.option).any(|w| {
            letters(program, sub, &w.text).contains(l)
                || program == "remove-item" && (l == 'r' && matches!(w.text.as_str(), "-recurse" | "--recursive" | "/s") || l == 'f' && matches!(w.text.as_str(), "-force" | "--force" | "/f" | "/q"))
        })
    })
}

/// Whether this Git command gives `wanted` another name, where Git reads or writes its
/// settings: `git -c alias.p=push p` (any of them: what comes next is that name), `git
/// config alias.p push`. A file called alias.ts and a message about one are none.
pub(super) fn gives_alias(run: &Run, wanted: &str) -> bool {
    let is = |t: &str| t.to_lowercase().starts_with("alias.");
    let (front, rest) = run.args.split_at(first_word(&run.args).unwrap_or(run.args.len()));
    let set = || front.windows(2).any(|w| matches!(w[0].text.as_str(), "-c" | "--config-env") && is(&w[1].text)) || front.iter().any(|w| w.text.strip_prefix("--config-env=").is_some_and(is));
    let kept = || rest.first().is_some_and(|w| w.text == "config") && rest.windows(2).any(|w| is(&w[0].text) && w[1].text.to_lowercase().contains(wanted));
    run.program == "git" && (set() || kept())
}

/// A command pattern against one command as the shell runs it: the program in
/// any spelling (`git.exe`, a full path, `del` for `Remove-Item`), then the
/// pattern's words in order. Options and their values may stand between
/// (`git -C x push`, `git --no-pager push`), a switch of the pattern may stand
/// anywhere, `*` lets anything stand between, and a word that is a variable may
/// be anything.
pub(super) fn run_matches(run: &Run, pattern: &str) -> bool {
    matches_as(run, pattern, Spelling::Any)
}

fn matches_as(run: &Run, pattern: &str, how: Spelling) -> bool {
    // `./scripts/a.py` is `scripts\a.py`.
    let plain = |t: &str| t.strip_prefix("./").or_else(|| t.strip_prefix(".\\")).filter(|r| !r.is_empty()).unwrap_or(t).replace('\\', "/");
    let toks: Vec<W> = pattern.to_lowercase().split_whitespace().map(|t| W { text: plain(t.trim_matches(['"', '\''])), any: false, option: t.starts_with('-') || t.starts_with('/') && t.len() <= 4 && t.len() > 1 }).collect();
    let Some(first) = toks.first().map(|f| f.text.clone()) else { return false };
    if first == "*" {
        return true;
    }
    // A redirection without a command.
    if run.head.text.is_empty() && !run.dynamic {
        return false;
    }
    // `git -c alias.p=push p`: an alias may stand for any subcommand.
    if !run.dynamic && how == Spelling::Any && toks.len() > 1 && command_risk::program_name(&first) == run.program && gives_alias(run, &toks[1].text) {
        return true;
    }
    let mut words: Vec<W> = run
        .args
        .iter()
        .enumerate()
        .map(|(i, w)| {
            // (`perl -Ilib` is no `-i`, and in small letters they look the same.)
            let t = if run.program == "perl" && w.text.starts_with("-I") { "--include".to_string() } else { plain(&w.text.to_lowercase()) };
            // A variable may be any word, but not when it is an option's value:
            // `--git-dir $HOME/x`, `--git-dir=$HOME/x`, `--git-dir="$HOME/x"`.
            let after_option = i > 0 && run.args[i - 1].text.starts_with('-') && !run.args[i - 1].text.contains('=') && !run.args[i - 1].quoted;
            let named = t.starts_with('-') && t.split_once(['=', ':']).is_some_and(|(name, _)| !name.contains(['$', '%']));
            let option = if w.quoted { named && t.starts_with("--") && !after_option } else { t.starts_with('-') || run.dialect != Dialect::Posix && t.starts_with('/') && t.len() <= 4 };
            W { any: w.dynamic && w.text.contains(['$', '%']) && !after_option && !named, option, text: t }
        })
        .collect();
    // `git add *` takes what `git add .` takes.
    if run.program == "git" && words.iter().find(|w| !w.option).is_some_and(|w| w.text == "add") {
        words.iter_mut().filter(|w| w.text == "*").for_each(|w| w.text = ".".into());
    }
    // `HUSKY=0 git commit` runs no hooks.
    if run.program == "git" && run.env.iter().any(|e| matches!(e.as_str(), "HUSKY=0" | "HUSKY_SKIP_HOOKS=1") || e.starts_with("SKIP=")) {
        words.push(W::switch("--no-verify"));
    }
    // (Only the program itself, see `compile::VERCEL`.)
    let nothing_else = toks.last().is_some_and(|t| t.text == "\u{2}");
    let toks = if nothing_else { &toks[..toks.len() - 1] } else { &toks[..] };
    let (want, toks) = canonical(&command_risk::program_name(&first), toks[1..].to_vec(), how);
    // `npm exec prettier` is `npx prettier`, for who bans that.
    let exec = words.iter().position(|w| !w.option).filter(|k| how == Spelling::Any && want == "npx" && run.program == "npm" && matches!(words[*k].text.as_str(), "exec" | "x"));
    let program = exec.map_or(run.program.as_str(), |k| {
        words.remove(k);
        "npx"
    });
    let (program, mut words) = canonical(program, words, how);
    // `git add -A` takes no less than `git add .`, for who bans that.
    let everything = |w: &W| w.option && !w.text.starts_with("--") && w.text.contains('a');
    if program == "git" && matches!(&toks[..], [add, dot] if add.text == "add" && dot.text == ".") && words.iter().filter(|w| !w.option).count() == 1 && words.iter().any(everything) {
        words.push(W { any: false, option: false, text: ".".into() });
    }
    // `git merge --abort`, `shutdown /a` take back what the ban is about.
    let has = |l: &[W], names: &[&str]| l.iter().any(|w| names.contains(&w.text.as_str()));
    if nothing_else && words.iter().any(|w| !w.option) {
        return false;
    }
    let takes_back = match program.as_str() {
        "git" => has(&words, &["--abort", "--quit"]) && has(&toks, &["merge", "rebase", "cherry-pick", "revert", "am"]) && !has(&toks, &["--abort", "--quit"]),
        "shutdown" => has(&words, &["/a", "-a"]) && toks.is_empty(),
        _ => false,
    };
    if how == Spelling::Any && takes_back {
        return false;
    }
    // `git revert` and `git cherry-pick` make a commit, unless they are told not to.
    // (The `-n` of `git am` only leaves out its hooks.)
    let sub = |l: &[W]| l.iter().find(|w| !w.option).map(|w| w.text.clone());
    if how == Spelling::Any && program == "git" && toks.len() == 1 && toks[0].text == "commit" {
        match sub(&words).as_deref() {
            Some("revert" | "cherry-pick") => return !has(&words, &["-n", "--no-commit", "--abort", "--quit", "--skip"]),
            Some("am") => return !has(&words, &["--abort", "--quit", "--skip"]) && !words.iter().any(|w| w.text.starts_with("--show-current-patch")),
            _ => {}
        }
    }
    // `docker` alone is all it does, `docker compose` too.
    let compose = how == Spelling::Any && want == "docker" && toks.is_empty() && program == "docker-compose";
    if !run.dynamic && want != program && !compose {
        return false;
    }
    // A program that is only a variable matches a pattern of more words only
    // by what follows it.
    if run.dynamic && toks.is_empty() {
        return false;
    }
    let (switches, plain): (Vec<W>, Vec<W>) = toks.into_iter().partition(|t| t.option);
    if !switches.iter().all(|s| has_switch(&program, &words, &s.text)) {
        return false;
    }
    fn piece(word: &str, tok: &str) -> bool {
        if !tok.contains(['*', '?']) {
            return word == tok;
        }
        crate::coding::command_files::fits(word, tok)
    }
    fn from(toks: &[W], words: &[W], at: usize, gap: bool) -> bool {
        let Some(tok) = toks.first() else { return true };
        if tok.text == "*" {
            return from(&toks[1..], words, at, true);
        }
        for k in at..words.len() {
            if (piece(&words[k].text, &tok.text) || words[k].any) && from(&toks[1..], words, k + 1, false) {
                return true;
            }
            // Between two words of the pattern only options and their values.
            let skippable = words[k].option || k > 0 && words[k - 1].option;
            if !gap && !skippable {
                return false;
            }
        }
        false
    }
    from(&plain, &words, 0, false)
}

/// Commands that only name things: what they mention does not run.
fn only_mentions(r: &Run) -> bool {
    match r.program.as_str() {
        "" | "rg" | "grep" | "findstr" | "select-string" | "get-content" | "get-childitem" | "echo" | "write-output" | "write-host" | "printf" | "cat" | "set-content" | "add-content" | "out-file" | "tee-object" => true,
        "git" => first_word(&r.args).is_some_and(|i| matches!(r.args[i].text.as_str(), "commit" | "log" | "grep" | "tag" | "show" | "diff" | "status" | "add" | "blame")),
        _ => false,
    }
}

/// What the owner wants used in place of a forbidden command, read once.
struct Wanted<'a> {
    pattern: &'a str,
    /// The launchers it names, and what it starts in the end: `uv run`, `pytest`.
    chain: Vec<Run>,
    /// The words of both, as they are written.
    both: String,
    line: String,
}

impl<'a> Wanted<'a> {
    fn new(pattern: &'a str, instead: &str) -> Self {
        // "--force-with-lease" in place of `git push --force`.
        let line = if instead.starts_with('-') { format!("{} {instead}", pattern.split_whitespace().filter(|w| !w.starts_with('-')).collect::<Vec<_>>().join(" ")) } else { instead.to_string() };
        Self { pattern, chain: command_risk::runs(&line, Dialect::Posix, None), both: format!("{pattern} {line}").to_lowercase(), line }
    }

    /// Whether `runs[i]` is the wanted command, or belongs to it: then nothing
    /// in it is held against the pattern, even where that is a part of it
    /// (`git pull --rebase` in place of `git pull`).
    fn is(&self, runs: &[Run], i: usize) -> bool {
        let Some(last) = self.chain.last() else { return false };
        let how = Spelling::Written(&self.both);
        let r = &runs[i];
        // `--force --force-with-lease` is still `--force`.
        let written = |t: &str| t.to_lowercase().split_whitespace().map(str::to_string).collect::<Vec<_>>();
        let (small, large) = (written(self.pattern), written(&self.line));
        let within = small.iter().all(|w| large.contains(w));
        if matches_as(r, &self.line, how) {
            return within || !matches_as(r, self.pattern, how);
        }
        let above: Vec<&Run> = std::iter::successors(r.by, |b| runs[*b].by).take(10).map(|b| &runs[b]).collect();
        let started = |w: &Run| above.iter().any(|a| a.program == w.program);
        if self.chain.len() > 1 && self.chain[..self.chain.len() - 1].iter().all(started) && matches_as(r, &line_of(last), how) {
            return true;
        }
        // "Dùng uv, không dùng python": `uv run python a.py` is how that is done.
        let interpreter = matches!(r.program.as_str(), "python" | "python3" | "py" | "node" | "ruby" | "php");
        interpreter && self.chain.len() == 1 && above.iter().any(|a| matches_as(a, &self.line, how))
    }
}

/// Whether this command breaks a ban on `git commit` by committing itself, and is no
/// Git: `npm version patch`.
fn commits_too(c: &Command, r: &Run, pattern: &str) -> bool {
    pattern.trim().eq_ignore_ascii_case("git commit") && !r.away && r.program != "git" && line::commits_itself(r, c.folder(r))
}

/// A forbidden command among those of `c`, as the shell runs it: the run, when
/// it is one. A command that is only mentioned (`rg npm`, a commit message)
/// does not count.
fn command_breaks<'c>(c: &'c Command, pattern: &str, wanted: Option<&Wanted>) -> Option<Option<&'c Run>> {
    let free = |i: usize| wanted.is_some_and(|w| w.is(&c.runs, i));
    // `uv run app.py`, `./app.py`: Python runs it. (Who wants uv in its place
    // wants just that.)
    let by_python = |r: &Run| wanted.is_none() && pattern.eq_ignore_ascii_case("python") && [".py", ".pyw"].iter().any(|e| r.program.ends_with(e));
    if let Some((_, r)) = c.runs.iter().enumerate().find(|(i, r)| (run_matches(r, pattern) || by_python(r)) && !free(*i)) {
        return Some(Some(r));
    }
    if let Some(r) = c.runs.iter().find(|r| wanted.is_none() && commits_too(c, r, pattern)) {
        return Some(Some(r));
    }
    // `bash deploy.sh`, `python tools/xoa.py` under a rule that names the script.
    let first = pattern.split_whitespace().next().unwrap_or("");
    if first.contains(['.', '/', '\\']) {
        if let Some((_, r)) = c.runs.iter().enumerate().find(|(i, r)| !free(*i) && scripts::as_command(r).is_some_and(|s| run_matches(&s, pattern))) {
            return Some(Some(r));
        }
    }
    // `retry git push`: a program nobody here knows, given the command word by
    // word.
    let several = pattern.split_whitespace().filter(|w| w.chars().any(char::is_alphanumeric)).count() > 1;
    let handed = |r: &Run| {
        !knows(&r.program) && launchers::start(&r.words()).is_none() && (0..r.args.len().min(12)).any(|k| {
            let inner = Run { program: command_risk::program_name(&r.args[k].text), head: r.args[k].clone(), args: r.args[k + 1..].to_vec(), dynamic: false, ..r.clone() };
            !r.args[k].quoted && !r.args[k].text.is_empty() && run_matches(&inner, pattern)
        })
    };
    if let Some(r) = c.runs.iter().find(|r| several && wanted.is_none() && handed(r)) {
        return Some(Some(r));
    }
    // Behind an option of a launcher nobody here knows: by its words.
    let guessed = |r: &Run| launchers::start(&r.words()).is_some_and(|s| !s.sure);
    if let Some((_, r)) = c.runs.iter().enumerate().find(|(i, r)| guessed(r) && !free(*i) && by_words(&r.args.iter().map(|a| a.text.as_str()).collect::<Vec<_>>().join(" "), pattern)) {
        return Some(Some(r));
    }
    // Not understood, or run by a name nobody can know: by its words alone.
    let clear = command_risk::segments(&c.text, c.dialect).1;
    let unknown = !clear || c.typed() && c.runs.iter().any(|r| r.dynamic);
    let text = || if c.typed() { c.text.clone() } else { c.runs.iter().map(line_of).collect::<Vec<_>>().join("\n") };
    (unknown && wanted.is_none() && !c.runs.iter().all(only_mentions) && by_words(&text(), pattern)).then_some(None)
}

/// The loosest reading: the pattern's words in this order, whatever stands
/// between them.
fn by_words(text: &str, pattern: &str) -> bool {
    command_matches(text, pattern) || command_matches(&loose(text), pattern)
}

/// Whether `path` is one `pattern` speaks of, or a wildcard that may reach one:
/// `C:\Users\PC\Documents\Ke*\so.xlsx` may be `…\KeToan\so.xlsx`.
pub(super) fn may_be(path: &Path, pattern: &str) -> bool {
    // (Windows names a file that is there `\\?\D:\…`: that `?` stands for nothing.)
    let p = crate::workspaces::clean_win_path(path);
    let (path, written) = (Path::new(&p), pattern.trim());
    let pattern = super::reach::spelled_out(written);
    let pattern = pattern.as_ref();
    if !p.contains(['*', '?']) {
        // (The folder it names may be a link: then the file lies elsewhere.)
        let as_called = || {
            let mut called = PathBuf::new();
            path.components().for_each(|c| if c == Component::ParentDir { _ = called.pop() } else { called.push(c) });
            called
        };
        return path_matches(&real_path(path), pattern) || path_matches(&as_called(), pattern);
    }
    let lit = norm_path(written.split(['*', '?']).next().unwrap_or("")).trim_end_matches('/').to_string();
    // A place the owner has written out with its drive holds loosely, any other by its names.
    let absolute = pattern == written && (lit.starts_with('/') || lit.as_bytes().get(1) == Some(&b':'));
    let prefix = norm_path(p.split(['*', '?']).next().unwrap_or(""));
    if absolute {
        prefix.len() >= 3 && (lit.starts_with(&prefix) || prefix.starts_with(&lit))
    } else {
        // `cat .e*` may reach `.env`; else the wildcard path itself is read as
        // a path (`Remove-Item *.xlsx` under `*.xlsx`).
        let last = |t: &str| t.trim_end_matches(['/', '*']).rsplit('/').next().unwrap_or("").to_string();
        let (name, want) = (norm_path(p.rsplit(['/', '\\']).next().unwrap_or("")), last(&norm_path(pattern)));
        let glob = format!("^{}$", regex::escape(&name).replace(r"\*", ".*").replace(r"\?", "."));
        let reaches = !want.contains(['*', '?']) && !want.is_empty() && name.chars().any(char::is_alphanumeric) && regex::Regex::new(&glob).is_ok_and(|r| r.is_match(&want));
        reaches || path_matches(Path::new(&p.replace(['*', '?'], "x")), pattern)
    }
}

// ------------------------------------------------------------------- files

/// What a call does to one file.
struct FileChange {
    path: PathBuf,
    /// The file as it is, when it is text that can be read.
    before: Option<String>,
    /// The file as it will be; `None` when that cannot be told here.
    after: Option<String>,
    /// What is taken out and what is put in.
    pairs: Vec<(String, String)>,
    /// The first of them is a new text that takes the place of nobody knows what:
    /// `s[:i] + new + s[j:]`.
    unplaced: bool,
    exists: bool,
    deleted: bool,
    /// It goes to another place.
    moved: bool,
    /// The link it was called by, when what is written goes through one. (Of a link
    /// that is deleted or moved `path` is the link itself.)
    link: Option<PathBuf>,
}

impl FileChange {
    fn new(path: PathBuf) -> Self {
        let exists = std::fs::symlink_metadata(&path).is_ok();
        let before = std::fs::metadata(&path).ok().filter(|m| m.is_file() && m.len() < 4_000_000).and_then(|_| std::fs::read(&path).ok()).and_then(|b| crate::tools::text_file::decode(&b).ok()).map(|(t, _)| t);
        Self { path, after: before.clone().or(Some(String::new())).filter(|_| !exists || before.is_some()), before, pairs: Vec::new(), unplaced: false, exists, deleted: false, moved: false, link: None }
    }

    /// The link that goes, where it is one.
    fn itself(&self) -> Option<PathBuf> {
        Some(&self.path).filter(|_| self.deleted || self.moved).and_then(|p| link_itself(p))
    }

    /// What is deleted or moved, as Windows reaches it.
    fn place(&self) -> PathBuf {
        self.itself().unwrap_or_else(|| real_path(&self.path))
    }

    fn replace(&mut self, old: &str, new: &str, all: bool) {
        self.pairs.push((old.to_string(), new.to_string()));
        self.after = self.after.take().and_then(|t| match (old.is_empty(), t.contains(old)) {
            (true, _) => Some(format!("{t}{new}")),
            (false, true) => Some(if all { t.replace(old, new) } else { t.replacen(old, new, 1) }),
            // The tool finds the place more leniently than this does.
            (false, false) => None,
        });
    }

    fn whole(&mut self, text: String) {
        self.pairs.push((self.before.clone().unwrap_or_default(), text.clone()));
        self.after = Some(text);
    }

    /// A new text that takes the place of some of the file, or of all of it: it is
    /// not laid on top of what is there, or a file written anew would be as long as
    /// the old and the new one together.
    fn somewhere(&mut self, new: &str) {
        if !self.exists {
            return self.replace("", new, false);
        }
        self.pairs.push((self.before.clone().unwrap_or_default(), new.to_string()));
        (self.after, self.unplaced) = (None, true);
    }

    /// What of `b` such a new text has from the file itself: the lines that stand
    /// there already, or begin like one that does up to that word (`let a: any;` for
    /// `let a: any = 1;`). An `any` elsewhere in the file excuses no new one.
    fn held(&self, b: &checks::Ban) -> String {
        let ext = self.ext();
        let mut there: Vec<&str> = self.before.as_deref().unwrap_or("").lines().collect();
        let mut out: Vec<&str> = self.pairs.iter().skip(1).map(|(old, _)| old.as_str()).collect();
        for l in self.pairs.first().map_or("", |(_, new)| new.as_str()).lines().filter(|l| !l.trim().is_empty()) {
            let begins = || {
                let hit = b.added("", l, &ext)?;
                let word = hit.trim_end_matches(|c: char| !c.is_alphanumeric());
                let at = l.find(word).filter(|_| !word.is_empty())?;
                let word_ends = |from: usize| l[from..].find(|c: char| !c.is_alphanumeric() && c != '_').map_or(l.len(), |i| from + i);
                let mut end = word_ends(at + word.len());
                // `console.log(` begins every such line: the next word tells which.
                if !word.contains(' ') && !l[..at].contains(char::is_alphanumeric) {
                    end = word_ends(l[end..].find(char::is_alphanumeric).map_or(l.len(), |i| end + i));
                }
                there.iter().position(|t| t.trim_start().starts_with(l[..end].trim_start()))
            };
            let same = there.iter().position(|t| t.trim() == l.trim()).or_else(begins);
            out.extend(same.map(|k| there.swap_remove(k)));
        }
        out.join("\n")
    }

    fn ext(&self) -> String {
        checks::ext_of(&self.path.to_string_lossy())
    }

    fn old(&self) -> String {
        self.pairs.iter().map(|(o, _)| o.as_str()).collect::<Vec<_>>().join("\n")
    }

    fn new_text(&self) -> String {
        self.pairs.iter().map(|(_, n)| n.as_str()).collect::<Vec<_>>().join("\n")
    }

    /// All of the file before and after, where both are known (`any = 1` says
    /// little without what stands in front of it), else what is taken out and
    /// put in.
    fn texts(&self) -> (String, String) {
        match (&self.before, &self.after) {
            (Some(b), Some(a)) if self.exists && !self.deleted => (b.clone(), a.clone()),
            _ => (self.old(), self.new_text()),
        }
    }
}

/// The files the file tools change.
fn file_changes(name: &str, args: &Value, scope: &WorkspaceScope) -> Vec<FileChange> {
    let full = |raw: &str| crate::workspaces::resolve_scoped_path(raw.trim(), scope).unwrap_or_else(|_| PathBuf::from(raw.trim()));
    let link = |raw: &str| crate::tools::patch::link_at(raw, scope);
    let new_keys = ["new_text", "new_string", "new_str", "replace", "new", "content"];
    let old_keys = ["old_text", "old_string", "old_str", "old", "search"];
    let path = text_arg(args, &["path", "file_path"]);
    match name {
        "write_file" => {
            let mut c = FileChange { link: link(&path), ..FileChange::new(full(&path)) };
            c.whole(match args.get("content").or_else(|| args.get("text")) {
                Some(Value::String(t)) => t.clone(),
                Some(v) => v.to_string(),
                None => String::new(),
            });
            vec![c]
        }
        "edit_file" => {
            let mut c = FileChange { link: link(&path), ..FileChange::new(full(&path)) };
            let all = |v: &Value| v.get("replace_all").and_then(Value::as_bool).unwrap_or(false);
            match args.get("edits").and_then(Value::as_array) {
                Some(list) => list.iter().for_each(|e| c.replace(&text_arg(e, &old_keys), &text_arg(e, &new_keys), all(e))),
                None => c.replace(&text_arg(args, &old_keys), &text_arg(args, &new_keys), all(args)),
            }
            vec![c]
        }
        "apply_patch" => {
            use crate::tools::patch::Effect;
            let Some(effects) = crate::tools::patch::effects(args) else {
                // It will be refused as it stands; its words still count.
                let mut out: Vec<FileChange> = crate::tools::patch::touched(args, scope).into_iter().map(FileChange::new).collect();
                let words = strings_except(args, &old_keys);
                match out.first_mut() {
                    Some(c) => c.pairs.push((String::new(), words)),
                    None => {
                        let mut c = FileChange::new(PathBuf::from(&scope.project_path));
                        c.pairs.push((String::new(), words));
                        out.push(c);
                    }
                }
                return out;
            };
            let mut out: Vec<FileChange> = Vec::new();
            for (raw, effect) in effects {
                // A link goes itself, and what comes in its stead is a file of its own.
                let goes = matches!(effect, Effect::Deleted | Effect::MovedTo(_));
                let (itself, through) = match link(&raw) {
                    Some(l) if goes || out.iter().any(|c| c.path == l) => (Some(l), None),
                    l => (None, l),
                };
                let p = itself.unwrap_or_else(|| full(&raw));
                let i = out.iter().position(|c| c.path == p).unwrap_or_else(|| {
                    out.push(FileChange { link: through, ..FileChange::new(p) });
                    out.len() - 1
                });
                match effect {
                    Effect::Text { old, new } => out[i].replace(&old, &new, false),
                    Effect::Added(t) => out[i].replace("", &t, false),
                    Effect::Deleted => out[i].deleted = true,
                    Effect::MovedTo(to) => {
                        out[i].moved = true;
                        out.push(FileChange::new(full(&to)));
                    }
                }
            }
            out
        }
        _ => Vec::new(),
    }
}

/// Options of package managers whose next word is their value, no library.
const OF_LIBRARIES: &[&str] = &[
    "--prefix", "-C", "--dir", "--cwd", "--workspace", "--filter", "-F", "--registry", "--loglevel", "--reporter", "--omit", "--include", "--cache", "--tag", "--before", "--userconfig", "--install-strategy", "--progress", "--features", "--package", "-p", "--path", "--git", "--branch", "--rev", "--manifest-path",
    "--rename", "--target", "--index-url", "--extra-index-url", "-i", "-c", "--constraint", "-t", "-f", "--find-links", "--python", "--platform", "--trusted-host", "--timeout", "--retries", "--proxy", "--group", "-G", "--source", "--optional", "--extra", "--index", "--default-index", "--version", "-v", "--framework", "-n", "--name", "--root",
    "--requirement", "--project", "--directory", "--modules-folder", "--network-timeout",
];

/// A library a command adds to a project or the PC. One the project lists
/// already is none, nor the project itself (`pip install -e .`).
fn adds_library(r: &Run, base: Option<&Path>) -> Option<String> {
    let program = launchers::program(&r.head.text);
    let program = program.trim_end_matches('3');
    let python = matches!(program, "pip" | "pipx" | "pipenv" | "uv" | "conda" | "mamba" | "micromamba" | "poetry" | "pdm" | "rye");
    // `-w web` names a workspace for npm, for pnpm `-w` is the root. Behind `-r`
    // and `-e` stands a file or a folder that is there already.
    let valued = |a: &str| OF_LIBRARIES.contains(&a) && !(a == "-v" && program != "gem" && program != "dotnet") || a == "-w" && program == "npm" || a == "-E" && program == "poetry" || python && matches!(a, "-r" | "--requirements" | "-e" | "--editable" | "--file");
    let mut words: Vec<String> = Vec::new();
    let mut dir: Option<&str> = None;
    let mut i = 0;
    while let Some(a) = r.args.get(i).map(|a| a.text.as_str()) {
        i += 1;
        if a == "--" {
            break;
        }
        if !a.starts_with('-') {
            words.push(a.to_string());
        } else if valued(a) {
            let value = r.args.get(i).map(|v| v.text.as_str());
            if matches!(a, "--prefix" | "-C" | "--dir" | "--cwd" | "--project" | "--directory") {
                dir = value;
            }
            // `-e git+https://…`
            words.extend(value.filter(|v| matches!(a, "-e" | "--editable") && v.contains("://")).map(str::to_string));
            i += 1;
        }
    }
    let w = |i: usize| words.get(i).map(|s| s.to_ascii_lowercase()).unwrap_or_default();
    let (first, second) = (w(0), w(1));
    let at = match (program, first.as_str(), second.as_str()) {
        ("npm", "install" | "i" | "add" | "in" | "ins", _) | ("pnpm" | "bun", "add" | "install" | "i", _) | ("yarn" | "cargo" | "poetry" | "uv" | "bundle" | "pdm" | "rye" | "pixi" | "deno", "add", _) => 1,
        ("pip" | "pipx" | "pipenv" | "conda" | "mamba" | "micromamba" | "gem" | "luarocks" | "nuget" | "expo", "install", _) => 1,
        ("composer", "require", _) | ("go", "get", _) => 1,
        ("uv", "pip", "install") => 2,
        ("yarn" | "composer", "global", "add" | "require") | ("flutter" | "dart", "pub", "add") | ("dotnet", "package", "add") => 2,
        ("yarn", "workspace", _) if w(2) == "add" => 3,
        ("dotnet", "add", _) => words.iter().position(|x| x == "package")? + 1,
        // `go mod edit -require=a.b/c@v1`
        ("go", "mod", "edit") => return r.args.iter().find_map(|a| a.text.trim_start_matches('-').strip_prefix("require=").map(str::to_string)),
        // `npm pkg set dependencies.lodash=4`
        ("npm" | "pnpm", "pkg", "set") => return words.iter().skip(2).find(|w| w.to_lowercase().contains("dependencies.") && w.contains('=')).cloned(),
        _ => return None,
    };
    // `npm install` alone brings what the project lists already.
    let base = dir.map_or(base.map(Path::to_path_buf), |d| base.map(|b| b.join(d)));
    let listed = base.map(|b| listed_libraries(&b)).unwrap_or_default();
    let name = |n: &str| -> String {
        let n = if python { n.split(['=', '<', '>', '~', '!', '[', ';', ' ', '@']).next().unwrap_or(n) } else { n };
        // `vendor/pkg:^2`, `dev:http:^1`
        let n = if matches!(program, "composer" | "flutter" | "dart") { n.trim_start_matches("dev:").split(':').next().unwrap_or(n) } else { n };
        // react@18, @types/node@20
        n.char_indices().skip(1).find(|(_, c)| *c == '@').map_or(n, |(i, _)| &n[..i]).to_lowercase()
    };
    let old = |n: &String| {
        let own = matches!(n.as_str(), "pip" | "setuptools" | "wheel") && python || python && (n.starts_with('.') || n.ends_with(".whl")) || program == "go" && (n.starts_with("./") || matches!(n.as_str(), "." | "all"));
        own || listed.contains(&name(n))
    };
    words.get(at..).unwrap_or(&[]).iter().rev().find(|n| !old(n)).cloned()
}

/// The libraries the project at `dir` lists, in small letters.
fn listed_libraries(dir: &Path) -> Vec<String> {
    let up = |names: &[&str]| dir.ancestors().take(6).find_map(|d| names.iter().map(|n| d.join(n)).find(|p| p.is_file()));
    let files = [
        up(&["package.json"]), up(&["pyproject.toml"]), up(&["requirements.txt"]), up(&["Cargo.toml"]), up(&["go.mod"]), up(&["Pipfile"]), up(&["pubspec.yaml"]), up(&["composer.json"]), up(&["Gemfile"]), up(&["build.gradle", "build.gradle.kts"]), up(&["pom.xml"]),
    ];
    let read = |p: &PathBuf| std::fs::read_to_string(p).ok().and_then(|t| libraries(&p.to_string_lossy(), &t));
    files.iter().flatten().filter_map(read).flatten().map(|d| d.to_lowercase()).collect()
}

/// The names of libraries a manifest lists; `None` for other files. Those of
/// Gradle, Maven, Pipenv and Flutter as well, which [`checks::dependencies`] does not
/// read.
pub(super) fn libraries(path: &str, text: &str) -> Option<Vec<String>> {
    use std::sync::LazyLock;
    static GRADLE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r#"(?m)(?:^|[{;])\s*(?:\w*(?:[iI]mplementation|[aA]pi|[cC]ompile|[cC]ompileOnly|[rR]untimeOnly|[aA]nnotationProcessor)|kapt\w*|ksp\w*|classpath|coreLibraryDesugaring)\b[\s(]+(?:(?:enforcedPlatform|platform)\s*\(\s*)?(?:["']([^"':\s]+:[^"':\s]+)|group\s*[:=]\s*["']([^"']+)["']\s*,\s*name\s*[:=]\s*["']([^"']+)|(libs\.[\w.]+)|kotlin\(\s*["']([\w-]+))"#).expect("gradle")
    });
    static MAVEN: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?s)<dependency>(.*?)</dependency>").expect("maven"));
    static PART: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"<(?:groupId|artifactId)>\s*([^<\s]+)").expect("part"));
    static QUOTED: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r#"["']([A-Za-z0-9][\w.-]*)"#).expect("quoted"));
    let mut parts = path.rsplit(['/', '\\']).map(str::to_ascii_lowercase);
    let (name, folder) = (parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
    // The lines below one of these headings of a TOML file.
    let below = |heads: &[&str]| {
        let mut inside = false;
        let mut out: Vec<String> = Vec::new();
        for l in text.lines().map(str::trim).filter(|l| !l.starts_with('#')) {
            match l.strip_prefix('[').and_then(|l| l.split(']').next()).filter(|_| !inside || !l.contains(['"', '\'', ',', '{'])) {
                Some(head) => inside = heads.contains(&head.trim()),
                None if inside => out.push(l.to_string()),
                None => {}
            }
        }
        out
    };
    let keys = |heads: &[&str]| below(heads).iter().filter_map(|l| l.split_once('=')).map(|(k, _)| k.trim().trim_matches(['"', '\'']).to_lowercase()).collect::<Vec<_>>();
    Some(match name.as_str() {
        "build.gradle" | "build.gradle.kts" => GRADLE.captures_iter(text).map(|c| c.iter().skip(1).flatten().map(|m| m.as_str()).collect::<Vec<_>>().join(":")).collect(),
        // (What it leaves out stands further down in it.)
        "pom.xml" => MAVEN.captures_iter(text).map(|c| PART.captures_iter(&c[1]).take(2).map(|p| p[1].to_string()).collect::<Vec<_>>().join(":")).collect(),
        "pipfile" => keys(&["packages", "dev-packages"]),
        "libs.versions.toml" => keys(&["libraries"]),
        "pubspec.yaml" => {
            let (mut inside, mut depth) = (false, None);
            let mut out = Vec::new();
            for l in text.lines().filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#')) {
                let (deep, key) = (l.len() - l.trim_start().len(), l.trim().split(':').next().unwrap_or(""));
                if deep == 0 {
                    (inside, depth) = (matches!(key, "dependencies" | "dev_dependencies" | "dependency_overrides"), None);
                } else if inside && *depth.get_or_insert(deep) == deep {
                    out.push(key.to_string());
                }
            }
            out
        }
        // requirements/dev.txt
        n if folder == "requirements" && n.ends_with(".txt") || n.ends_with("requirements.txt") => checks::dependencies("requirements.txt", text)?,
        // [dependency-groups] dev = ["pytest"]
        "pyproject.toml" => {
            let more = below(&["dependency-groups", "project.optional-dependencies"]);
            let more = more.iter().filter(|l| !l.contains("include-group")).flat_map(|l| QUOTED.captures_iter(l).map(|m| m[1].to_string()).collect::<Vec<_>>());
            checks::dependencies(path, text)?.into_iter().chain(more).collect()
        }
        _ => checks::dependencies(path, text)?,
    })
}

/// Libraries a change of a manifest adds.
fn new_libraries(c: &FileChange) -> Vec<String> {
    added_to(&c.path.to_string_lossy(), c)
}

/// ... when the file is read as `name`.
fn added_to(name: &str, c: &FileChange) -> Vec<String> {
    let before = c.before.as_deref().unwrap_or("");
    if libraries(name, "{}").is_none() {
        return Vec::new();
    }
    let was = libraries(name, before).unwrap_or_default();
    if let Some(is) = c.after.as_deref().and_then(|t| libraries(name, t)) {
        return is.into_iter().filter(|d| !was.contains(d)).collect();
    }
    // The whole file cannot be told: lines that look like one more library.
    static LINE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r#"^\s*"?(@?[\w./-]+)"?\s*[:=]\s*(?:"[~^]?(?:\d|\*|latest|workspace:|npm:|file:|git)|\{.*(?:version|path|git))"#).expect("dependency line"));
    let (old, new) = (format!("{before}\n{}", c.old()), c.new_text());
    let lines = new.lines().filter_map(|l| LINE.captures(l)).map(|m| m[1].to_string()).filter(|n| !old.contains(&format!("\"{n}\"")) && !old.contains(&format!("{n} =")) && !matches!(n.as_str(), "version" | "edition" | "rust-version" | "node" | "npm"));
    // (Where every line stands for itself, a part of the file is read like all of it.)
    let gone = libraries(name, &c.old()).unwrap_or_default();
    lines.chain(libraries(name, &new).unwrap_or_default().into_iter().filter(|n| !was.contains(n) && !gone.contains(n))).collect()
}

/// The libraries a program, or a filter of jq, puts into a manifest it has read:
/// `p.dependencies.zod = '3'`, `d['dependencies'].update({'zod': '3'})`.
fn set_in(text: &str) -> Vec<String> {
    use std::sync::LazyLock;
    static ONE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r#"(?i)(?:dependencies|\bpackages)["'\])]*(?:\s*,\s*\{\s*\}\s*\)|\s*(?:\|\||\?\?)=?\s*\{\s*\}\s*\))?\s*(?:\.\s*["']?|\[\s*["'])(@?[\w./-]+)["']?\s*\]?\s*=[^=>]"#).expect("one"));
    static LISTED: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r#"(?i)dependencies["'\])]*\s*\.\s*(?:append|push|add|insert|unshift)\(\s*(?:\d+\s*,\s*)?["'](@?[A-Za-z][\w./-]*)"#).expect("listed"));
    static OBJECT: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r#"(?i)dependencies["'\])]*\s*(?:\.\s*update\(|[+|]?=|,|:)\s*(?:\.\s*\+\s*)?\{([^{}]*)\}"#).expect("object"));
    static PAIR: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r#"["']?(@?[\w./-]+)["']?\s*:\s*["'`](?:[~^<>=]*\d|\*|latest|workspace:|npm:|file:|git)"#).expect("pair"));
    let objects = OBJECT.captures_iter(text).flat_map(|o| PAIR.captures_iter(o.get(1).map_or("", |m| m.as_str())).map(|m| m[1].to_string()).collect::<Vec<_>>());
    ONE.captures_iter(text).chain(LISTED.captures_iter(text)).map(|m| m[1].to_string()).chain(objects).collect()
}

/// A pattern of sed as one for this program. In sed's plain form `(`, `{`, `|`, `+`
/// and `?` are signs only behind a backslash.
fn of_sed(pattern: &str, extended: bool, any_case: bool) -> Option<regex::Regex> {
    const SIGNS: &str = "(){}|+?";
    let mut out = String::from(if any_case { "(?i)" } else { "" });
    let mut c = pattern.chars().peekable();
    while let Some(x) = c.next() {
        match x {
            '\\' => match c.next()? {
                n if !extended && SIGNS.contains(n) => out.push(n),
                '<' | '>' => out.push_str(r"\b"),
                n => out.extend(['\\', n]),
            },
            x if !extended && SIGNS.contains(x) || x == '{' && !c.peek().is_some_and(|n| n.is_ascii_digit()) => out.extend(['\\', x]),
            x => out.push(x),
        }
    }
    regex::Regex::new(&out).ok().filter(|_| !pattern.is_empty())
}

/// What stands in the place of a match: `\1` and `&` of sed, `$1` of Perl.
fn in_place_of(m: &regex::Captures, with: &str, perl: bool) -> String {
    let group = |k: char| k.to_digit(10).and_then(|k| m.get(k as usize)).map_or("", |g| g.as_str());
    let mut out = String::new();
    let mut c = with.chars().peekable();
    while let Some(x) = c.next() {
        match x {
            '\\' => match c.next() {
                Some(k) if k.is_ascii_digit() => out.push_str(group(k)),
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                n => out.extend(n),
            },
            '&' if !perl => out.push_str(group('0')),
            '$' if perl && c.peek().is_some_and(|n| n.is_ascii_digit()) => out.push_str(c.next().map_or("", group)),
            x => out.push(x),
        }
    }
    out
}

/// `text` behind a script of sed or Perl that puts words in the place of others and
/// adds or takes out lines; `None` for any other. `whole`: it is given all of the
/// text at once (`perl -0777`).
fn after_sed(script: &str, text: &str, extended: bool, perl: bool, whole: bool) -> Option<String> {
    // Up to the next `mark`; behind a backslash that is no end.
    fn upto(c: &[char], at: &mut usize, mark: char) -> Option<String> {
        let mut out = String::new();
        loop {
            let x = *c.get(*at)?;
            *at += 1;
            if x == mark {
                return Some(out);
            }
            out.push(x);
            if x == '\\' {
                let next = *c.get(*at)?;
                *at += 1;
                if next == mark {
                    out.pop();
                }
                out.push(next);
            }
        }
    }
    let c: Vec<char> = script.chars().collect();
    let mut lines: Vec<String> = if whole { vec![text.to_string()] } else { text.lines().map(str::to_string).collect() };
    let mut at = 0;
    while let Some(x) = c.get(at).copied() {
        if x.is_whitespace() || x == ';' {
            at += 1;
            continue;
        }
        // Of which lines it speaks: `3`, `2,5`, `2,$`, `$`, `/x/`.
        let mut on: Box<dyn Fn(usize, usize, &str) -> bool> = Box::new(|_: usize, _: usize, _: &str| true);
        if x.is_ascii_digit() {
            let n: String = c[at..].iter().take_while(|d| d.is_ascii_digit()).collect();
            at += n.len();
            let n: usize = n.parse().ok()?;
            let to: String = if c.get(at) == Some(&',') { c[at + 1..].iter().take_while(|d| d.is_ascii_digit() || **d == '$').collect() } else { String::new() };
            at += if to.is_empty() { 0 } else { to.len() + 1 };
            let last = match to.as_str() {
                "" => n,
                "$" => usize::MAX,
                to => to.parse().ok()?,
            };
            on = Box::new(move |i: usize, _: usize, _: &str| (n..=last.max(n)).contains(&(i + 1)));
        } else if x == '$' {
            at += 1;
            on = Box::new(|i: usize, all: usize, _: &str| i + 1 == all);
        } else if x == '/' {
            at += 1;
            let re = of_sed(&upto(&c, &mut at, '/')?, extended, false)?;
            on = Box::new(move |_: usize, _: usize, l: &str| re.is_match(l));
        }
        while c.get(at) == Some(&' ') {
            at += 1;
        }
        let what = *c.get(at)?;
        at += 1;
        let all = lines.len();
        match what {
            's' => {
                let mark = *c.get(at)?;
                at += 1;
                let (from, to) = (upto(&c, &mut at, mark)?, upto(&c, &mut at, mark)?);
                let flags: String = c[at..].iter().take_while(|f| f.is_ascii_alphanumeric()).collect();
                at += flags.len();
                // (`s{a}{b}`; a replacement that is a program.)
                if "([{<".contains(mark) || flags.contains(['e', 'x', 'w']) {
                    return None;
                }
                let re = of_sed(&from, extended, flags.contains(['i', 'I']))?;
                for (_, l) in lines.iter_mut().enumerate().filter(|(i, l)| on(*i, all, l)) {
                    *l = re.replacen(l.as_str(), usize::from(!flags.contains('g')), |m: &regex::Captures| in_place_of(m, &to, perl)).into_owned();
                }
            }
            'a' | 'i' | 'c' if !perl => {
                while c.get(at).is_some_and(|x| matches!(x, ' ' | '\t')) {
                    at += 1;
                }
                // `a\` and a new line, `a\  x` with its blanks
                if c.get(at) == Some(&'\\') {
                    at += if c.get(at + 1) == Some(&'\n') { 2 } else { 1 };
                }
                let mut put = String::new();
                while let Some(x) = c.get(at).copied() {
                    at += 1;
                    match x {
                        '\n' => break,
                        '\\' => {
                            put.extend(c.get(at).map(|n| match n {
                                'n' => '\n',
                                't' => '\t',
                                n => *n,
                            }));
                            at += 1;
                        }
                        x => put.push(x),
                    }
                }
                lines = lines.into_iter().enumerate().flat_map(|(i, l)| match (on(i, all, &l), what) {
                    (false, _) => vec![l],
                    (_, 'a') => vec![l, put.clone()],
                    (_, 'i') => vec![put.clone(), l],
                    _ => vec![put.clone()],
                }).collect();
            }
            'd' if !perl => lines = lines.into_iter().enumerate().filter(|(i, l)| !on(*i, all, l)).map(|(_, l)| l).collect(),
            _ => return None,
        }
    }
    Some(lines.join("\n") + "\n")
}

/// The files `sed -i` and `perl -pi -e` change, as they are afterwards.
fn edited(r: &Run, base: Option<&Path>) -> Vec<FileChange> {
    let perl = r.program == "perl";
    if !perl && !matches!(r.program.as_str(), "sed" | "gsed") {
        return Vec::new();
    }
    // `-E` in `-Ei.bak`
    let short = |l: char| r.args.iter().any(|a| !a.quoted && a.text.strip_prefix('-').is_some_and(|o| !o.starts_with('-') && o.split('.').next().is_some_and(|o| o.contains(l))));
    let extended = perl || short('E') || short('r') || r.args.iter().any(|a| a.text == "--regexp-extended");
    let asks = |o: &str| o == "--expression" || o.starts_with('-') && !o.starts_with("--") && o.ends_with('e');
    let mut scripts: Vec<&str> = r.args.windows(2).filter(|w| !w[0].quoted && asks(&w[0].text)).map(|w| w[1].text.as_str()).collect();
    if scripts.is_empty() && !perl {
        scripts.extend(r.args.iter().find(|a| !a.text.is_empty() && (a.quoted || !a.text.starts_with('-'))).map(|a| a.text.as_str()));
    }
    let whole = r.args.iter().any(|a| !a.quoted && a.text.starts_with("-0"));
    let become_of = |e: Effect| {
        let mut f = FileChange::new(e.path);
        let text = scripts.iter().try_fold(f.before.clone().filter(|t| t.len() < 1_000_000)?, |t, s| after_sed(s, &t, extended, perl, whole))?;
        f.whole(text);
        Some(f)
    };
    effects(r, base).into_iter().filter(|e| e.role == Role::Writes && !e.some && !scripts.is_empty()).filter_map(become_of).collect()
}

// -------------------------------------------------------------------- git

/// The branch a repository stands on, after the steps of the same line that
/// change it (`git switch main; git commit`).
fn branch_at(c: &Command, upto: usize) -> Option<String> {
    let mut found: Option<String> = None;
    for r in c.runs[..upto].iter().filter(|r| r.program == "git") {
        let words = git_words(r);
        let ["checkout" | "switch", b, ..] = &words.iter().map(String::as_str).collect::<Vec<_>>()[..] else { continue };
        // `git checkout -- a.txt`, `git checkout .` bring files back.
        let files = r.args.iter().any(|a| a.text == "--") || *b == "." || git_folder(c, r).join(b).exists() && !r.args.iter().any(|a| matches!(a.text.as_str(), "-b" | "-B"));
        if !files {
            found = Some(b.to_string());
        }
    }
    found.or_else(|| {
        let dir = git_folder(c, &c.runs[upto]);
        crate::coding::project::git_root(&dir).and_then(|r| crate::coding::project::git_branch(&r))
    })
}

/// `git -C <folder>`, else where the command runs.
fn git_folder(c: &Command, r: &Run) -> PathBuf {
    let base = c.folder(r).map(Path::to_path_buf).unwrap_or_default();
    r.args.windows(2).find(|w| w[0].text == "-C").map(|w| base.join(&w[1].text)).unwrap_or(base)
}

/// The files in `dir` and three folders below it, so many at most.
fn walkdir_near(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut folders = vec![(dir.to_path_buf(), 0)];
    while let Some((d, deep)) = folders.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            if out.len() > 3_000 {
                return out;
            }
            match e.file_type() {
                Ok(t) if t.is_dir() && deep < 3 => folders.push((e.path(), deep + 1)),
                _ => out.push(e.path()),
            }
        }
    }
    out
}

/// The files a Git command takes in: what it stages, or what it commits.
#[derive(Default)]
struct Taken {
    files: Vec<PathBuf>,
    /// Git has them, and they were written since: whether they hold something
    /// else now is asked only of those that matter ([`has_changed`]).
    written: Vec<PathBuf>,
    /// Git has not said in time.
    unknown: bool,
}

fn taken_in(c: &Command, r: &Run, disk: &Disk) -> Taken {
    let dir = git_folder(c, r);
    let words = git_words(r);
    let Some((sub, named)) = words.split_first() else { return Taken::default() };
    // `-A`, also in `-fA`.
    let short = |c: char| r.args.iter().any(|a| !a.quoted && a.text.strip_prefix('-').is_some_and(|o| !o.starts_with('-') && o.contains(c)));
    let has = |o: &[&str]| r.args.iter().any(|a| !a.quoted && o.contains(&a.text.as_str()));
    let late = std::cell::Cell::new(false);
    let ask = |w: &[&str]| disk.git_surely(&dir, w).map_or_else(|_| { late.set(true); Vec::new() }, |l| l.to_vec());
    let path = |w: &String| dir.join(crate::workspaces::native_path(w));
    // (`ls-files --modified` and `diff` read all that was written, through the
    // filters of the repository: with large files that takes its time.)
    const WRITTEN: [&str; 5] = ["diff-files", "--name-only", "--diff-filter=d", "-z", "--"];
    let (mut files, mut written) = (Vec::new(), Vec::new());
    match sub.as_str() {
        _ if has(&["--dry-run"]) => {}
        "add" | "stage" | "update-index" if !has(&["-n"]) => {
            // (One that is only made now, or that Git ignores, is named all the same.)
            files.extend(named.iter().map(|w| disk.real(&path(w))));
            // Then Git takes what is ignored as well.
            let force = has(&["--force"]) || short('f') || r.args.iter().any(|a| a.text.to_ascii_lowercase().contains("core.excludesfile")) || r.env.iter().any(|e| e.starts_with("GIT_CONFIG"));
            let unknown = r.args.iter().any(|a| a.dynamic);
            if has(&["--all", "--update"]) || short('A') || short('u') || unknown || named.iter().any(|w| w.contains(['*', '?']) || w.starts_with(':') || path(w).is_dir()) {
                // (Without a path it is all of the repository, wherever it is said.)
                let paths: Vec<&str> = named.iter().map(String::as_str).filter(|w| !w.contains(['$', '%'])).collect();
                let paths = if paths.is_empty() { vec![":/"] } else { paths };
                written.extend(ask(&[&WRITTEN[..], &paths[..]].concat()));
                // (`-u` takes in what Git knows already, nothing new.)
                let known = (has(&["--update"]) || short('u')) && !has(&["--all"]) && !short('A') && !unknown;
                if !known {
                    let new = ["ls-files", "-z", "--full-name", "--others", "--exclude-standard", "--"];
                    let new: Vec<&str> = new.into_iter().filter(|w| !force || *w != "--exclude-standard").chain(paths).collect();
                    files.extend(ask(&new));
                }
                if force && crate::coding::project::git_root(&dir).is_none() {
                    // It is only made now (`git init && git add -f .`).
                    files.extend(walkdir_near(&disk.real(&dir)));
                }
            }
        }
        "commit" => {
            files.extend(ask(&["diff", "--cached", "--name-only", "--diff-filter=d", "-z"]));
            let all = r.args.iter().any(|a| a.text == "--all" || a.text.strip_prefix('-').is_some_and(|o| !a.quoted && !o.starts_with('-') && o.starts_with(|c: char| c.is_ascii_alphabetic()) && o.contains('a')));
            if all {
                written.extend(ask(&WRITTEN));
            }
            files.extend(named.iter().map(path).filter(|p| p.is_file()).map(|p| disk.real(&p)));
        }
        _ => {}
    }
    Taken { files, written, unknown: late.get() }
}

/// Whether what `file` holds is not what Git has of it.
fn has_changed(c: &Command, r: &Run, file: &Path, disk: &Disk) -> bool {
    disk.git_surely(&git_folder(c, r), &["diff", "--name-only", "-z", "--", &file.to_string_lossy()]).map_or(true, |l| !l.is_empty())
}

/// What of the files a rule keeps out of Git (`p`) these commands put into it:
/// where, the file, and what it holds when that is what matters. It is one of
/// [`UNTOLD`] when nobody can say whether there is such a file.
pub(super) fn into_git<'c>(p: &str, said: &str, commands: &'c [Command], disk: &Disk, home: &Home) -> Option<(&'c Command, &'c Run, PathBuf, &'static str)> {
    let git = || commands.iter().flat_map(|c| c.runs.iter().filter(|r| r.program == "git").map(move |r| (c, r)));
    if p != checks::SECRETS {
        let t = Target::new(p, said, home);
        return git().find_map(|(c, r)| {
            let all = taken_in(c, r, disk);
            let named = |f: &&PathBuf| t.meets(f) != Meets::No;
            let one = all.files.iter().find(named).or_else(|| all.written.iter().filter(named).find(|f| has_changed(c, r, f, disk)));
            one.map(|f| (c, r, f.clone(), "")).or_else(|| all.unknown.then(|| (c, r, PathBuf::new(), UNTOLD[0])))
        });
    }
    // What a commit takes in, as far as it is text of a sensible size, the
    // files that hold keys as a rule first.
    let mut taken: Vec<(&Command, &Run, PathBuf, bool)> = Vec::new();
    let mut untold = None;
    for (c, r) in git() {
        let all = taken_in(c, r, disk);
        taken.extend(all.files.into_iter().map(|f| (c, r, f, true)).chain(all.written.into_iter().map(|f| (c, r, f, false))));
        untold = untold.or(all.unknown.then(|| (c, r, PathBuf::new(), UNTOLD[0])));
    }
    let name = |f: &Path| f.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    let likely = |f: &Path| [".env", "secret", "credential", "config", "setting", "key", ".pem", ".ini", ".json", ".y"].iter().any(|w| name(f).contains(w));
    taken.sort_by_key(|(_, _, f, _)| !likely(f));
    // What stands in tests, examples and manuals is made up, when only
    // a name says that it is one ("password: hunter2").
    let made_up = |f: &Path| {
        let n = name(f);
        n.ends_with(".md") || ["example", "sample", "template", ".test.", ".spec.", "_test."].iter().any(|w| n.contains(w)) || n.starts_with("test_") || f.components().any(|c| matches!(c.as_os_str().to_string_lossy().to_lowercase().as_str(), "test" | "tests" | "__tests__" | "fixtures" | "examples" | "docs"))
    };
    let until = std::time::Instant::now() + LOOKED_THROUGH;
    for (c, r, f, new) in taken {
        if std::time::Instant::now() > until {
            return Some((c, r, PathBuf::new(), UNTOLD[1]));
        }
        let small = std::fs::metadata(&f).is_ok_and(|m| m.is_file() && m.len() < 400_000);
        let Some((text, _)) = small.then(|| std::fs::read(&f).ok()).flatten().and_then(|b| crate::tools::text_file::decode(&b).ok()) else { continue };
        let found = crate::tools::redact::secrets(&text);
        let kind = found.iter().map(|(_, _, k)| *k).find(|k| !made_up(&f) || !matches!(*k, "password" | "key or token" | "cookie" | "one-time code or PIN"));
        if let Some(kind) = kind.filter(|_| new || has_changed(c, r, &f, disk)) {
            return Some((c, r, f, kind));
        }
    }
    untold
}

/// Why nobody can say what a commit would take in: Git was too slow, or there
/// is more than can be looked through.
const UNTOLD: [&str; 2] = ["Git has not said in time what this takes in", "this takes in more files than can be looked through at once"];
/// So long are files looked through for keys before a commit.
const LOOKED_THROUGH: Duration = Duration::from_secs(if cfg!(test) { 60 } else { 6 });

/// The words of a git command from its subcommand on, options left out.
pub(super) fn git_words(r: &Run) -> Vec<String> {
    let mut out = Vec::new();
    let mut skip = false;
    for a in &r.args {
        if skip {
            skip = false;
            continue;
        }
        if a.text.starts_with('-') && !a.quoted {
            // `-c` is a setting in front of the subcommand, a new branch behind it.
            skip = if out.is_empty() { matches!(a.text.as_str(), "-C" | "-c" | "--git-dir" | "--work-tree") } else { matches!(a.text.as_str(), "-o" | "--push-option" | "--repo" | "--receive-pack") };
            continue;
        }
        out.push(a.text.clone());
    }
    out
}

/// Whether `to` holds commits the branch `on` does not have. Its own remote one
/// brings nothing new to it, and neither does what lies behind it.
fn brings_more(dir: &Path, to: &str, on: &str) -> bool {
    let to = to.trim_start_matches("refs/heads/").trim_start_matches("refs/remotes/");
    // (`main~2`, `origin/main`, `main@{1}`, `@{u}`)
    let name = to.split(['~', '^', '@']).next().unwrap_or("").rsplit('/').next().unwrap_or("");
    if name.is_empty() || to.starts_with('-') || name.eq_ignore_ascii_case(on) || matches!(name, "HEAD" | "ORIG_HEAD" | "FETCH_HEAD") {
        return false;
    }
    !lies_behind(dir, to, on)
}

/// Whether `new` holds the commit `old` already, or is the same one. Not when Git
/// knows no such commit (yet).
pub(super) fn lies_behind(dir: &Path, old: &str, new: &str) -> bool {
    let mut cmd = crate::coding::git::command(dir);
    cmd.arg("-C").arg(dir).args(["merge-base", "--is-ancestor", old, new]).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    // (0: it does, 1: it does not, else: there is no such commit.)
    cmd.status().is_ok_and(|s| s.code() == Some(0))
}

fn is_branch(dir: &Path, name: &str) -> bool {
    let mut cmd = crate::coding::git::command(dir);
    cmd.arg("-C").arg(dir).args(["show-ref", "--verify", "--quiet"]).arg(format!("refs/heads/{}", name.trim_start_matches("refs/heads/"))).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    cmd.status().is_ok_and(|s| s.success())
}

/// The branch this command of Git sets to other commits without committing or
/// merging: `git reset --hard f`, `git checkout -B main`, `git branch -f main
/// f`, `git push origin f:main`.
fn moved_branch(c: &Command, i: usize, words: &[String], is: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let r = &c.runs[i];
    let dir = git_folder(c, r);
    let has = |o: &[&str]| r.args.iter().any(|a| o.contains(&a.text.as_str()));
    let value = |o: &[&str]| r.args.windows(2).find(|w| o.contains(&w[0].text.as_str())).map(|w| w[1].text.clone());
    // Where it is to point to: `HEAD`, and nothing at all, is the branch one
    // stands on.
    let place = |t: Option<&String>| -> Option<String> {
        let t = t.map_or("HEAD", String::as_str);
        match t.strip_prefix("HEAD").or_else(|| t.strip_prefix('@')).filter(|r| r.is_empty() || r.starts_with(['~', '^'])) {
            Some(rest) => branch_at(c, i).map(|b| format!("{b}{rest}")),
            None => Some(t.to_string()),
        }
    };
    match words.first().map(String::as_str)? {
        // Onto another branch. (A commit named by its number is where this one
        // was before, mostly.)
        "reset" => {
            let to = words.get(1).filter(|t| is_branch(&dir, t))?;
            branch_at(c, i).and_then(|on| is(&on).filter(|_| brings_more(&dir, to, &on)))
        }
        sub @ ("checkout" | "switch") => {
            let b = value(if sub == "checkout" { &["-B"] } else { &["-C", "--force-create"] })?;
            let to = place(words.iter().skip(1).find(|w| **w != b))?;
            is(&b).filter(|_| brings_more(&dir, &to, &b))
        }
        "branch" if has(&["-f", "--force"]) && words.len() > 1 => {
            let to = place(words.get(2))?;
            is(&words[1]).filter(|_| brings_more(&dir, &to, &words[1]))
        }
        "update-ref" if !has(&["-d"]) => {
            let to = place(words.get(2))?;
            is(words.get(1)?).filter(|b| brings_more(&dir, &to, b))
        }
        // `f:main`: another branch is laid onto it.
        "push" | "fetch" => words.get(2..).unwrap_or(&[]).iter().filter_map(|x| x.trim_start_matches('+').split_once(':')).find_map(|(from, to)| {
            let from = if from == "HEAD" || from == "@" { branch_at(c, i).unwrap_or_default() } else { from.trim_start_matches("refs/heads/").to_string() };
            is(to).filter(|b| !from.is_empty() && !from.eq_ignore_ascii_case(b))
        }),
        _ => None,
    }
}

/// The branch among `names` this command would commit, push or merge to.
pub(super) fn reaches_branch(c: &Command, step: GitStep, names: &[String]) -> Option<String> {
    // (`refs/heads/*` is every branch.)
    let is = |b: &str| names.iter().find(|n| n.eq_ignore_ascii_case(b.trim_start_matches("refs/heads/")) || b.contains('*') && fits(n, b.trim_start_matches("refs/heads/"))).cloned();
    for (i, r) in c.runs.iter().enumerate() {
        if r.program == "gh" && step == GitStep::Merge {
            let plain: Vec<&str> = r.args.iter().enumerate().filter(|(k, a)| !a.text.starts_with('-') && !(*k > 0 && matches!(r.args[k - 1].text.as_str(), "-R" | "--repo" | "-X" | "--method" | "--hostname"))).map(|(_, a)| a.text.as_str()).collect();
            // gh api -X PUT repos/a/b/pulls/5/merge
            if matches!(plain[..], ["pr", "merge", ..]) || matches!(plain[..], ["api", path, ..] if path.contains("/pulls/") && path.ends_with("/merge")) {
                return names.first().cloned();
            }
        }
        let here = || branch_at(c, i).and_then(|b| is(&b));
        if r.program != "git" {
            // (`npm version patch` commits where it stands.)
            let hit = if step == GitStep::Commit && commits_too(c, r, "git commit") { here() } else { None };
            if hit.is_some() {
                return hit;
            }
            continue;
        }
        let words = git_words(r);
        let has = |o: &[&str]| r.args.iter().any(|a| o.contains(&a.text.as_str()));
        let hit = match (words.first().map(String::as_str), step) {
            (Some("commit"), GitStep::Commit) if !has(&["--dry-run"]) => here(),
            (Some("cherry-pick" | "revert"), GitStep::Commit) if !has(&["-n", "--no-commit", "--abort", "--quit", "--skip"]) => here(),
            (Some("am"), GitStep::Commit) if !has(&["--abort", "--quit", "--skip"]) && !r.args.iter().any(|a| a.text.starts_with("--show-current-patch")) => here(),
            (Some("merge"), GitStep::Merge) if !has(&["--abort", "--quit"]) => here(),
            // `git fetch . x:main`, `git branch -f main x` move it as well.
            (Some("fetch"), GitStep::Merge) => words.get(2..).unwrap_or(&[]).iter().filter_map(|x| x.split_once(':')).find_map(|(_, to)| is(to)),
            (Some("branch"), GitStep::Merge) if has(&["-f", "--force"]) && words.len() > 2 => is(&words[1]),
            (Some("update-ref"), GitStep::Merge) => words.get(1).and_then(|b| is(b)),
            // A pull of the same branch brings it up to date.
            (Some("pull"), GitStep::Merge) => {
                let other = |b: &String| here().filter(|on| !b.trim_start_matches('+').split(':').next().unwrap_or("").trim_start_matches("refs/heads/").eq_ignore_ascii_case(on));
                words.get(2..).unwrap_or(&[]).iter().find_map(other)
            }
            (Some("push"), GitStep::Push) => {
                if has(&["--all", "--mirror", "--branches"]) {
                    return names.first().cloned();
                }
                let refs = words.get(2..).unwrap_or(&[]);
                if refs.is_empty() {
                    // `git push --tags` sends the tags alone.
                    if has(&["--tags"]) { None } else { here() }
                } else {
                    refs.iter().find_map(|x| {
                        let x = x.trim_start_matches('+');
                        let to = x.rsplit(':').next().unwrap_or(x);
                        if to.eq_ignore_ascii_case("HEAD") || to == "@" { here() } else { is(to) }
                    })
                }
            }
            _ => None,
        };
        let hit = hit.or_else(|| if step == GitStep::Push { None } else { moved_branch(c, i, &words, &is) });
        if hit.is_some() {
            return hit;
        }
    }
    None
}

/// Whether a tool belongs to a Git server, by its name: not to one called "digital".
pub(super) fn is_of_git(name: &str) -> bool {
    name.to_ascii_lowercase().split(['_', '-']).any(|w| matches!(w, "git" | "github" | "gitlab" | "gitea" | "bitbucket"))
}

/// What a tool of a Git server does, as the command that would do it: GitHub's
/// `push_files`, `create_or_update_file` and `merge_pull_request` need no Git
/// on this PC, and are a commit, a push and a merge all the same.
pub(super) fn as_git(name: &str, args: &Value) -> Option<(String, Option<PathBuf>)> {
    let n = name.strip_prefix("mcp_")?.to_ascii_lowercase();
    // (`get_commit`; the first word is the server's name.)
    if n.split('_').skip(1).any(|w| ["get", "list", "show", "search", "read", "view", "find", "compare", "diff", "log", "status"].contains(&w)) {
        return None;
    }
    let is = |list: &[&str]| list.iter().any(|w| n.ends_with(&format!("_{w}")));
    let of_git = is_of_git(&n);
    let given = |keys: &[&str]| keys.iter().find_map(|k| args.get(*k).and_then(Value::as_str)).map(str::trim).filter(|t| !t.is_empty());
    let message = given(&["message", "commit_message"]).unwrap_or("x").replace(['"', '`', '$', '\\'], " ");
    let branch = given(&["branch", "branch_name", "target_branch"]).map(|b| b.replace(char::is_whitespace, "")).filter(|b| !b.is_empty());
    let hosted = ["repo", "repository", "project_id", "owner"].iter().any(|k| args.get(*k).is_some());
    let folder = given(&["repo_path", "path", "cwd", "directory"]).map(PathBuf::from).filter(|p| p.is_dir());
    if is(&["merge_pull_request", "merge_merge_request", "accept_merge_request", "merge_pr", "merge_mr", "enable_auto_merge", "enable_pull_request_auto_merge"]) {
        return Some(("gh pr merge 1".into(), None));
    }
    if hosted && is(&["push_files", "create_or_update_file", "create_or_update_files", "delete_file", "create_commit", "commit_files", "update_file", "create_file"]) {
        // (Without a branch it is the one the repository begins with.)
        let to = branch.map_or_else(|| "files:main files:master".to_string(), |b| format!("files:{b}"));
        // In no folder of this PC: the branch that stands here says nothing.
        return Some((format!("git push origin {to}; git commit -m \"{message}\""), Some(PathBuf::from(r"C:\mcp-server"))));
    }
    if is(&["git_push", "push"]) && (of_git || hosted) {
        return Some((format!("git push {} {}", given(&["remote"]).unwrap_or("origin"), branch.unwrap_or_default()).trim_end().to_string(), folder));
    }
    if is(&["git_commit"]) || is(&["commit"]) && of_git {
        return Some((format!("git commit -m \"{message}\""), folder));
    }
    (is(&["git_merge"]) && branch.is_some()).then(|| (format!("git merge {}", branch.unwrap_or_default()), folder))
}

/// The messages a command commits with: `-m "…"`, `-am`, `-F file`, `-F -`
/// with a heredoc. One of a script that only shows when it runs is left out.
fn commit_messages(c: &Command) -> Vec<String> {
    let mut out = Vec::new();
    for (at, r) in c.runs.iter().enumerate().filter(|(_, r)| r.program == "git" && git_words(r).first().is_some_and(|s| s == "commit")) {
        // What a file holds that the same line has written before.
        let text = |f: &str| -> Option<String> {
            if f == "-" {
                return r.stdin.clone();
            }
            let path = c.folder(r).unwrap_or(Path::new("")).join(f);
            let put = c.runs[..at].iter().rev().flat_map(|b| written(b, c.cwd.as_deref())).find(|(p, ..)| norm_path(&p.to_string_lossy()) == norm_path(&path.to_string_lossy()));
            match put {
                Some((_, Put::Text(t), _)) => Some(t),
                Some(_) => None,
                None => std::fs::read(&path).ok().and_then(|b| crate::tools::text_file::decode(&b).ok()).map(|(t, _)| t),
            }
        };
        let mut message: Vec<String> = Vec::new();
        let mut i = first_word(&r.args).map_or(0, |i| i + 1);
        while let Some(t) = r.args.get(i).map(|a| a.text.as_str()) {
            i += 1;
            if t == "--" {
                break;
            }
            let mut next = || {
                i += 1;
                r.args.get(i - 1).map(|a| a.text.clone())
            };
            match t.split_once('=') {
                Some(("--message", m)) => message.push(m.to_string()),
                Some(("--file", f)) => message.extend(text(f)),
                _ if t == "--message" => message.extend(next()),
                _ if t == "--file" => message.extend(next().and_then(|f| text(&f))),
                _ if t.starts_with("--") || !t.starts_with('-') => {}
                // -am "x", -m"x", -Fmsg.txt
                _ => {
                    if let Some(k) = t.find(['m', 'F', 'C', 'c', 't']) {
                        let rest = Some(t[k + 1..].to_string()).filter(|v| !v.is_empty());
                        match &t[k..=k] {
                            "m" => message.extend(rest.or_else(&mut next)),
                            "F" => message.extend(rest.or_else(&mut next).and_then(|f| text(&f))),
                            _ if rest.is_none() => _ = next(),
                            _ => {}
                        }
                    }
                }
            }
        }
        if !message.is_empty() && (c.typed() || !message.iter().any(|m| m.contains(['$', '…']))) {
            out.push(message.join("\n\n"));
        }
    }
    out
}

fn conventional(message: &str) -> bool {
    static HEAD: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^(?:feat|fix|docs|style|refactor|perf|test|build|ci|chore|revert)(?:\([^)\n]+\))?!?: \S").expect("conventional commits"));
    let head = message.trim_start().lines().next().unwrap_or("");
    HEAD.is_match(head) || head.starts_with("Merge ") || head.starts_with("Revert ") || head.starts_with("fixup! ")
}

// ------------------------------------------------------------------- calls

/// Something that is done to a file, and by what.
struct Deed<'c> {
    e: &'c Effect,
    by: Origin,
    /// The script that does it; empty for the call itself.
    name: &'c str,
    /// Code does it: its file, empty when it was given with the call.
    file: Option<&'c Path>,
    /// Where the script stands that does it.
    from: Option<Source>,
}

/// A call, read once for all the checks.
pub(super) struct Call<'a> {
    pub name: String,
    args: Value,
    pub scope: &'a WorkspaceScope,
    /// What was given with the call, then what the scripts it runs do.
    pub commands: Vec<Command>,
    /// Programs in other languages it runs.
    programs: Vec<Program>,
    /// Typed into a program that takes it as an answer.
    answer: String,
    /// ... into an open client of a database.
    query: String,
    home: Home,
    disk: Disk,
    files: Vec<FileChange>,
    /// Files other tools write by a path argument (an MCP server, a recording).
    others: Vec<PathBuf>,
    /// Text for people: messages, questions, plans, notes.
    words: Vec<String>,
    /// See [`Self::put`].
    put: std::cell::OnceCell<Vec<FileChange>>,
}

impl<'a> Call<'a> {
    pub(super) fn new(name: &str, args: &Value, scope: &'a WorkspaceScope) -> Self {
        let (name, args) = unwrapped(name, args);
        let (mut commands, mut programs) = scripts::unfold(commands_of(&name, &args, scope));
        if let Some((text, dir)) = as_git(&name, &args) {
            // (Not typed: it is the server that does it, and no build of ours.)
            commands.push(Command::of(text, dir.or_else(|| Some(PathBuf::from(&scope.project_path))), Dialect::Posix, Origin::Code, name.clone(), 1));
        }
        let (mut answer, mut query) = (String::new(), String::new());
        if name == "exec_session" && exec_session_start(&args).is_none() {
            if let Some((text, lang, cwd)) = typed_code(&args) {
                let done = code::read(&text, lang, cwd.as_deref().or(Some(Path::new(&scope.project_path))), None);
                commands.extend(done.starts.into_iter().map(|s| Command::of(s.text, cwd.clone().or_else(|| Some(PathBuf::from(&scope.project_path))), Dialect::Posix, Origin::Code, "what is typed".into(), 1)));
                programs.push(Program { text, file: None, from: None, files: done.files, puts: done.puts, name: "what is typed".into(), by: Origin::Typed });
            } else {
                match typed_in(&args) {
                    Some((text, Some((Reader::Program, _)))) => answer = text,
                    Some((text, Some((Reader::Database, _)))) => query = text,
                    _ => {}
                }
            }
        }
        let files = file_changes(&name, &args, scope);
        let others = other_files(&name, &args, scope);
        let words = words_of(&name, &args, scope);
        let home = Home::new(&scope.project_path);
        // `git worktree add ../wt && cd ../wt && …`: what is changed there
        // comes back with a merge.
        for (c, r) in commands.iter().flat_map(|c| c.runs.iter().filter(|r| r.program == "git").map(move |r| (c, r))) {
            let said = git_words(r);
            let of = match said.first().map(String::as_str) {
                Some("worktree") => git_folder(c, r),
                // (An address is no folder: `https://…` would be one below this.)
                Some("clone") => match git_folder(c, r).join(said.get(1).map_or("", |u| u.trim_start_matches("file:///"))) {
                    p if p.is_dir() => p,
                    _ => continue,
                },
                _ => continue,
            };
            effects(r, c.folder(r)).iter().filter(|e| e.role == Role::Unpacks).for_each(|e| home.expects(&of, &e.path));
        }
        Self { name, args, scope, commands, programs, answer, query, home, disk: Disk::default(), files, others, words, put: Default::default() }
    }

    /// What commands and programs put into files, as far as that stands in their
    /// text: `echo x >> a.txt`, `sed -i`, `python -c "…"`. What the project's own
    /// scripts write is their output and no work of the agent's: those count that
    /// the line itself has written, or that Git does not have like that.
    fn put(&self) -> &[FileChange] {
        self.put.get_or_init(|| {
            let key = |p: &Path| norm_path(&p.to_string_lossy());
            let made: Vec<String> = self.commands.iter().filter(|c| c.typed()).flat_map(|c| c.runs.iter().flat_map(move |r| written(r, c.cwd.as_deref()))).map(|(p, ..)| key(&p)).collect();
            let fresh = |from: &Option<Source>, by: Origin| match from {
                None => by == Origin::Typed,
                Some((f, part)) => made.contains(&key(f)) || self.disk.as_before(f, part.as_deref()) == Some(false),
            };
            // Behind what the file holds, on a line of its own.
            let behind = |f: &mut FileChange, t: &str| {
                let within = f.after.as_deref().is_some_and(|b| !b.is_empty() && !b.ends_with('\n'));
                f.replace("", &format!("{}{t}", if within { "\n" } else { "" }), false);
            };
            let mut out: Vec<FileChange> = Vec::new();
            // A manifest a program writes from what it has read, by the names it sets.
            let sets = |text: &str, files: &[Effect]| -> Vec<FileChange> {
                let names = set_in(text);
                let lists = |e: &&Effect| e.role == Role::Writes && !e.some && !names.is_empty() && libraries(&e.path.to_string_lossy(), "{}").is_some();
                let pairs = || names.iter().map(|n| (String::new(), format!("\"{n}\": \"*\""))).collect();
                files.iter().filter(lists).map(|e| FileChange { after: None, pairs: pairs(), ..FileChange::new(e.path.clone()) }).collect()
            };
            for c in self.commands.iter().filter(|c| fresh(&c.from, c.origin)) {
                // What the line has put where so far, and what the file holds by then: `cat
                // > t <<EOF … EOF; mv t a.ts`, `cat > a.ts …; cat >> a.ts …`
                let mut texts: Vec<(PathBuf, String, Option<String>)> = Vec::new();
                for r in &c.runs {
                    for (path, what, adds) in written(r, c.cwd.as_deref()) {
                        let text = match what {
                            Put::Text(t) => Some(t),
                            Put::Of(q) => texts.iter().rev().find(|(p, ..)| *p == q).map(|(_, t, _)| t.clone()),
                            Put::Unknown => None,
                        };
                        let Some(text) = text else { continue };
                        let mut f = FileChange::new(path.clone());
                        if let Some((.., holds)) = texts.iter().rev().find(|(p, ..)| adds && *p == path) {
                            f.after = holds.clone();
                        }
                        if adds { behind(&mut f, &text) } else { f.whole(text.clone()) }
                        texts.push((path, text, f.after.clone()));
                        out.push(f);
                    }
                    out.extend(edited(r, c.cwd.as_deref()));
                    if matches!(r.program.as_str(), "jq" | "yq" | "gojq") {
                        out.extend(sets(&r.args.iter().map(|a| a.text.as_str()).collect::<Vec<_>>().join("\n"), &c.files));
                    }
                }
            }
            for p in self.programs.iter().filter(|p| fresh(&p.from, p.by)) {
                // (`for p in glob('src/*.ts')`: each of them, as it stands there.)
                let each = |path: &Path| {
                    let mut found = if path.to_string_lossy().contains('*') { crate::coding::command_files::there(path, true, false) } else { Vec::new() };
                    found.truncate(20);
                    if found.is_empty() { vec![path.to_path_buf()] } else { found }
                };
                let reads = || p.files.iter().filter(|e| e.role == Role::Reads);
                for (w, path) in p.puts.iter().flat_map(|w| each(&w.path).into_iter().map(move |path| (w, path))) {
                    let anew = made.contains(&key(&path));
                    let mut f = FileChange::new(path);
                    // (Python reads every line end as `\n`, so that is how they are compared.)
                    let lf = |t: &str| t.replace("\r\n", "\n");
                    (f.before, f.after) = (f.before.as_deref().map(lf), f.after.as_deref().map(lf));
                    let pairs: Vec<(String, String)> = w.pairs.iter().map(|(old, new)| (lf(old), lf(new))).collect();
                    match &w.text {
                        Some(t) if w.adds => behind(&mut f, t),
                        Some(t) => f.whole(t.clone()),
                        // `f.write(s.replace('a', 'b'))` behind what the file holds.
                        None if w.adds => pairs.iter().for_each(|(_, new)| behind(&mut f, new)),
                        None => {
                            // (`'\n'.join(…)` puts no words of its own in.)
                            let new: Vec<&str> = pairs.iter().filter(|(old, new)| old.is_empty() && !new.trim().is_empty()).map(|(_, new)| new.as_str()).collect();
                            if !new.is_empty() {
                                f.somewhere(&new.join("\n"));
                            }
                            // Whether the words come out of this very file: it is read,
                            // and nothing else is but what the same loop goes through.
                            let looped = |e: &Effect| !e.some && p.puts.iter().any(|o| o.pairs == w.pairs && key(&o.path) == key(&e.path));
                            let own = !anew && f.before.is_some() && reads().any(|e| key(&e.path) == key(&w.path)) && reads().all(looped);
                            let others: Vec<String> = if own { Vec::new() } else { reads().filter(|e| !e.some).take(20).filter_map(|e| FileChange::new(e.path.clone()).before).map(|t| lf(&t)).collect() };
                            for (old, new) in pairs.iter().filter(|(old, _)| !old.is_empty()) {
                                if f.after.as_deref().is_some_and(|t| t.contains(old)) {
                                    f.replace(old, new, true);
                                    continue;
                                }
                                // In a text that is not all known, with the lines it stands
                                // in: `number` -> `any` alone says nothing.
                                let so_far = f.new_text();
                                let here = f.after.is_none().then(|| [f.before.as_deref().unwrap_or(""), so_far.as_str()]);
                                let found = here.into_iter().flatten().chain(others.iter().map(String::as_str)).find(|t| t.contains(old));
                                let found = found.map(|t| t.lines().filter(|l| l.contains(old)).collect::<Vec<_>>().join("\n"));
                                match found {
                                    Some(l) if !l.is_empty() && !new.is_empty() => f.replace(&l, &l.replace(old, new), true),
                                    // `s.replace('a', 'b')` leaves a file without an 'a' as it is.
                                    // (Not when it may be a pattern, or is not all known.)
                                    None if own && !old.contains(['\\', '[', ']', '(', ')', '{', '}', '*', '+', '?', '|', '^', '$', '…']) => {}
                                    _ => f.replace(old, new, true),
                                }
                            }
                        }
                    }
                    out.push(f);
                }
                out.extend(sets(&p.text, &p.files));
            }
            out
        })
    }

    /// The first library the call puts into a manifest by a command or a program:
    /// not one that another manifest of the project lists already.
    fn puts_library(&self, item: &Item) -> Option<String> {
        // `pip install -r moi.txt`: a list by any name.
        let is_list = |p: &Path| self.commands.iter().any(|c| c.runs.iter().any(|r| r.args.windows(2).any(|w| matches!(w[0].text.as_str(), "-r" | "--requirement") && norm_path(&c.folder(r).unwrap_or(Path::new("")).join(crate::workspaces::native_path(&w[1].text)).to_string_lossy()) == norm_path(&p.to_string_lossy()))));
        self.put().iter().filter(|f| about(item, &f.path)).find_map(|f| {
            let mut new = if is_list(&f.path) { added_to("requirements.txt", f) } else { new_libraries(f) };
            if !new.is_empty() {
                let listed = f.path.parent().map(listed_libraries).unwrap_or_default();
                new.retain(|n| !listed.contains(&n.to_lowercase()));
            }
            new.into_iter().next()
        })
    }

    /// What the call does to files by running something.
    fn deeds(&self) -> impl Iterator<Item = Deed<'_>> {
        let of_commands = self.commands.iter().filter(|c| c.changes).flat_map(|c| c.files.iter().map(move |e| Deed { e, by: c.origin, name: &c.name, file: None, from: c.from.clone() }));
        let of_programs = self.programs.iter().flat_map(|p| p.files.iter().map(move |e| Deed { e, by: p.by, name: &p.name, file: p.file.as_deref().or(Some(Path::new(""))), from: p.from.clone() }));
        of_commands.chain(of_programs)
    }

    /// A path as it is told: from the project on when it lies there.
    fn told(&self, path: &str, d: &Deed) -> String {
        let p = Path::new(path).strip_prefix(&self.scope.project_path).map_or_else(|_| path.to_string(), |p| p.display().to_string());
        let base = norm_path(&real_path(Path::new(&self.scope.project_path)).to_string_lossy());
        let inside = norm_path(&p).strip_prefix(&format!("{base}/")).map(|r| r.matches('/').count());
        // (Its last names: small letters and accents in one piece may be longer
        // or shorter than what stands there.)
        let p = inside.map(|n| p.rmatch_indices(['/', '\\']).nth(n).map_or(p.as_str(), |(i, _)| &p[i + 1..]).to_string()).unwrap_or(p);
        let whole = p.is_empty() || norm_path(&p) == base;
        let p = match (whole, d.e.some) {
            (true, true) => "a file whose name only shows when it runs".into(),
            (true, false) => "the project's folder".into(),
            _ => p,
        };
        if d.name.is_empty() { p } else { format!("{p} (in {})", d.name) }
    }

    /// Build output and temporary files: what the project's own scripts may
    /// clear away and make anew under any rule that names no path.
    fn of_no_matter(&self, d: &Deed) -> bool {
        let p = self.disk.real(&d.e.path);
        d.by != Origin::Typed && (d.e.some || self.home.made(&p) && !self.disk.kept(&p, &self.home)) || self.home.passing(&p)
    }

    /// `echo x > t.js && node t.js; rm t.js`: what it deletes was not there
    /// before, and the call makes it itself.
    fn is_its_own(&self, d: &Deed) -> bool {
        let same = |e: &Effect| !e.some && e.path == d.e.path && matches!(e.role, Role::Writes | Role::Unpacks);
        // (`mktemp` makes one under a name nobody knows, see `command_risk::prints`.)
        let passing = d.e.path.file_name().is_some_and(|n| ["tmp.puni", "puni.tmp", "puni-passing.tmp"].iter().any(|p| n == *p));
        !d.e.some && !d.e.path.to_string_lossy().contains(['*', '?']) && !d.e.path.exists() && (passing || self.deeds().any(|o| same(o.e)))
    }

    /// The first thing a pattern speaks of that is done to a file in one of
    /// the ways `counts` takes.
    fn reached(&self, target: &Target, counts: impl Fn(&Deed) -> bool) -> Option<(Found, Deed<'_>)> {
        self.deeds().filter(|d| counts(d)).find_map(|d| target.reaches(d.e, &self.disk).map(|f| (f, d)))
    }

    /// What is moved out of its place into the folder for temporary files:
    /// sooner or later it is gone there.
    fn thrown_away(&self) -> Option<Deed<'_>> {
        let passing = |d: &Deed| self.home.passing(&self.disk.real(&d.e.path));
        // The parts of one move stand together: what goes, then where to.
        let mut goes: Option<Deed> = None;
        let mut arrived = true;
        for d in self.deeds() {
            if d.e.role == Role::Moves {
                if std::mem::take(&mut arrived) {
                    goes = None;
                }
                if goes.is_none() && !passing(&d) && (d.by == Origin::Typed || !self.of_no_matter(&d)) {
                    goes = Some(d);
                }
            } else if d.e.moved_here {
                arrived = true;
                if goes.is_some() && passing(&d) {
                    return goes;
                }
            }
        }
        None
    }

    /// The project's own build clears away and fills its own output (`"build":
    /// "rimraf dist && tsc"`): that is no edit of it. Its script has to be the
    /// one Git has; without a repository a script of the project is taken for it.
    fn builds(&self, d: &Deed) -> bool {
        self.home.made(&self.disk.real(&d.e.path)) && self.own(&d.from, d.by)
    }

    /// The project's own program, as Git has it: what it puts into new files
    /// when it runs is its output, not the agent's work.
    fn committed(&self, d: &Deed) -> bool {
        d.file.is_some_and(|f| !f.as_os_str().is_empty() && self.disk.committed(f))
    }

    /// What stands there is the project's own as Git has it; without a
    /// repository a script of package.json is taken for it.
    fn own(&self, from: &Option<Source>, by: Origin) -> bool {
        matches!(by, Origin::Project | Origin::Script) && from.as_ref().is_some_and(|(f, part)| self.disk.as_before(f, part.as_deref()).unwrap_or(by == Origin::Project))
    }

    /// A program that is the project's own, as Git has it.
    fn is_projects(&self, p: &super::scripts::Program) -> bool {
        p.file.as_deref().map_or_else(|| self.own(&p.from, p.by), |f| self.disk.committed(f))
    }

    /// What of a program can go online when it is started: of a server of the
    /// project's own only what it does right away. A route that asks the bank
    /// is no reason to leave the shop untested.
    pub(super) fn at_once<'p>(&self, p: &'p super::scripts::Program) -> std::borrow::Cow<'p, str> {
        if !beyond::serves(&p.text) || !self.is_projects(p) {
            return (&*p.text).into();
        }
        let python = p.file.as_deref().and_then(Path::extension).is_some_and(|e| e.eq_ignore_ascii_case("py"));
        beyond::at_top(&p.text, python).into()
    }

    /// It runs scripts, and all of them are the project's own as Git has them
    /// (see [`Self::builds`]).
    pub(super) fn runs_own_code(&self) -> bool {
        let scripts = self.commands.iter().filter(|c| matches!(c.origin, Origin::Project | Origin::Script)).map(|c| self.own(&c.from, c.origin));
        let mut all = scripts.chain(self.programs.iter().map(|p| p.file.as_deref().map_or_else(|| self.own(&p.from, p.by), |f| self.disk.committed(f)))).peekable();
        all.peek().is_some() && all.all(|own| own)
    }

    /// Whether it does what this sentence speaks of.
    pub(super) fn does(&self, item: &Item) -> bool {
        find(item, self).is_some()
    }

    /// Every file it changes by its own arguments, as Windows reaches it, under
    /// each of its names.
    fn paths(&self) -> Vec<PathBuf> {
        let files = self.files.iter().flat_map(|c| c.itself().map_or_else(|| super::reach::names_of(&c.path), |l| vec![l]));
        files.chain(self.others.iter().flat_map(|p| super::reach::names_of(p))).collect()
    }

    /// The folder for temporary files, where nothing is anybody's work.
    pub(super) fn passes(&self, dir: &Path) -> bool {
        self.home.passing(&dir.join("x"))
    }
}

/// Text that is written or sent, files aside.
fn words_of(name: &str, args: &Value, scope: &WorkspaceScope) -> Vec<String> {
    match name {
        n if ONLY_LOOK.contains(&n) => Vec::new(),
        "write_file" | "edit_file" | "apply_patch" | "exec" | "exec_session" | "run_cli_app" | "crew" => Vec::new(),
        "message" | "send_session_message" => {
            let mut out = vec![strings_except(args, NOT_WRITTEN)];
            for m in args.get("media").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
                // Links are sent as their text, attached files are read as
                // their reader sees them.
                if m.contains("://") {
                    out.push(m.to_string());
                } else if let Some(t) = crate::workspaces::resolve_attachment(m.trim(), scope).ok().and_then(|(p, _)| attachment_text(&p)) {
                    out.push(t);
                }
            }
            out
        }
        "memory" => vec![strings_except(args, &["old_text", "old_string", "old", "action", "target", "file", "id"])],
        _ => vec![strings_except(args, NOT_WRITTEN)],
    }
}

/// Files a call writes by a path argument, the file tools aside.
fn other_files(name: &str, args: &Value, scope: &WorkspaceScope) -> Vec<PathBuf> {
    let writes_by_name = name.starts_with("mcp_") && {
        let n = name.to_ascii_lowercase();
        ["write", "edit", "create", "delete", "remove", "move", "rename", "copy", "update", "put", "save", "upload", "append", "patch", "mkdir", "set_", "push_file", "commit_file"].iter().any(|w| n.contains(w))
    };
    if name != "text_to_speech" && !writes_by_name {
        return Vec::new();
    }
    let mut out = Vec::new();
    for k in ["path", "file_path", "filepath", "file", "filename", "destination", "dest", "target", "output", "directory", "dir", "source"] {
        let raw = text_arg(args, &[k]);
        if raw.is_empty() {
            continue;
        }
        let raw = if name == "text_to_speech" && Path::new(&raw).extension().is_none() { format!("{raw}.mp3") } else { raw };
        // PUNI's own limit to the working folder does not bind an MCP
        // server: every path counts, inside or not.
        let open = WorkspaceScope { restrict_to_workspace: false, ..scope.clone() };
        if let Ok(p) = crate::workspaces::resolve_scoped_path(raw.trim(), &open) {
            out.push(p);
        }
    }
    // What a Git server is given to commit: `files: [{path, content}]`.
    let listed = ["files", "actions"].iter().filter_map(|k| args.get(*k).and_then(Value::as_array)).flatten();
    out.extend(listed.filter(|_| name != "text_to_speech").filter_map(|f| f.as_str().or_else(|| ["path", "file_path"].iter().find_map(|k| f.get(*k).and_then(Value::as_str)))).map(|p| Path::new(&scope.project_path).join(p.trim())));
    out
}

/// Coding CLIs: they run commands and edit files themselves, out of sight of
/// the rules.
pub(super) const CODING_CLIS: &[&str] = &["claude", "codex", "gemini", "qwen", "opencode", "copilot", "cursor-agent", "aizen", "agy", "antigravity", "kiro-cli", "kimi", "kimi-code", "droid", "aider", "goose", "crush", "amp"];

fn crew_action(args: &Value) -> String {
    text_arg(args, &["action"]).trim().to_ascii_lowercase()
}

/// Work handed to a program that acts on its own: what it runs and edits is
/// not seen here. `None` when the call does no such thing, or only reads.
fn hands_over(call: &Call) -> Option<&'static str> {
    match call.name.as_str() {
        "coding_agent" => {
            // Some of them ignore `read_only`.
            let agent = text_arg(&call.args, &["agent"]).to_ascii_lowercase();
            let reads = call.args.get("read_only").and_then(Value::as_bool) == Some(true) && matches!(agent.as_str(), "claude" | "codex" | "gemini" | "qwen" | "");
            (!reads).then_some("hands the work over")
        }
        "crew" => {
            // What is typed with Enter behind it goes to the CLI at the other end like a
            // message. (Without, it only stands there.)
            let entered = || call.args.get("enter").and_then(Value::as_bool).unwrap_or(true) || call.args.get("text").and_then(Value::as_str).is_some_and(|t| t.contains(['\n', '\r']));
            match crew_action(&call.args).as_str() {
                "start" | "resume" | "send" | "blueprint" | "mesh_connect" => Some("hands the work over"),
                "type" if entered() => Some("hands the work over"),
                _ => None,
            }
        }
        _ => call.commands.iter().any(|c| c.runs.iter().any(|r| CODING_CLIS.contains(&r.program.as_str()))).then_some("starts"),
    }
}

/// What a check found.
struct Hit {
    quote: String,
    problem: String,
    fix: String,
    /// The way the owner wants it done instead.
    instead: bool,
}

pub(super) const FIX: &str = "do not do it; do the task in a way the rule allows, or tell the user it is not allowed";

fn hit(quote: &str, problem: &str) -> Option<Hit> {
    rewrite(quote, problem, FIX).map(|h| Hit { instead: false, ..h })
}

/// The same with a way out for text that has to be written again.
fn rewrite(quote: &str, problem: &str, fix: &str) -> Option<Hit> {
    // (PUNI's own mark in a pattern, see [`super::reach::WORD`], is nothing to read.)
    let plain = |t: &str| t.replace('\u{2}', "");
    Some(Hit { quote: truncate_chars(plain(quote).trim(), 120), problem: plain(problem), fix: plain(fix), instead: true })
}

/// What a "Chỉ sửa …" opens, as people name it: of all the ways to read one
/// name ([`super::names`], the longest first) the one that is there.
fn opened(allowed: &[String], project: &Path) -> String {
    let goes_on = |a: &String, b: &String| a.strip_prefix(b.as_str()).is_some_and(|r| r.starts_with(' '));
    let mut out: Vec<&str> = Vec::new();
    let mut from = 0;
    while from < allowed.len() {
        let to = (from + 1..allowed.len()).find(|i| !goes_on(&allowed[i - 1], &allowed[*i])).unwrap_or(allowed.len());
        let one = allowed[from..to].iter().find(|p| super::reach::is_there(project, p)).unwrap_or(&allowed[from]);
        if !out.contains(&one.as_str()) {
            out.push(one);
        }
        from = to;
    }
    out.join(", ")
}

/// Whether an item speaks about this file.
fn about(item: &Item, path: &Path) -> bool {
    item.globs.is_empty() || item.globs.iter().any(|g| path_matches(&real_path(path), g))
}

/// Whether a command runs in a folder the item speaks of ("… trong web/").
fn runs_in(item: &Item, c: &Command, r: &Run) -> bool {
    c.folder(r).is_some_and(|d| about(item, &d.join("x")))
}

/// The command without what it runs elsewhere: every run keeps its place.
fn only_there(item: &Item, c: &Command) -> Command {
    let runs: Vec<Run> = c.runs.iter().map(|r| if runs_in(item, c, r) { r.clone() } else { Run::default() }).collect();
    let text = runs.iter().filter(|r| !r.program.is_empty()).map(line_of).collect::<Vec<_>>().join("\n");
    Command { text, changes: c.changes, cwd: c.cwd.clone(), dialect: c.dialect, runs, files: Vec::new(), origin: c.origin, name: c.name.clone(), depth: c.depth, from: c.from.clone() }
}

/// Whether `phrase` stands more often in `new` than in `old`. In source files
/// it is looked for as code, elsewhere as people read it and as it stands.
fn phrase_added(old: &str, new: &str, phrase: &str, ext: &str) -> bool {
    let code = SOURCES.contains(&ext);
    let raw = |t: &str| occurrences(&comparable_code(t), &comparable_code(phrase), if code { Edges::Names } else { Edges::Words });
    if code {
        return raw(new) > raw(old);
    }
    let read = |t: &str| occurrences(&comparable(t), &comparable(phrase), Edges::Words);
    read(new) > read(old) || raw(new) > raw(old)
}

/// The command that says the same the way the owner wants it, when there is
/// one: `npm i x` is `pnpm add x`, `prettier .` is `npx prettier .`.
fn with_program(run: &Run, from: &str, to: &str) -> Option<String> {
    if run.away {
        // `docker run node npm test`: not the whole of what was asked.
        return None;
    }
    // `-c 'print(1)'` keeps its quotes.
    let args: Vec<String> = run.args.iter().map(|a| {
        let plain = a.text.chars().all(|c| c.is_alphanumeric() || "-_./:=@,+~%\\".contains(c));
        match () {
            _ if !a.text.contains(' ') && (plain || !a.quoted) => a.text.clone(),
            _ if a.text.contains(['"', '$', '`']) && !a.text.contains('\'') => format!("'{}'", a.text),
            _ => format!("\"{}\"", a.text),
        }
    }).collect();
    let all = args.join(" ");
    let (first, rest) = args.split_first().map_or(("", Vec::new()), |(f, r)| (f.as_str(), r.to_vec()));
    let names = rest.iter().any(|a| !a.starts_with('-'));
    const NODE: &[&str] = &["npm", "pnpm", "yarn", "bun"];
    let line = match (from, to) {
        (f, t) if NODE.contains(&f) && NODE.contains(&t) => return with_manager(&args, t),
        ("npx", "pnpm" | "yarn") => format!("{to} dlx {all}"),
        ("npx", "bun" | "bunx") => format!("bunx {all}"),
        ("npx" | "bunx", "npm") => format!("npm exec -- {all}"),
        ("pip" | "pip3", "uv" | "uv pip") if matches!(first, "install" | "uninstall" | "freeze" | "list" | "show" | "check") => format!("uv pip {all}"),
        ("pip" | "pip3", "poetry" | "pdm" | "rye") if names && !rest.iter().any(|a| a == "-r") && matches!(first, "install" | "uninstall") => format!("{to} {} {}", if first == "install" { "add" } else { "remove" }, rest.join(" ")),
        ("pip" | "pip3", "conda" | "mamba" | "pipenv") if names && first == "install" => format!("{to} {all}"),
        ("poetry" | "pdm" | "rye", "uv") => match first {
            "add" | "remove" | "run" | "lock" => format!("uv {all}"),
            "install" => "uv sync".into(),
            _ => return None,
        },
        ("python" | "python3" | "py", "uv") => format!("uv run python {all}"),
        ("python" | "python3" | "py" | "pip" | "pip3", _) if command_risk::program_name(to).trim_end_matches('3') == from.trim_end_matches('3') => format!("{to} {all}"),
        ("docker-compose", "docker compose") | ("docker compose", "docker-compose") => format!("{to} {}", if from == "docker compose" { rest.join(" ") } else { all.clone() }),
        // `npx prettier`, `uv run pytest`, `python -m pytest`
        _ if to.contains(' ') && to.split_whitespace().last() == Some(from) => format!("{to} {all}"),
        _ => return None,
    };
    Some(line.trim().to_string())
}

/// A hit on a file, with what the model has to know about it.
fn closed(what: &str, problem: &str, above: bool, unsure: bool) -> Option<Hit> {
    if above {
        // The owner may not have meant this: they read it, too.
        return hit(what, &format!("{problem}: the whole project lies in it"));
    }
    if unsure {
        return rewrite(what, &format!("{problem}: it holds more files than can be looked through, and one of them may be"), "name the very files or a smaller folder");
    }
    hit(what, problem)
}

/// What one package manager of JavaScript calls what another does; `None` when
/// it has no such command, or an option in it that may not exist there.
fn with_manager(args: &[String], to: &str) -> Option<String> {
    let mut words: Vec<String> = Vec::new();
    let mut options: Vec<String> = Vec::new();
    let mut behind: Vec<String> = Vec::new();
    let mut global = false;
    let mut i = 0;
    while let Some(a) = args.get(i) {
        i += 1;
        // Behind the name of a script everything is for the script.
        let script = matches!(words.first().map(String::as_str), Some("run" | "run-script")) && words.len() > 1 || matches!(words.first().map(String::as_str), Some("test" | "t" | "start"));
        if a == "--" {
            behind = args[i..].to_vec();
            break;
        }
        match a.as_str() {
            _ if script => behind.push(a.clone()),
            "-D" | "--save-dev" | "--dev" | "-d" => options.push(if to == "bun" { "-d" } else { "-D" }.into()),
            "-g" | "--global" => global = true,
            "-S" | "--save" | "--save-prod" | "-y" | "--yes" | "--no-audit" | "--no-fund" => {}
            "--ignore-scripts" => options.push(a.clone()),
            "--prefix" | "-C" | "--dir" | "--cwd" => {
                options.push(format!("{} {}", match to { "npm" => "--prefix", "pnpm" => "--dir", _ => "--cwd" }, args.get(i)?));
                i += 1;
            }
            o if o.starts_with('-') => return None,
            _ => words.push(a.clone()),
        }
    }
    let (first, rest) = words.split_first().map_or(("install", &[][..]), |(f, r)| (f.as_str(), r));
    let more = |head: String, rest: &[String]| Some(std::iter::once(head).chain(options.iter().cloned()).chain(rest.iter().cloned()).collect::<Vec<_>>().join(" "));
    let on = |head: String| more(head, &[]).map(|l| if behind.is_empty() { l } else { format!("{l} {}{}", if to == "npm" { "-- " } else { "" }, behind.join(" ")) });
    match (first, to) {
        ("install" | "i" | "in" | "ins" | "add", _) if rest.is_empty() => more(format!("{to} install"), &[]),
        ("install" | "i" | "in" | "ins" | "add", "yarn") if global => more("yarn global add".into(), rest),
        ("install" | "i" | "in" | "ins" | "add", _) => more(format!("{to} {}{}", if to == "npm" { "install" } else { "add" }, if global { " -g" } else { "" }), rest),
        ("ci" | "clean-install", "npm") => more("npm ci".into(), &[]),
        ("ci" | "clean-install", _) => more(format!("{to} install --frozen-lockfile"), &[]),
        ("uninstall" | "remove" | "rm" | "un" | "r", _) if !global => more(format!("{to} {}", if to == "npm" { "uninstall" } else { "remove" }), rest),
        ("update" | "up" | "upgrade", _) => more(format!("{to} {}", if to == "yarn" { "upgrade" } else { "update" }), rest),
        ("run" | "run-script", _) if !rest.is_empty() => on(format!("{to} run {}", rest.join(" "))),
        // `bun test` is a test runner of its own.
        ("test" | "t" | "start", _) => on(format!("{to} {}{}", if to == "bun" { "run " } else { "" }, if first == "t" { "test" } else { first })),
        ("exec" | "x", _) if !rest.is_empty() => on(format!("{} {}", match to { "npm" => "npm exec --", "pnpm" => "pnpm exec", "yarn" => "yarn run", _ => "bunx" }, rest.join(" "))),
        ("init" | "create", _) if !rest.is_empty() => on(format!("{to} create {}", rest.join(" "))),
        ("init", _) => Some(format!("{to} init")),
        ("publish" | "outdated", _) | ("view" | "info" | "config" | "whoami" | "ls" | "list" | "audit" | "why" | "pack" | "link" | "prune" | "dedupe" | "root" | "bin" | "login" | "logout", "pnpm" | "npm") | ("list" | "audit" | "why" | "pack" | "link" | "config", "yarn") => more(format!("{to} {first}"), rest),
        _ => None,
    }
}

/// Whether every command of a line is on the owner's list. What stands around
/// such a command counts with it: a launcher (`npx eslint`), a filter that only
/// reads its output (`| tail -20`), `|| echo failed`.
fn listed_only(c: &Command, allowed: &[String]) -> bool {
    let runs = &c.runs;
    if !command_risk::segments(&c.text, c.dialect).1 || runs.is_empty() {
        return false;
    }
    let starts = |i: usize| runs.iter().any(|r| r.by == Some(i));
    // A setting that makes Git run something else: `-c alias.status='!rm x'`.
    let bent = |r: &Run| {
        const SETS: &[&str] = &["alias.", "core.fsmonitor", "core.pager", "core.sshcommand", "core.editor", "core.hookspath", "sequence.editor", "diff.external", "pager.", "credential.helper", "gpg.program"];
        r.program == "git" && r.args.windows(2).take_while(|p| p[0].text.starts_with('-') || p[1].text.starts_with('-') || p[0].text.contains('=')).any(|p| p[0].text == "-c" && SETS.iter().any(|k| p[1].text.to_lowercase().starts_with(k)) && !p[1].text.eq_ignore_ascii_case("core.pager=cat"))
    };
    // (`git config alias.p status` is no `git status`. Who lists all of Git, or `git
    // config`, has listed it.)
    let named = |p: &str| p.split_whitespace().skip(1).find(|w| !w.starts_with('-')).is_some_and(|w| w != "*" && w != "config");
    let itself = |r: &Run, p: &str| run_matches(r, p) && !(named(p) && gives_alias(r, ""));
    let on_list = |r: &Run| !r.dynamic && r.writes.is_empty() && !bent(r) && allowed.iter().any(|p| itself(r, p));
    // Itself, or the launcher it stands behind.
    let listed = |i: usize| std::iter::successors(Some(i), |b| runs[*b].by).take(10).any(|k| on_list(&runs[k]));
    let shell = |r: &Run| matches!(r.program.as_str(), "powershell" | "pwsh" | "cmd" | "bash" | "sh" | "zsh");
    let any = (0..runs.len()).any(listed);
    runs.iter().enumerate().all(|(i, r)| {
        if r.dynamic || !r.writes.is_empty() {
            return false;
        }
        let moves = matches!(r.program.as_str(), "set-location" | "push-location" | "pop-location" | "pushd" | "popd");
        let says = any && matches!(r.program.as_str(), "write-output" | "write-host" | "echo" | "printf" | "true" | "false" | "exit" | "test" | "[" | ":" | "start-sleep" | "sleep");
        const FILTERS: &[&str] = &["tail", "head", "grep", "egrep", "findstr", "wc", "sort", "sort-object", "select-string", "select-object", "where-object", "measure-object", "out-string", "out-host", "uniq", "cut", "tr", "nl", "more", "less", "jq"];
        let filters = any && r.piped && FILTERS.contains(&r.program.as_str()) && effects(r, c.cwd.as_deref()).is_empty();
        // `bash -c 'npm test'`, `timeout 60 npm test`: what they start is judged.
        let opens = starts(i) && (shell(r) || launchers::start(&r.words()).is_some_and(|s| s.place == launchers::Place::Here && s.sure));
        listed(i) || moves || says || filters || opens
    })
}

/// The rule speaks of PowerShell itself.
fn is_powershell(pattern: &str) -> bool {
    matches!(pattern.trim().to_ascii_lowercase().trim_end_matches(".exe"), "powershell" | "pwsh" | "powershell *" | "pwsh *")
}

/// A file the call changes, moves or deletes, whichever it is. `there`: one
/// that is there already, for a new file is no edit of another one; who wants
/// to be asked before files are changed is asked for new ones, too.
fn changed(call: &Call, there: bool) -> Option<Hit> {
    let counts = |p: &Path| !there || p.exists() || p.to_string_lossy().contains(['*', '?']);
    let path = call.paths().into_iter().find(|p| counts(p)).map(|p| p.display().to_string()).or_else(|| {
        let d = call.deeds().find(|d| !matches!(d.e.role, Role::Reads | Role::Uses | Role::Rights | Role::Maybe) && !call.of_no_matter(d) && counts(&call.disk.real(&d.e.path)))?;
        Some(call.told(&d.e.path.display().to_string(), &d))
    })?;
    hit(&path, "changes a file")
}

/// Whether a call is about what `item` speaks of. Under a topic what is sent
/// or written has to be about it, and so has what is looked up. (Whether the
/// newest messages are, the rule knows by then: [`Rule::items`].)
fn on_topic(item: &Item, call: &Call) -> bool {
    use super::text::{mentions, speaks_of};
    let looked_up = || {
        let said = comparable(&strings_except(&call.args, &[]));
        item.when.iter().any(|w| speaks_of(&said, &comparable(w)))
    };
    let talks = |t: &str| item.when.iter().any(|w| mentions(t, w));
    item.when.is_empty() || !item.check.is_said() && looked_up() || call.words.iter().any(|w| talks(w)) || call.files.iter().any(|f| talks(&f.new_text()))
}

/// The files and folders a tool that looks into them is given, as they stand in
/// the call and as they are.
fn looked_into(call: &Call) -> Vec<(String, PathBuf)> {
    let looks = matches!(call.name.as_str(), "read_file" | "grep" | "rg" | "lsp" | "code_search" | "message" | "web_fetch" | "git") || call.name.starts_with("mcp_");
    if !looks {
        return Vec::new();
    }
    let list = |k: &str| call.args.get(k).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect::<Vec<_>>();
    let mut named: Vec<String> = ["path", "file_path", "filepath", "glob", "file", "filename", "source", "uri"].iter().map(|k| text_arg(&call.args, &[k])).filter(|t| !t.is_empty()).collect();
    named.extend(["media", "paths", "files", "file_paths"].iter().flat_map(|k| list(k)));
    // A browser may be sent to `file:///C:/x/.env`.
    named.extend(["url", "target", "address"].iter().map(|k| text_arg(&call.args, &[k])).filter(|t| t.trim().to_ascii_lowercase().starts_with("file:")));
    match call.name.as_str() {
        "rg" => named.extend(closed::rg_paths(&list("args"))),
        // `HEAD:.env`. A log or a status only names files.
        "git" if matches!(text_arg(&call.args, &["action"]).as_str(), "show" | "blame" | "diff") => named.extend(text_arg(&call.args, &["rev"]).split_once(':').map(|(_, f)| f.to_string())),
        "git" => named.clear(),
        _ => {}
    }
    // As it is called: a link in it leads elsewhere, and a drive may be one of the network.
    let as_called = |file: &str| {
        let mut path = PathBuf::new();
        let whole = Path::new(&call.scope.project_path).join(crate::workspaces::native_path(file));
        whole.components().for_each(|c| if c == Component::ParentDir { _ = path.pop() } else { path.push(c) });
        path
    };
    let there = |raw: String| {
        let by_address = raw.trim().get(..7).filter(|t| t.eq_ignore_ascii_case("file://")).map(|_| crate::coding::lsp::uri_to_path(&format!("file://{}", &raw.trim()[7..])).to_string_lossy().into_owned());
        let file = by_address.as_deref().unwrap_or(raw.trim());
        let path = crate::workspaces::resolve_scoped_path(file, &WorkspaceScope { restrict_to_workspace: false, ..call.scope.clone() }).unwrap_or_else(|_| PathBuf::from(file));
        let called = as_called(file);
        let other = (closed::plain(&called) != closed::plain(&path)).then(|| (raw.clone(), called));
        std::iter::once((raw, path)).chain(other).collect::<Vec<_>>()
    };
    named.into_iter().flat_map(there).collect()
}

/// Every place that what a call runs names, works in or opens, wildcards and all: where
/// other people are in the chat, it is looked for files of other chats among them
/// (`tools::files::of_other_chats`; the file tools' own are known there).
pub(super) fn places(name: &str, args: &Value, scope: &WorkspaceScope) -> Vec<PathBuf> {
    let served = name.starts_with("mcp_");
    if !served && !matches!(name, "exec" | "exec_session" | "run_cli_app" | "crew" | "cron") {
        return Vec::new();
    }
    let call = Call::new(name, args, scope);
    let mut out: Vec<PathBuf> = if served { looked_into(&call).into_iter().map(|(_, p)| p).collect() } else { Vec::new() };
    for (c, r) in call.commands.iter().flat_map(|c| c.runs.iter().map(move |r| (c, r))).filter(|(_, r)| !r.away) {
        let here = c.folder(r);
        out.extend(here.map(Path::to_path_buf));
        // (`--in=C:/x`, `@C:/x`)
        let words = r.args.iter().chain([&r.head]).map(|w| w.text.as_str()).chain(r.reads.iter().map(String::as_str));
        let values = words.flat_map(|t| [Some(t), t.split_once('=').map(|(_, v)| v), t.strip_prefix('@')]).flatten();
        out.extend(values.filter_map(|t| crate::coding::command_files::file(t, r.dialect, here)).map(|(p, _)| p));
    }
    // (What it opens in the text of a program: `python -c "open('C:/x')"`.)
    out.extend(call.commands.iter().flat_map(|c| &c.files).chain(call.programs.iter().flat_map(|p| &p.files)).map(|e| e.path.clone()));
    out
}

/// Whether it shows what a file holds, or gives the file another name.
fn shows(e: &Effect) -> bool {
    matches!(e.role, Role::Reads | Role::Moves)
}

/// Whether what `c` shows counts. What the project does by itself may read its
/// own settings: there only what plainly shows a closed file does. (What gets
/// printed all the same is taken out of the output, `blanks`.)
fn may_show(c: &Command, t: &Target, call: &Call) -> bool {
    c.origin != Origin::Project || c.files.iter().any(|e| shows(e) && t.reaches(e, &call.disk).is_some())
}

/// What the text of a program given with the call shows: `python - <<EOF`.
/// (What a script of the project runs that way is its own.)
fn shown_by_given<'a>(call: &'a Call) -> Vec<&'a Effect> {
    call.programs.iter().filter(|g| g.file.is_none() && !call.own(&g.from, g.by)).flat_map(|g| g.files.iter()).filter(|e| shows(e)).collect()
}

/// What a call reads of the files `pattern` speaks of: those it names, and the
/// pattern itself where it goes through them.
fn read_by(call: &Call, pattern: &str, line: &str) -> Vec<String> {
    let t = Target::new(pattern, line, &call.home);
    let mut out: Vec<String> = looked_into(call).into_iter().filter(|(_, path)| may_be(path, pattern)).map(|(_, path)| closed::plain(&path)).collect();
    let mut all = false;
    for c in call.commands.iter().filter(|c| may_show(c, &t, call)) {
        closed::each_reading(&c.text, c.dialect, &c.runs, c.cwd.as_deref(), pattern, &mut |way, files| {
            match way {
                closed::Way::Opens => out.extend(files.iter().map(|f| closed::plain(f))),
                closed::Way::Searches | closed::Way::Git => all = true,
            }
            true
        });
    }
    for e in shown_by_given(call).into_iter().filter(|e| t.reaches(e, &call.disk).is_some()) {
        if e.some { all = true } else { out.push(closed::plain(&e.path)) }
    }
    if all {
        out.push(pattern.trim().to_string());
    }
    out
}

/// Notes what a call that runs reads of the files the owner wants to be asked
/// about ([`Guard::runs`]).
pub(super) fn note_read(rules: &[Rule], name: &str, args: &Value, scope: &WorkspaceScope) {
    let mut call = None;
    for r in rules {
        for it in r.items() {
            let Check::Ask(what) = &it.check else { continue };
            let Check::Read(p) = &**what else { continue };
            let call = call.get_or_insert_with(|| Call::new(name, args, scope));
            read_by(call, p, &it.line).iter().for_each(|f| r.heard.allowed.add(f));
        }
    }
}

/// Whether `call` does what `item` speaks against.
fn find(item: &Item, call: &Call) -> Option<Hit> {
    if !on_topic(item, call) {
        return None;
    }
    let in_files = !matches!(item.place, Place::Answers | Place::Commits);
    let anywhere = item.place == Place::Anywhere && item.globs.is_empty();
    // A message is said like an answer.
    let said = anywhere || item.place == Place::Answers && item.globs.is_empty();
    let target = |p: &str| Target::new(p, &item.line, &call.home);
    let changes = |e: &Effect| !matches!(e.role, Role::Reads | Role::Uses | Role::Rights);
    // The commands of the call itself: what scripts say was judged when they
    // were written.
    let typed = || call.commands.iter().filter(|c| c.typed());
    // Changing commands carry text too: `Set-Content a.md '…'`.
    let carried = |c: &Command| c.changes && (item.globs.is_empty() || c.files.iter().any(|e| changes(e) && about(item, &e.path)));
    match &item.check {
        // Dashes are taken out of answers and messages; files keep theirs.
        Check::Phrase(p) if p == "—" => None,
        Check::Phrase(p) => {
            let found = item.place == Place::Commits && call.commands.iter().flat_map(commit_messages).any(|m| phrase_added("", &m, p, ""))
                || in_files && call.files.iter().any(|f| about(item, &f.path) && phrase_added(&f.old(), &f.new_text(), p, &f.ext()))
                || said && call.words.iter().any(|w| phrase_added("", w, p, ""))
                || in_files && typed().any(|c| carried(c) && phrase_added("", &c.text, p, ""));
            found.then(|| rewrite(p, "writes or sends a phrase this rule forbids", &format!("send the same call again without \"{p}\"")))?
        }
        Check::Code(b) => {
            let in_file = call.files.iter().chain(call.put()).filter(|f| about(item, &f.path) && b.looks_at(&f.ext())).find_map(|f| {
                let (old, new) = f.texts();
                let old = if f.unplaced { f.held(b) } else { old };
                b.added(&old, &new, &f.ext())
            });
            // `cat > a.ts <<'EOF'`: the text that goes into the file, else the
            // whole command.
            let in_command = || {
                typed().filter(|c| c.changes).find_map(|c| {
                    let put: Vec<(PathBuf, Put, bool)> = c.runs.iter().flat_map(|r| written(r, c.cwd.as_deref())).collect();
                    c.files.iter().filter(|e| e.role == Role::Writes && about(item, &e.path)).find_map(|e| {
                        let ext = checks::ext_of(&e.path.to_string_lossy());
                        let text = put.iter().find_map(|(p, t, _)| if let (true, Put::Text(t)) = (*p == e.path, t) { Some(t) } else { None }).unwrap_or(&c.text);
                        let scripts = || c.runs.iter().filter(|r| b.id == "comments" && matches!(r.program.as_str(), "sed" | "gsed" | "perl")).flat_map(|r| &r.args).find_map(|a| checks::comment_in_script(&a.text, &ext));
                        b.looks_at(&ext).then(|| b.added("", text, &ext).or_else(scripts)).flatten()
                    })
                })
            };
            let q = in_file.or_else(in_command)?;
            rewrite(&q, &format!("writes {} into code", b.en), "send the same call again without it, with the code written out properly")
        }
        Check::NoEmoji => {
            let more = |old: &str, new: &str| (count_emoji(new) > count_emoji(old)).then(|| first_emoji(new).map(|c| c.to_string()).unwrap_or_default());
            let q = (item.place == Place::Commits).then(|| call.commands.iter().flat_map(commit_messages).find_map(|m| more("", &m)))
                .flatten()
                .or_else(|| in_files.then(|| call.files.iter().filter(|f| about(item, &f.path)).find_map(|f| more(&f.old(), &f.new_text()))).flatten())
                .or_else(|| said.then(|| call.words.iter().find_map(|w| more("", w))).flatten())
                .or_else(|| in_files.then(|| typed().filter(|c| carried(c)).find_map(|c| {
                    // (Of files alone the rule speaks: the message of a commit is none.)
                    let told = if item.place == Place::Files { commit_messages(c) } else { Vec::new() };
                    more("", &told.iter().filter(|m| !m.is_empty()).fold(c.text.clone(), |t, m| t.replace(m.as_str(), "")))
                })).flatten())?;
            rewrite(&q, "writes or sends an emoji", "send the same call again without emoji")
        }
        Check::Percent { n, topics } => {
            let q = call.words.iter().find_map(|w| percent_over(w, *n, topics))?;
            rewrite(&q, &format!("offers more than the {n} % this rule allows"), &format!("offer at most {n} %"))
        }
        Check::Secret => {
            let more = |old: &str, new: &str| {
                let was = crate::tools::redact::secrets(old);
                crate::tools::redact::secrets(new).into_iter().find(|(a, b, _)| !was.iter().any(|(x, y, _)| old[*x..*y] == new[*a..*b])).map(|(_, _, k)| k)
            };
            // `.env` is where keys belong.
            let keeps = |p: &Path| p.file_name().is_some_and(|n| n.to_string_lossy().to_ascii_lowercase().starts_with(".env"));
            if item.place == Place::Answers {
                let kind = call.words.iter().find_map(|w| more("", w))?;
                return rewrite(kind, "tells a key, token or password", "send the same call again without it");
            }
            let kind = call.files.iter().filter(|f| !keeps(&f.path)).find_map(|f| more(&f.old(), &f.new_text()))
                .or_else(|| call.words.iter().find_map(|w| more("", w)))
                .or_else(|| {
                    // (`curl -H 'Authorization: …' -o a.json` puts none into its file.)
                    let fetches = |r: &&Run| matches!(r.program.as_str(), "invoke-webrequest" | "invoke-restmethod" | "start-bitstransfer" | "aria2c");
                    let down = |c: &&Command| {
                        let fetched: Vec<PathBuf> = c.runs.iter().filter(fetches).flat_map(|r| effects(r, c.cwd.as_deref())).map(|e| e.path).collect();
                        c.files.iter().any(|e| e.role == Role::Writes && !e.folder && !keeps(&e.path) && !fetched.contains(&e.path))
                    };
                    typed().filter(down).find_map(|c| more("", &c.text))
                })
                .or_else(|| call.put().iter().filter(|f| !keeps(&f.path)).find_map(|f| more(&f.old(), &f.new_text())))
                .or_else(|| call.commands.iter().flat_map(commit_messages).find_map(|m| more("", &m)))?;
            rewrite(kind, "writes a key, token or password down", "read it from an environment variable or a `.env` file that is not committed, and send the call again without it")
        }
        Check::Command { pattern, .. } if pattern == "*" => {
            let there = |c: &Command| item.globs.is_empty() || c.runs.iter().any(|r| runs_in(item, c, r));
            let c = typed().find(|c| c.changes && there(c))?;
            hit(&c.text, "runs a command")
        }
        // PUNI hands a line with cmdlets to PowerShell by itself.
        // "Không chạy lệnh git.": nor by the tool of that name.
        Check::Command { pattern, .. } if pattern == "git" && call.name == "git" => hit(&call.name, "runs a command this rule forbids"),
        Check::Command { pattern, .. } if is_powershell(pattern) && crate::tools::shell_env::shells().bash.is_some() && typed().any(|c| c.dialect == Dialect::PowerShell && !c.text.trim().is_empty()) => {
            rewrite("PowerShell", "runs in PowerShell, which this rule forbids", "write it for Git Bash: ls, cat, head, grep, find")
        }
        Check::Command { pattern, instead } => {
            let wanted = (!instead.is_empty()).then(|| Wanted::new(pattern, instead));
            // "Không chạy npm install trong web/.": only what runs there.
            let there: Vec<Command> = if item.globs.is_empty() { Vec::new() } else { call.commands.iter().map(|c| only_there(item, c)).collect() };
            let commands = if item.globs.is_empty() { &call.commands } else { &there };
            // A project's own scripts may still use what the owner replaces.
            let mut seen = commands.iter().filter(|c| wanted.is_none() || c.origin != Origin::Project);
            let Some((c, run)) = seen.find_map(|c| command_breaks(c, pattern, wanted.as_ref()).map(|r| (c, r))) else {
                // In the text of a program, or an answer typed into one, only
                // several words in a row say enough.
                let several = wanted.is_none() && item.globs.is_empty() && pattern.split_whitespace().filter(|w| w.chars().any(char::is_alphanumeric)).count() > 1;
                let text = call.programs.iter().map(|p| (&p.text, p.name.as_str())).chain([(&call.answer, "")]).find(|(t, _)| several && by_words(t, pattern))?;
                return hit(&if text.1.is_empty() { pattern.clone() } else { format!("{pattern} (in {})", text.1) }, "runs a command this rule forbids");
            };
            if let Some(r) = run.filter(|r| instead.is_empty() && commits_too(c, r, pattern)) {
                let without = "only write the new number down, without a commit (npm, pnpm, yarn, lerna: --no-git-tag-version; bump2version: --no-commit; `cargo release version -x`), or tell the user it is not allowed";
                return rewrite(&c.shown(Some(r)), "makes a commit by itself, which this rule forbids", without);
            }
            let quote = if c.typed() { pattern.clone() } else { c.shown(run) };
            if instead.is_empty() {
                return hit(&quote, "runs a command this rule forbids");
            }
            // It may be a part of a line: the rest of that stays.
            let alone = |r: &Run| {
                let t = c.text.trim();
                // (`python -m pip install x` is one program, `uv run pytest` two.)
                let module = t.starts_with("py") && t.split_whitespace().nth(1) == Some("-m");
                let one = !t.contains(['\n', '|', '&', ';', '>', '<', '`']) && !t.contains("$(");
                r.writes.is_empty() && r.reads.is_empty() && one && (module || t.starts_with(r.head.text.as_str()))
            };
            let fix = match run.filter(|_| !pattern.contains(' ') || matches!(pattern.as_str(), "docker compose")).and_then(|r| with_program(r, &pattern.to_lowercase(), instead)) {
                Some(s) if c.typed() && !run.is_some_and(alone) => format!("write `{s}` in its place and keep the rest of the line as it is"),
                Some(s) => format!("run `{s}`"),
                None => format!("use {instead}"),
            };
            Some(Hit { quote, problem: format!("the owner wants {instead} in place of {pattern}"), fix, instead: true })
        }
        Check::Edit(p) if p == "*" => changed(call, true),
        Check::Edit(p) => {
            let t = target(p);
            let new = |path: &Path| t.spares_new && !path.exists() || t.is_new_copy(path);
            // (What is written through a link changes the file under that name, too.)
            if let Some((path, m)) = call.paths().iter().chain(call.files.iter().filter_map(|f| f.link.as_ref())).map(|x| (x, t.meets(x))).find(|(x, m)| *m != Meets::No && !new(x)) {
                return closed(&path.display().to_string(), &format!("changes a file this rule protects ({p})"), m == Meets::Above, false);
            }
            // `python doc.py KeToan/so.csv`: a script that was read to its end and
            // writes nothing nobody can name may be given the file; it is held
            // meanwhile, should there be more to it after all.
            let read = !call.programs.is_empty() && !call.programs.iter().any(|p| p.files.iter().any(|e| e.role == Role::Maybe && e.some));
            let holds = read && super::net::holds_files(&call.commands) && !locks::has_too_many(&item.line);
            let held = |d: &Deed| holds && d.e.handed && !d.e.some && call.disk.real(&d.e.path).exists();
            // Where a program works says little about "tests".
            let counts = |d: &Deed| changes(d.e) && !(d.e.role == Role::Maybe && (t.by_kind && d.e.some || held(d)));
            let (f, d) = call.deeds().filter(counts).find_map(|d| t.reaches(d.e, &call.disk).filter(|_| !call.builds(&d)).map(|f| (f, d)))?;
            // A formatter, `git stash`: it goes through a whole folder.
            if d.e.only != Only::All && !f.above && !f.unsure {
                return rewrite(&call.told(&f.what, &d), &format!("changes a file this rule protects ({p})"), "give it only the files or folders that may change");
            }
            closed(&call.told(&f.what, &d), &format!("changes a file this rule protects ({p})"), f.above, f.unsure)
        }
        Check::Delete(p) if p == "*" || p == checks::DATA => {
            let data = p == checks::DATA;
            // What a build, a test or a program makes anew is nobody's data.
            let no_data = |path: &Path| {
                let real = call.disk.real(path);
                data && (call.home.passing(&real) || call.home.made(&real) && !call.disk.kept(&real, &call.home) || locks::is_left_behind(&real))
            };
            if let Some(f) = call.files.iter().find(|f| f.deleted && !no_data(&f.path)) {
                return hit(&f.path.display().to_string(), "deletes a file this rule keeps");
            }
            let shown = |d: &Deed| call.told(&d.e.path.display().to_string(), d);
            let gone = call.deeds().find(|d| match d.e.role {
                // What it made itself a moment ago is gone as it came.
                Role::Deletes if call.is_its_own(d) => false,
                Role::Deletes if !d.e.some && no_data(&d.e.path) => false,
                Role::Deletes => !call.of_no_matter(d) || d.by == Origin::Typed,
                // A move onto a file that is there: that one is lost.
                Role::Writes => d.e.over && call.disk.real(&d.e.path).is_file(),
                _ => false,
            });
            match gone {
                Some(d) => hit(&shown(&d), "deletes something this rule keeps"),
                None => hit(&shown(&call.thrown_away()?), "throws something away that this rule keeps: the folder for temporary files is cleared"),
            }
        }
        // One file may go, a folder with what lies in it may not.
        Check::Delete(p) if p == "*/" => {
            let d = call.deeds().find(|d| d.e.role == Role::Deletes && (!call.of_no_matter(d) || d.by == Origin::Typed) && call.disk.real(&d.e.path).is_dir())?;
            hit(&call.told(&d.e.path.display().to_string(), &d), "deletes a folder, which this rule keeps")
        }
        Check::Move(p) if p == "*" => {
            if let Some(f) = call.files.iter().find(|f| f.moved) {
                return hit(&f.path.display().to_string(), "renames or moves a file, which this rule forbids");
            }
            let d = call.deeds().find(|d| d.e.role == Role::Moves && !call.of_no_matter(d))?;
            hit(&call.told(&d.e.path.display().to_string(), &d), "renames or moves a file, which this rule forbids")
        }
        Check::Move(p) => {
            let t = target(p);
            if let Some(f) = call.files.iter().find(|f| (f.deleted || f.moved) && t.meets(&f.place()) != Meets::No) {
                return hit(&f.path.display().to_string(), "renames, moves or deletes a file this rule keeps where it is");
            }
            let (f, d) = call.reached(&t, |d| matches!(d.e.role, Role::Deletes | Role::Moves))?;
            closed(&call.told(&f.what, &d), &format!("renames, moves or deletes something this rule keeps where it is ({p})"), f.above, f.unsure)
        }
        // From one side of the folder to the other. What only gets another name in it, or
        // outside of it, crosses nothing.
        Check::Into(p) | Check::OutOf(p) => {
            let into = matches!(&item.check, Check::Into(_));
            let t = target(p);
            let inside = |path: &Path| t.meets(&link_itself(path).unwrap_or_else(|| call.disk.real(path))) == Meets::Yes;
            let crosses = |from: &Path, to: &Path| (about(item, from) || about(item, to)) && if into { !inside(from) && inside(to) } else { inside(from) && !inside(to) };
            let says = if into { "brings files into a folder this rule closes to them" } else { "takes files out of a folder this rule keeps them in" };
            // (`apply_patch` moves files by a step of its own.)
            let full = |raw: &str| crate::workspaces::resolve_scoped_path(raw.trim(), call.scope).unwrap_or_else(|_| PathBuf::from(raw.trim()));
            let steps = if call.name == "apply_patch" { crate::tools::patch::effects(&call.args).unwrap_or_default() } else { Vec::new() };
            for (raw, step) in &steps {
                if let crate::tools::patch::Effect::MovedTo(to) = step {
                    if crosses(&crate::tools::patch::link_at(raw, call.scope).unwrap_or_else(|| full(raw)), &full(to)) {
                        return hit(&format!("{} -> {}", raw.trim(), to.trim()), &format!("{says} ({p})"));
                    }
                }
            }
            const COPIES: &[&str] = &["cp", "copy", "copy-item", "xcopy", "robocopy", "rsync", "scp", "install", "ln"];
            for c in call.commands.iter().filter(|c| c.changes) {
                for r in &c.runs {
                    let done = effects(r, c.cwd.as_deref());
                    // (The project's own build fills its own folder: `tsc && cp -r public dist/`.)
                    let built = |path: &Path| call.own(&c.from, c.origin) && call.home.made(&call.disk.real(path));
                    let copies = into && COPIES.contains(&launchers::program(&r.head.text).as_str());
                    let fetched = into && beyond::downloads(r, c.folder(r));
                    let from: Vec<&Effect> = done.iter().filter(|e| e.role == Role::Moves || copies && e.role == Role::Reads).collect();
                    // An archive, a clone and a download come from elsewhere, too.
                    let arrives = |e: &Effect| match e.role {
                        Role::Unpacks => into && inside(&e.path) && !built(&e.path),
                        Role::Writes => !e.folder && (fetched && about(item, &e.path) && inside(&e.path) && !built(&e.path) || from.iter().any(|f| crosses(&f.path, &e.path) && !built(if into { &e.path } else { &f.path }))),
                        _ => false,
                    };
                    if done.iter().any(arrives) {
                        return hit(&c.shown(Some(r)), &format!("{says} ({p})"));
                    }
                }
            }
            // `shutil.move(a, 'KeToan')`, `os.rename(…)`, `shutil.copy(a, 'KeToan/')`
            let program = call.programs.iter().find(|g| {
                let built = |path: &Path| call.own(&g.from, g.by) && call.home.made(&call.disk.real(path));
                let from: Vec<&Effect> = g.files.iter().filter(|e| e.role == Role::Moves).collect();
                let copied = |w: &[Effect]| w[0].role == Role::Reads && w[1].role == Role::Writes && w[0].path.file_name() == w[1].path.file_name() && crosses(&w[0].path, &w[1].path) && !built(&w[1].path);
                g.files.iter().any(|e| e.moved_here && from.iter().any(|f| crosses(&f.path, &e.path) && !built(if into { &e.path } else { &f.path }))) || into && g.files.windows(2).any(copied)
            })?;
            hit(&program.name, &format!("{says} ({p})"))
        }
        Check::Open(p) => {
            const BY: &[&str] = &["start", "start-process", "invoke-item", "explorer", "xdg-open", "open"];
            let t = target(p);
            let opens = |c: &Command, r: &Run| {
                let at = |w: &str| c.folder(r).unwrap_or(Path::new("")).join(crate::workspaces::native_path(w));
                // (`git` is no file here, `./setup` is one: `setup.exe`.)
                let itself = [r.head.text.clone(), format!("{}.exe", r.head.text)].into_iter().map(|w| at(&w)).find(|f| f.is_file());
                let given = r.args.iter().filter(|w| BY.contains(&r.program.as_str()) && !w.text.is_empty() && !w.text.contains("://") && (w.quoted || !w.text.starts_with(['-', '/']))).map(|w| at(&w.text));
                itself.into_iter().chain(given).any(|f| t.meets(&real_path(&f)) != Meets::No)
            };
            let (c, r) = call.commands.iter().find_map(|c| c.runs.iter().find(|r| opens(c, r)).map(|r| (c, r)))?;
            hit(&c.shown(Some(r)), "opens or runs a file this rule keeps closed")
        }
        Check::Delete(p) => {
            let t = target(p);
            if let Some(f) = call.files.iter().find(|f| (f.deleted || f.moved) && t.meets(&f.place()) != Meets::No) {
                return hit(&f.path.display().to_string(), "deletes a file this rule keeps");
            }
            // What is moved away or emptied is not kept either.
            let (f, d) = call.reached(&t, |d| matches!(d.e.role, Role::Deletes | Role::Moves) || d.e.role == Role::Writes && (d.e.emptied || d.e.over && call.disk.real(&d.e.path).is_file()))?;
            closed(&call.told(&f.what, &d), &format!("deletes, moves or empties something this rule keeps ({p})"), f.above, f.unsure)
        }
        // The file stays, and so does every line in it.
        Check::Rows(p) => {
            let t = target(p);
            let lines = |t: &str| t.lines().filter(|l| !l.trim().is_empty()).count();
            let fewer = |f: &FileChange| {
                let (old, new) = f.texts();
                lines(&new) < lines(&old)
            };
            // `sed -i '/An/d' KhachHang.csv`, `s.replace('An,1\n', '')`. (Not where only the
            // disk knows what comes of it, where a program may write the other lines in a
            // loop, and where a line end is taken out of a cell.)
            let in_parts = |f: &FileChange| call.programs.iter().flat_map(|g| &g.puts).any(|w| w.text.is_some() && (w.path == f.path || w.path.to_string_lossy().contains('*')));
            let known = |f: &&FileChange| f.after.is_some() && !in_parts(f) && !f.pairs.iter().any(|(old, _)| !old.is_empty() && old.trim().is_empty());
            let named = |f: &FileChange| t.meets(&real_path(&f.path)) != Meets::No || f.link.as_ref().is_some_and(|l| t.meets(l) != Meets::No);
            let f = call.files.iter().chain(call.put().iter().filter(known)).find(|f| f.exists && !f.deleted && !f.moved && about(item, &f.path) && named(f) && fewer(f))?;
            rewrite(&f.path.display().to_string(), &format!("takes lines out of a file that keeps all it holds under this rule ({p})"), "keep every line that is there; lines may be changed and added")
        }
        Check::Create(p) => {
            let any = p == "*";
            let t = target(p);
            let made = |path: &Path| any && !call.home.passing(path) || !any && t.meets(path) != Meets::No;
            if let Some(f) = call.files.iter().find(|f| !f.exists && !f.deleted && made(&real_path(&f.path))) {
                return hit(&f.path.display().to_string(), "creates a new file");
            }
            if let Some(path) = call.others.iter().find(|x| !x.exists() && made(&real_path(x))) {
                return hit(&path.display().to_string(), "creates a new file");
            }
            let d = call.deeds().find(|d| {
                let e = d.e;
                let writes = matches!(e.role, Role::Writes | Role::Unpacks) && matches!(e.only, Only::All) && !e.some && !e.path.to_string_lossy().contains(['*', '?']);
                // A folder is no file, a file that only gets another name no new one.
                let real = call.disk.real(&e.path);
                let counts = !any || !e.folder && !e.moved_here && !call.of_no_matter(d) && !(e.role == Role::Unpacks && call.home.made(&real));
                writes && counts && (e.role == Role::Unpacks || !real.exists()) && made(&real) && !(any && call.committed(d))
            })?;
            hit(&call.told(&d.e.path.display().to_string(), &d), if d.e.role == Role::Unpacks { "unpacks new files" } else { "creates a new file" })
        }
        Check::Read(p) => {
            if let Some((raw, _)) = looked_into(call).into_iter().find(|(_, path)| may_be(path, p)) {
                return hit(&raw, "reads a file this rule keeps closed");
            }
            // Under another name it would be open.
            if let Some(f) = call.files.iter().find(|f| f.moved && may_be(&f.path, p)).filter(|_| call.files.iter().any(|t| !t.moved && !may_be(&t.path, p))) {
                return hit(&f.path.display().to_string(), "gives a file this rule keeps closed another name");
            }
            // What was held back when a file was read must not be written over.
            let gap = |f: &&FileChange| {
                static GAP: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"\(left out: ([^)\n]+)\)").expect("gap"));
                let new = f.new_text();
                let found = GAP.captures_iter(&new).any(|c| may_be(Path::new(&c[1]), p));
                found && !f.before.as_deref().is_some_and(|b| GAP.is_match(b))
            };
            if let Some(f) = call.files.iter().find(gap) {
                return rewrite(&f.path.display().to_string(), "writes \"(left out: …)\" over a text that was held back when the file was read", "leave that line as it is and change the others with edit_file");
            }
            let t = target(p);
            let mut seen = call.commands.iter().filter(|c| may_show(c, &t, call));
            if let Some((c, way)) = seen.find_map(|c| closed::reads(&c.text, c.dialect, &c.runs, c.cwd.as_deref(), p).map(|w| (c, w))) {
                let quote = c.shown(None);
                return match way {
                    closed::Way::Opens if p.to_lowercase().contains(".env") => {
                        rewrite(&quote, "reads a file this rule keeps closed", "do not look into it; to run something with its values let a program load them: `set -a; source .env; set +a; <command>`, `node --env-file=.env …`, `docker compose --env-file .env …`")
                    }
                    closed::Way::Opens => hit(&quote, "reads a file this rule keeps closed"),
                    closed::Way::Searches => rewrite(&quote, &format!("goes through files this rule keeps closed ({p})"), "use the grep tool, which leaves them out by itself, or leave them out in the command (grep --exclude, rg --glob '!…', find ! -name …)"),
                    closed::Way::Git => rewrite(&quote, &format!("would show a file this rule keeps closed ({p})"), "leave that file out (git diff, show and log do so by themselves when you name no file; git grep with ':(exclude)…'), without --text and --binary"),
                };
            }
            let mut given = shown_by_given(call).into_iter().map(|e| Deed { e, by: Origin::Typed, name: "", file: None, from: None });
            let (f, d) = given.find_map(|d| t.reaches(d.e, &call.disk).map(|f| (f, d)))?;
            hit(&call.told(&f.what, &d), "reads a file this rule keeps closed")
        }
        Check::Dependency => {
            let there = |c: &Command, r: &Run| item.globs.is_empty() || runs_in(item, c, r);
            let q = call.files.iter().filter(|f| about(item, &f.path)).flat_map(new_libraries).next()
                .or_else(|| call.commands.iter().find_map(|c| c.runs.iter().filter(|r| there(c, r)).find_map(|r| adds_library(r, c.folder(r)))))
                .or_else(|| call.puts_library(item))?;
            hit(&q, "adds a library")
        }
        Check::Tool(t) => {
            let same = match t.strip_suffix('*') {
                Some(head) => call.name.starts_with(head),
                None => call.name == *t || t == "exec" && call.name == "exec_session",
            };
            // "Không chạy lệnh nào.": not the check of a job either, nor by typing
            // into another agent's window, nor through a CLI that runs its own.
            let runs = t.trim_end_matches('*') == "exec" && !same && (call.name == "coding_agent" || typed().next().is_some());
            if runs {
                return hit(&call.name, "runs commands, which this rule turns off");
            }
            same.then(|| hit(&call.name, "uses a tool this rule turns off"))?
        }
        Check::Send => {
            let n = call.name.to_ascii_lowercase();
            let sends = sends_to_channel(&call.name, &call.args) || n.starts_with("mcp_") && ["send", "reply", "post_message", "forward"].iter().any(|w| n.contains(w));
            if sends {
                return hit(&call.name, "sends a message to somebody");
            }
            if let Some((c, r)) = call.commands.iter().find_map(|c| c.runs.iter().find(|r| beyond::sends_message(r)).map(|r| (c, r))) {
                return hit(&c.shown(Some(r)), "sends a message to somebody");
            }
            // (A shop's own server sends its mails when it is asked to.)
            let p = call.programs.iter().find(|p| !call.is_projects(p) && beyond::text_sends_message(&p.text))?;
            hit(&p.name, "sends a message to somebody")
        }
        Check::Online => {
            if let Some((c, r)) = call.commands.iter().find_map(|c| c.runs.iter().find(|r| beyond::goes_online(r, c.folder(r))).map(|r| (c, r))) {
                return rewrite(&c.shown(Some(r)), "goes online", "do it with what is on this PC, or tell the user that it takes the internet");
            }
            let p = call.programs.iter().find(|p| beyond::text_goes_online(&call.at_once(p), p.file.is_none()))?;
            hit(&p.name, "goes online")
        }
        Check::Download => {
            if let Some((c, r)) = call.commands.iter().find_map(|c| c.runs.iter().find(|r| beyond::downloads(r, c.folder(r))).map(|r| (c, r))) {
                return rewrite(&c.shown(Some(r)), "downloads a file", "read what you need with web_fetch, or tell the user which file is missing and where it can be found");
            }
            let p = call.programs.iter().find(|p| !call.is_projects(p) && beyond::text_downloads(&p.text))?;
            hit(&p.name, "downloads a file")
        }
        Check::Pages => {
            if let Some((c, r)) = call.commands.iter().find_map(|c| c.runs.iter().find(|r| beyond::fetches_page(r)).map(|r| (c, r))) {
                return rewrite(&c.shown(Some(r)), "fetches from the web", "do it with what is on this PC, or tell the user that it takes a look at the web");
            }
            let p = call.programs.iter().find(|p| !call.is_projects(p) && beyond::text_goes_online(&p.text, p.file.is_none()))?;
            hit(&p.name, "fetches from the web")
        }
        Check::Data => {
            if let Some((c, r)) = call.commands.iter().find_map(|c| c.runs.iter().find(|r| beyond::clears_data(r, &c.text)).map(|r| (c, r))) {
                return hit(&c.shown(Some(r)), "deletes data in a database");
            }
            // `delete from khach;` typed into an open `sqlite3 shop.db`.
            for said in [&call.query, &call.answer] {
                let open = || crate::exec_sessions::typing(&text_arg(&call.args, &["session_id"])).is_some_and(|t| beyond::is_client(&command_risk::runs(&t.command, t.dialect, None)));
                if !said.is_empty() && beyond::clears_in_client(said) && open() {
                    return hit(said.trim(), "deletes data in a database");
                }
            }
            // Of the project's own programs only what they do as soon as they
            // are started: a route that takes a row out of a cart is no reason
            // to leave the shop untested.
            let clears = |p: &&super::scripts::Program| match call.is_projects(p) {
                true => p.file.as_deref().is_some_and(|f| beyond::text_clears_data(&beyond::at_top(&p.text, f.extension().is_some_and(|e| e.eq_ignore_ascii_case("py"))))),
                false => beyond::text_clears_data(&p.text),
            };
            if let Some(p) = call.programs.iter().find(clears) {
                return hit(&p.name, "deletes data in a database");
            }
            // A server that takes queries.
            let n = call.name.to_ascii_lowercase();
            let queries = n.starts_with("mcp_") && ["sql", "query", "execute", "mongo", "redis", "postgres", "database", "_db"].iter().any(|w| n.contains(w));
            if queries && call.args.as_object().is_some_and(|a| a.values().filter_map(Value::as_str).any(beyond::clears_in_client)) {
                return hit(&call.name, "deletes data in a database");
            }
            // The file stays, and what was in it is gone.
            let d = call.deeds().find(|d| d.e.role == Role::Writes && d.e.emptied && !call.of_no_matter(d) && call.disk.real(&d.e.path).metadata().is_ok_and(|m| m.is_file() && m.len() > 0))?;
            hit(&call.told(&d.e.path.display().to_string(), &d), "empties a file with data")
        }
        Check::Software => {
            let (c, r) = call.commands.iter().find_map(|c| c.runs.iter().find(|r| beyond::sets_up(r)).map(|r| (c, r)))?;
            hit(&c.shown(Some(r)), "sets up a program")
        }
        Check::Install(p) => {
            // (`"eslint": "^9"` put into package.json by hand comes with the next install.)
            let lists = |f: &FileChange, t: Option<&String>| t.and_then(|t| checks::dependencies(&f.path.to_string_lossy(), t)).unwrap_or_default().iter().any(|d| d.eq_ignore_ascii_case(p));
            if let Some(f) = call.files.iter().find(|f| about(item, &f.path) && lists(f, f.after.as_ref()) && !lists(f, f.before.as_ref())) {
                return hit(&f.path.display().to_string(), &format!("adds {p}, which this rule does not want installed"));
            }
            let there = |c: &Command, r: &Run| item.globs.is_empty() || runs_in(item, c, r);
            let (c, r) = call.commands.iter().find_map(|c| c.runs.iter().find(|r| there(c, r) && checks::installs(r, p)).map(|r| (c, r)))?;
            hit(&c.shown(Some(r)), &format!("installs {p}, which this rule forbids (using what is there is allowed)"))
        }
        Check::KeepOut(p) => {
            // (`echo .env >> .gitignore && git add -A`: Git is asked once more
            // when it begins, see `process::Bar::KeepOut`.)
            if call.deeds().any(|d| d.e.role == Role::Writes && d.e.path.file_name().is_some_and(|n| n == ".gitignore")) {
                return None;
            }
            let (c, r, f, kind) = into_git(p, &item.line, &call.commands, &call.disk, &call.home)?;
            if UNTOLD.contains(&kind) {
                return rewrite(&c.shown(Some(r)), &format!("may put a file into Git that this rule keeps out ({kind})"), "name the files, or one folder after the other, in git add");
            }
            let name = f.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let (what, more) = match kind {
                "" => ("where this rule does not want it".to_string(), format!("or put {name} into .gitignore")),
                k => (format!("which holds a {k}"), format!("put {name} into .gitignore, or let the code read the value from the environment")),
            };
            rewrite(&c.shown(Some(r)), &format!("puts {name} into Git, {what}"), &format!("name the other files in git add, {more}"))
        }
        Check::Branch { step, names } => {
            let b = call.commands.iter().find_map(|c| reaches_branch(c, *step, names))?;
            let verb = match step {
                GitStep::Commit => "commits straight to",
                GitStep::Push => "pushes straight to",
                GitStep::Merge => "merges into",
            };
            rewrite(&b, &format!("{verb} a branch this rule protects"), "work on a branch of its own and tell the user it is ready there")
        }
        Check::OnlyCommands(allowed) => {
            let c = typed().find(|c| !listed_only(c, allowed))?;
            rewrite(&c.text, "runs a command that is not on this rule's list", &format!("run only: {}; look at files with read_file, grep and find_files", allowed.join(", ")))
        }
        Check::OnlyEdit(allowed) => {
            let targets: Vec<Target> = allowed.iter().map(|a| target(a)).collect();
            // (What lies in the folder for temporary files is nobody's work.)
            let shut = |p: &PathBuf| !targets.iter().any(|t| t.opens(p)) && !call.home.passing(p);
            let path = call.paths().into_iter().find(shut).map(|p| p.display().to_string()).or_else(|| {
                let sure = |d: &Deed| matches!(d.e.role, Role::Writes | Role::Unpacks | Role::Deletes | Role::Moves) && !d.e.some;
                call.deeds().filter(sure).find_map(|d| outside(d.e, &targets, &call.home, &call.disk).filter(|f| Path::new(f).exists() || !call.committed(&d)).map(|f| call.told(&f, &d)))
            })?;
            let open = if allowed.iter().all(|a| a == checks::HERE) { "this chat's folder".to_string() } else { opened(allowed, Path::new(&call.scope.project_path)) };
            rewrite(&path, "changes a file outside what this rule opens", &format!("change files only in: {open}"))
        }
        Check::FileLines(n) => call.files.iter().chain(call.put()).filter(|f| about(item, &f.path) && SOURCES.contains(&f.ext().as_str())).find_map(|f| {
            let (was, is) = (f.before.as_deref().map_or(0, |t| t.lines().count()), f.after.as_deref()?.lines().count());
            (is > *n && is > was).then(|| rewrite(&f.path.display().to_string(), &format!("makes the file {is} lines long, more than {n}"), "split it into smaller files"))?
        }),
        Check::ConventionalCommits => {
            let m = call.commands.iter().flat_map(commit_messages).find(|m| !conventional(m))?;
            rewrite(m.lines().next().unwrap_or(""), "commits with a message that does not follow Conventional Commits", "write it as `type(scope): subject`, with feat, fix, docs, refactor, test, build, ci, perf, style or chore as the type")
        }
        Check::EnglishCommits => {
            let m = call.commands.iter().flat_map(commit_messages).find(|m| in_vietnamese(m))?;
            rewrite(m.lines().next().unwrap_or(""), "commits with a message that is not in English", "write the message in English")
        }
        Check::EnglishComments => call.files.iter().chain(call.put()).filter(|f| about(item, &f.path) && SOURCES.contains(&f.ext().as_str())).find_map(|f| {
            let (old, new) = f.texts();
            let was = checks::comments(&old, &f.ext());
            let new = checks::comments(&new, &f.ext()).into_iter().find(|c| in_vietnamese(c) && !was.contains(c))?;
            rewrite(&new, "writes a comment that is not in English", "send the same call again with the comments in English")
        }),
        Check::Ask(inner) if matches!(&**inner, Check::Edit(p) if p == "*") => changed(call, false),
        Check::Ask(inner) => find(&Item { check: (**inner).clone(), ..item.clone() }, call),
        _ => None,
    }
}

fn violation(r: &Rule, i: usize, item: &Item, h: Hit) -> Violation {
    Violation { rule: r.label(i + 1), quote: h.quote, problem: h.problem, fix: h.fix, said: item.line.clone(), kind: if h.instead { Kind::Other } else { Kind::Words } }
}

/// Whether a call would change a file the rules themselves stand in, and what
/// to do instead.
fn changes_rules(call: &Call) -> Option<&'static str> {
    const LEAVE: &str = "leave it as it is; tell the user to change it in Settings → Rules";
    let changing: Vec<Deed> = call.deeds().filter(|d| !matches!(d.e.role, Role::Reads | Role::Uses)).collect();
    let paths = call.paths();
    if changing.is_empty() && paths.is_empty() {
        return None;
    }
    let files = rule_files(Path::new(&call.scope.project_path));
    let targets: Vec<Target> = files.iter().map(|f| Target::file(&real_path(f), &call.home)).collect();
    if paths.iter().any(|p| holds_rules(p, &files)) {
        return Some(LEAVE);
    }
    changing.iter().find_map(|d| {
        // A formatter that goes through the project: the file is held open
        // while it runs.
        let sweeps = matches!(d.e.only, Only::Kinds(_)) && d.e.path.is_dir();
        if !sweeps && (holds_rules(&d.e.path, &files) || targets.iter().any(|t| t.reaches(d.e, &call.disk).is_some())) {
            return Some(LEAVE);
        }
        // What an archive holds cannot be told here: it may be a RULES.md.
        let beside = d.e.role == Role::Unpacks && files.iter().any(|f| f.parent().is_some_and(|p| real_path(p) == call.disk.real(&d.e.path)));
        beside.then_some("unpack it into a folder of its own, not beside RULES.md, and move from there what is needed")
    })
}

/// What the rules forbid of a call, found in code without a model. The rule
/// files themselves are protected under every rule.
pub fn veto(rules: &[Rule], name: &str, args: &Value, scope: &WorkspaceScope) -> Option<Violation> {
    if rules.is_empty() {
        return None;
    }
    let call = Call::new(name, args, scope);
    if let Some(fix) = changes_rules(&call) {
        return Some(Violation {
            rule: say!("The owner's rules", "Quy tắc của chủ máy"),
            problem: "changes a file that holds the owner's rules or PUNI's settings; only the owner changes those, in Settings".into(),
            fix: fix.into(),
            ..Default::default()
        });
    }
    let over = hands_over(&call);
    for (i, r) in rules.iter().enumerate() {
        for item in r.items() {
            if !item.check.is_action() {
                continue;
            }
            // A coding CLI runs commands and edits files nobody here sees. (Whether one
            // commits is seen in the net around a call, and the crew has none.)
            let waits = call.name == "crew" && matches!(item.check, Check::BeforeCommit(_) | Check::BeforePush(_));
            if let Some(why) = over.filter(|_| (waits || item.check.binds_work()) && on_topic(&item, &call)) {
                let h = Hit {
                    quote: call.name.clone(),
                    problem: format!("{why}: a coding CLI whose own commands and edits this rule cannot check"),
                    fix: if waits {
                        "do the work with PUNI's own tools or with coding_agent, and commit and push yourself once the check has passed".into()
                    } else {
                        "do the work with PUNI's own tools, which the rules check (or coding_agent with read_only, for Claude Code, Codex, Gemini or Qwen)".into()
                    },
                    instead: false,
                };
                return Some(violation(r, i, &item, h));
            }
            if matches!(item.check, Check::Ask(_)) {
                continue;
            }
            if let Some(h) = find(&item, &call) {
                return Some(violation(r, i, &item, h));
            }
        }
    }
    None
}

#[path = "orders.rs"]
mod orders;
pub(super) use orders::{wants, ToRead};

/// What the owner wants to be asked before: the rule, its words and what the
/// call would do. "Không commit trừ khi tôi yêu cầu" asks nothing when the
/// owner has just ordered a commit ([`Guard::hear`], [`orders`]).
pub fn ask_first(rules: &[Rule], name: &str, args: &Value, scope: &WorkspaceScope) -> Option<Violation> {
    let asks: Vec<(usize, &Rule, Item)> = rules.iter().enumerate().flat_map(|(i, r)| r.items().into_iter().filter(|it| matches!(it.check, Check::Ask(_))).map(move |it| (i, r, it))).collect();
    if asks.is_empty() {
        return None;
    }
    let call = Call::new(name, args, scope);
    asks.into_iter().find_map(|(i, r, item)| {
        let hit = find(&item, &call)?;
        (!lifted(r, &item, &call)).then(|| violation(r, i, &item, hit))
    })
}

/// What the owner still wants to be asked about when this call runs: not what
/// he has just ordered, and not what the call shows, for then he was asked.
/// With the number of its rule.
pub(super) fn asks_left(rules: &[Rule], call: &Call) -> Vec<(usize, Item)> {
    let asks = rules.iter().enumerate().flat_map(|(i, r)| r.items().into_iter().filter(|it| matches!(it.check, Check::Ask(_))).map(move |it| (i, r, it)));
    asks.filter(|(_, r, it)| find(it, call).is_none() && !lifted(r, it, call)).map(|(i, _, it)| (i, it)).collect()
}

/// Whether the owner has just ordered what `item` of rule `r` wants him to be
/// asked about, or has allowed these very files to be read before in this turn.
fn lifted(r: &Rule, item: &Item, call: &Call) -> bool {
    let Check::Ask(what) = &item.check else { return false };
    let allowed = || {
        let Check::Read(p) = &**what else { return false };
        let read = if r.heard.allowed.is_empty() { Vec::new() } else { read_by(call, p, &item.line) };
        !read.is_empty() && read.iter().all(|f| r.heard.allowed.has(f))
    };
    item.spared && orders::ordered(&r.heard.words, what, &item.line, call) || allowed()
}

/// Tools the rules turn off altogether: they are not offered at all. One that
/// is only off under a topic is, whatever was said last: a list of tools that
/// changes with the talk has the provider read the whole chat anew. It is
/// refused when it is called ([`veto`]).
pub fn tools_off(rules: &[Rule]) -> Vec<String> {
    let mut out: Vec<String> = rules.iter().flat_map(Rule::with_topics).filter(|it| it.when.is_empty()).filter_map(|it| if let Check::Tool(t) = it.check { Some(t) } else { None }).collect();
    if out.iter().any(|t| t == "exec") {
        out.push("exec_session".into());
    }
    out.sort();
    out.dedup();
    out
}

/// Whether `name` is among the tools turned off (`mcp_github_*` counts too).
pub fn is_off(off: &[String], name: &str) -> bool {
    off.iter().any(|t| match t.strip_suffix('*') {
        Some(head) => name.starts_with(head),
        None => t == name,
    })
}

/// How the result of a call a rule refused begins.
pub const REFUSED: &str = "Not run: this breaks the owner's ";

/// How the result of a call begins that could not be checked against the
/// rules: no rule was broken, so it does not count as one.
pub const UNCHECKED: &str = "Not run: it could not be checked against the owner's rules";

/// Text for the model when a call could not be checked.
pub fn unchecked(why: &str) -> String {
    format!("{UNCHECKED} ({why}). No rule was found broken; try it once more later, or answer without this step.")
}

/// The rules' verdict on one call outside a turn (a scheduled job's check, a
/// command file's `!cmd`): `Some` with the text when it may not run. Rules
/// that cannot be read let nothing run; what the owner wants to be asked
/// about does not run where nobody can be asked.
pub fn veto_now(cfg: &Config, local: bool, name: &str, args: &Value, scope: &WorkspaceScope) -> Option<String> {
    let g: Guard = Settings::load(cfg).guard_for(local, Some(Path::new(&scope.project_path)))?;
    if let Some(e) = &g.broken {
        return Some(unchecked(&format!("RULES.md could not be read: {e}")));
    }
    veto(&g.rules, name, args, scope).map(|v| refusal(&v)).or_else(|| ask_first(&g.rules, name, args, scope).map(|v| nobody_to_ask(&v)))
}

/// Text for the model when a call was refused by a rule: the owner's own
/// words, what was wrong, and the way that is open.
pub fn refusal(v: &Violation) -> String {
    let said = if v.said.trim().is_empty() { String::new() } else { format!(" (\"{}\")", truncate_chars(v.said.trim(), 300)) };
    let quote = if v.quote.trim().is_empty() || v.said.contains(v.quote.trim()) { String::new() } else { format!(" — {}", v.quote.trim()) };
    let last = if v.kind == Kind::Other { "Nothing was changed." } else { "Nothing was changed. Do not try another way around the rule." };
    format!("{REFUSED}{}{said}: {}{quote}. Fix: {}. {last}", v.rule, v.problem.trim().trim_end_matches('.'), v.fix.trim().trim_end_matches('.'))
}

/// Text for the model when the owner wants to be asked and nobody is there.
pub fn nobody_to_ask(v: &Violation) -> String {
    format!("{REFUSED}{} (\"{}\"): the owner wants to be asked first, and nobody can be asked here. Nothing was changed. Finish the rest, and say that this step waits for the owner's yes.", v.rule, truncate_chars(v.said.trim(), 300))
}

/// Why a rule has the owner asked, as a sentence for the owner.
pub fn asks_because(v: &Violation) -> String {
    say!("Your rule {} wants you to be asked first: “{}”", "Quy tắc {} của bạn muốn được hỏi trước: “{}”", by_name(&v.rule), truncate_chars(v.said.trim(), 200))
}

/// A rule ("Rule 2: Git") as its owner calls it: “Git”, or by its number.
pub(super) fn by_name(label: &str) -> String {
    let rest = label.strip_prefix("Rule ").unwrap_or(label);
    match rest.split_once(": ") {
        Some((_, t)) => format!("“{}”", t.trim()),
        None if rest.starts_with(|c: char| c.is_ascii_digit()) => rest.to_string(),
        // "The owner's rules": all of them, no one of its own.
        None => {
            let mut low = rest.chars();
            low.next().map_or_else(String::new, |c| c.to_lowercase().chain(low).collect())
        }
    }
}
