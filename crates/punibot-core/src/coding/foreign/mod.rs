//! Importing conversations recorded by other coding CLIs, so a chat started
//! there can be continued here, and keeping the imported chats in sync with
//! them. The sources are in [`SOURCES`]: Claude Code (`~/.claude/projects`),
//! Codex (`~/.codex/sessions`), MiniMax Agent (`~/.minimax/v2/sessions`, see
//! [`pi`]), Aizen (`~/.aizen/sessions`, [`aizen`]) and pi
//! (`~/.pi/agent/sessions`, [`pi`]). Claude Code and Codex were ported from
//! aizen's `foreign_session.rs` with its known gaps fixed: Claude lines that
//! belong to one API message are merged, every `tool_result` part is kept,
//! Codex `custom_tool_call.input` is read, and an unanswered call gets its
//! placeholder result right after it, not at the end of the history.
//!
//! An imported chat remembers where it came from (session metadata
//! `imported_from`) and `<data>/imports.json` remembers which chat a
//! conversation became, so importing it again, opening the chat, or the
//! background pass for `tools.coding.syncSources` ([`spawn_sync_loop`]) bring
//! that chat up to date ([`sync_chat`]) instead of making a second one. It also
//! knows the sessions PUNI itself has had these CLIs work in ([`remember_own`]),
//! which are not listed.

pub mod aizen;
pub mod antigravity;
pub mod codex;
pub mod grok;
pub mod opencode;
pub mod pi;
pub mod qoder;
pub mod qwen;
pub mod workbuddy;

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::db::StoredMessage;
use crate::state::{AppState, WorkspaceScope};

/// The CLIs whose conversations can be brought in: (id, name).
pub const SOURCES: &[(&str, &str)] = &[
    ("claude", "Claude Code"),
    ("codex", "Codex"),
    ("minimax", "MiniMax Code"),
    ("aizen", "Aizen"),
    ("pi", "pi"),
    ("qoder", "Qoder"),
    ("opencode", "OpenCode"),
    ("kilo", "Kilo"),
    ("grok", "Grok CLI"),
    ("workbuddy", "WorkBuddy"),
    ("codebuddy", "CodeBuddy"),
    ("qwen", "Qwen Code"),
    ("gemini", "Gemini CLI"),
    ("antigravity", "Antigravity"),
];

/// The name of a source.
pub fn source_label(id: &str) -> &'static str {
    SOURCES.iter().find(|(s, _)| *s == id).map(|(_, l)| *l).unwrap_or("CLI")
}

/// The id of a source as it is written in [`SOURCES`] (for `&'static str` fields).
pub fn source_id(id: &str) -> Option<&'static str> {
    let id = id.trim().to_lowercase();
    SOURCES.iter().find(|(s, l)| *s == id || l.to_lowercase() == id).map(|(s, _)| *s)
}

/// One conversation found on disk.
#[derive(Debug, Clone)]
pub struct ForeignSession {
    /// An id of [`SOURCES`].
    pub source: &'static str,
    pub path: PathBuf,
    /// What it is called within its source: the session id where the source
    /// has one, else the file's path.
    pub id: String,
    pub cwd: String,
    pub title: String,
    pub turns: usize,
    pub modified_ms: i64,
}

impl ForeignSession {
    pub fn source_label(&self) -> &'static str {
        source_label(self.source)
    }

    /// What it is called across sources, in the index of imports.
    pub fn key(&self) -> String {
        format!("{}:{}", self.source, self.id)
    }
}

/// A message rebuilt from a transcript.
#[derive(Debug, Clone, PartialEq)]
pub struct Msg {
    pub role: String,
    pub content: String,
    /// (id, name, arguments JSON text)
    pub calls: Vec<(String, String, String)>,
    pub call_id: Option<String>,
    pub name: Option<String>,
    /// When it was said (ms), as the transcript has it; 0 or less: it does not
    /// say ([`Clock`]).
    pub at: i64,
}

/// Gives the messages of a transcript their times while it is read: what a
/// record brings was said when the record says it was.
#[derive(Default)]
struct Clock(i64);

impl Clock {
    /// `record` is read next.
    fn tick(&mut self, out: &mut [Msg], record: &Value) {
        self.tick_at(out, time_of(record));
    }

    fn tick_at(&mut self, out: &mut [Msg], at: Option<i64>) {
        self.done(out);
        if let Some(at) = at {
            self.0 = at;
        }
    }

    /// The messages added since the last record.
    fn done(&self, out: &mut [Msg]) {
        // (Those before them have a time, or -1.)
        for m in out.iter_mut().rev().take_while(|m| m.at == 0) {
            m.at = if self.0 > 0 { self.0 } else { -1 };
        }
    }
}

/// The time a record of a transcript carries, in milliseconds.
fn time_of(v: &Value) -> Option<i64> {
    let at = ["timestamp", "created_at", "createdAt", "time", "ts"].iter().find_map(|k| v.get(*k).filter(|t| !t.is_null()))?;
    match at {
        Value::String(s) => match s.trim().parse::<f64>() {
            Ok(n) => epoch_ms(n),
            Err(_) => chrono::DateTime::parse_from_rfc3339(s.trim()).ok().map(|t| t.timestamp_millis()),
        },
        Value::Number(n) => n.as_f64().and_then(epoch_ms),
        // OpenCode: `{created, completed}`.
        Value::Object(o) => o.get("created").and_then(Value::as_f64).and_then(epoch_ms),
        _ => None,
    }
}

/// Seconds, milliseconds or microseconds since 1970, by their size. What lies
/// before 2001 is some other number.
fn epoch_ms(n: f64) -> Option<i64> {
    let ms = match n {
        n if n >= 1e14 => n / 1e3,
        n if n >= 1e11 => n,
        n => n * 1e3,
    };
    (ms.is_finite() && (1e12..1e13).contains(&ms)).then_some(ms as i64)
}

impl Msg {
    fn text(role: &str, content: String) -> Self {
        Self { role: role.into(), content, calls: Vec::new(), call_id: None, name: None, at: 0 }
    }
    fn tool(id: String, name: Option<String>, content: String) -> Self {
        Self { role: "tool".into(), content, calls: Vec::new(), call_id: Some(id), name, at: 0 }
    }
}

const NO_RESULT: &str = "(no result recorded; imported from another CLI's transcript)";
/// Longest tool result kept from an imported transcript.
const MAX_TOOL_CHARS: usize = 4000;

fn home() -> PathBuf {
    std::env::var_os("PUNIBOT_FOREIGN_HOME").map(PathBuf::from).or_else(dirs::home_dir).unwrap_or_default()
}

/// A folder named by an environment variable (`CODEX_HOME` …), with `~`
/// expanded; never while tests point [`home`] somewhere else.
fn env_dir(var: &str) -> Option<PathBuf> {
    if std::env::var_os("PUNIBOT_FOREIGN_HOME").is_some() {
        return None;
    }
    let v = std::env::var(var).ok()?;
    let v = v.trim();
    if v.is_empty() {
        return None;
    }
    Some(match v.strip_prefix('~') {
        Some(rest) => home().join(rest.trim_start_matches(['/', '\\'])),
        None => PathBuf::from(v),
    })
}

fn claude_dir(base: &Path) -> PathBuf {
    env_dir("CLAUDE_CONFIG_DIR").unwrap_or_else(|| base.join(".claude"))
}

fn codex_dir(base: &Path) -> PathBuf {
    env_dir("CODEX_HOME").unwrap_or_else(|| base.join(".codex"))
}

fn minimax_dir(base: &Path) -> PathBuf {
    let dir = base.join(".minimax");
    if dir.is_dir() {
        dir
    } else {
        base.join(".mavis")
    }
}

/// pi's folder (`PI_CODING_AGENT_DIR`, else `~/.pi/agent`).
fn pi_dir(base: &Path) -> PathBuf {
    env_dir("PI_CODING_AGENT_DIR").unwrap_or_else(|| base.join(".pi").join("agent"))
}

/// Where pi keeps sessions: (folder, one sub-folder per working folder?).
fn pi_session_roots(base: &Path) -> Vec<(PathBuf, bool)> {
    let agent = pi_dir(base);
    let mut roots = vec![(agent.join("sessions"), true)];
    if let Some(d) = env_dir("PI_CODING_AGENT_SESSION_DIR") {
        roots.push((d, false));
    }
    let settings = fs::read_to_string(agent.join("settings.json")).ok().and_then(|t| serde_json::from_str::<Value>(t.trim_start_matches('\u{feff}')).ok());
    if let Some(dir) = settings.as_ref().and_then(|s| s.get("sessionDir")).and_then(Value::as_str).map(str::trim).filter(|d| !d.is_empty()) {
        let p = PathBuf::from(dir);
        if p.is_absolute() {
            roots.push((p, false));
        }
    }
    roots
}

/// Lower-case, forward slashes, no `\\?\` prefix or trailing slash.
fn norm(p: &str) -> String {
    let canon = fs::canonicalize(p).map(|c| c.to_string_lossy().to_string()).unwrap_or_else(|_| p.to_string());
    let s = canon.trim_start_matches(r"\\?\").replace('\\', "/").to_lowercase();
    s.trim_end_matches('/').to_string()
}

/// Whether a transcript recorded in `cwd` belongs to `project` (same folder or below it).
fn belongs(cwd: &str, project: &str) -> bool {
    let (c, p) = (norm(cwd), norm(project));
    !c.is_empty() && (c == p || c.starts_with(&format!("{p}/")))
}

fn modified_ms(p: &Path) -> i64 {
    fs::metadata(p).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// (modified, size) of a file: what tells that a transcript changed.
fn stamp(p: &Path) -> (i64, u64) {
    (modified_ms(p), fs::metadata(p).map(|m| m.len()).unwrap_or(0))
}

/// What the harnesses put around or beside a prompt.
const ENVELOPES: &[&str] = &[
    "local-command-caveat",
    "local-command-stdout",
    "local-command-stderr",
    "command-name",
    "command-message",
    "command-args",
    "environment_context",
    "system-reminder",
    "user-prompt-submit-hook",
    "task-notification",
    "bash-input",
    "bash-stdout",
    "bash-stderr",
    "ide_opened_file",
    "ide_selection",
    "ide_diagnostics",
    "user-memory-input",
    "turn_aborted",
];

/// `text` without the blocks a harness wrote: closed, and where it puts them, at the
/// beginning of a line or behind everything else. A tag within a sentence was typed
/// ("Why does <system-reminder> show up?"), and so was one that is never closed.
/// `tag`: the name of the block that opens with this `<…`.
fn without_blocks(text: &str, tag: impl Fn(&str) -> Option<String>) -> String {
    let mut s = text.to_string();
    let mut from = 0;
    while let Some(i) = s[from..].find('<').map(|i| i + from) {
        let begins = s[..i].rsplit('\n').next().is_none_or(|l| l.trim().is_empty());
        let end = tag(&s[i..]).and_then(|t| {
            let close = format!("</{t}>");
            let end = i + s[i..].find(&close)? + close.len();
            // (One that was only spoken of does not begin the block behind it.)
            (begins || s[end..].trim().is_empty() && !s[i + 1..end].contains(&format!("<{t}"))).then_some(end)
        });
        match end {
            Some(end) => {
                s.replace_range(i..end, "");
                // (One in front of it may stand behind everything else now.)
                from = 0;
            }
            None => from = i + 1,
        }
    }
    s
}

/// The first of `tags` that opens with this `<…`; `attributes`: also `<tag name=…>`.
fn opens(at: &str, tags: &[&str], attributes: bool) -> Option<String> {
    let is = |t: &str| at[1..].strip_prefix(t).and_then(|r| r.chars().next()).is_some_and(|c| c == '>' || attributes && c.is_whitespace());
    tags.iter().find(|t| is(t)).map(|t| t.to_string())
}

/// Strips harness envelopes (`<system-reminder>`, `<command-name>` …) from a prompt.
pub fn strip_envelopes(text: &str) -> String {
    let s = without_blocks(text, |at| opens(at, ENVELOPES, false));
    // The project's instructions in front of a prompt. (Prompts are written in tags
    // like `<instructions>` as well, and no harness is known that writes that one.)
    let behind = s.trim_start().strip_prefix("<user_instructions>").and_then(|r| r.split_once("</user_instructions>")).map(|(_, rest)| rest.trim());
    behind.filter(|rest| !rest.is_empty()).unwrap_or(s.trim()).to_string()
}

/// Up to version 0.7.2 such tags were cut out wherever they stood, one left open with
/// all that followed, and a prompt of which nothing was left was not read at all: in
/// Codex the answers around it became one. So how many messages it had read is no
/// measure where such a prompt stands. `read`: that number (`n`), if `raw` still begins
/// with them (of the last one only the role is compared).
///
/// Where in `raw` what it had read ends: behind all that was said before the file was
/// written last (`until`), or without times (Grok, Aizen) behind the last message that
/// it had `stored` in the chat. `None`: nobody can tell.
fn read_by_072(raw: &[Msg], n: usize, read: Option<usize>, until: i64, stored: &[StoredMessage]) -> Option<usize> {
    let timed = until > 0 && raw.iter().any(|m| m.at > 0);
    let known = if timed {
        Some(raw.iter().rposition(|m| m.at <= until).map_or(0, |i| i + 1))
    } else {
        // People and tools say the same again ("Done.", "(no output)"). Of the `n` messages it
        // had read the `k`th from the end stands where it stood, or a little behind that when
        // some were lost: the first one there is it. (In front of that only when the
        // conversation was cut.)
        stored.iter().rev().enumerate().find_map(|(k, c)| {
            let same = |i: &usize| !c.content.is_empty() && raw[*i].role == c.role && raw[*i].content == c.content;
            let at = n.saturating_sub(k + 1).min(raw.len());
            (at..raw.len()).find(same).or_else(|| (0..at).rfind(same)).map(|i| i + 1)
        })
    };
    let in_tags = |m: &Msg| m.role == "user" && m.content.starts_with('<');
    // (Without times nothing was joined: one lost earlier shows in `read`, and a prompt in
    // tags behind these is new.)
    let until_here = if timed { known } else { read };
    match read {
        Some(n) if !raw.iter().take(until_here.unwrap_or(0)).skip(n.saturating_sub(1)).any(in_tags) => read,
        _ => known.max(read),
    }
}

/// The first line a person typed, for a title: not harness text, not a
/// leftover tag, not a compaction summary.
/// A slash command typed in the other CLI, as it was typed: "/name args".
fn command_line(text: &str) -> Option<String> {
    // (In a sentence they are only spoken of.)
    if !text.lines().any(|l| l.trim_start().starts_with("<command-")) {
        return None;
    }
    let tag = |name: &str| text.split_once(&format!("<{name}>")).and_then(|(_, r)| r.split_once(&format!("</{name}>"))).map(|(v, _)| v.trim().to_string());
    // Both tags: a lone `<command-name>` is not a command the person ran.
    let (cmd, args) = (tag("command-name").filter(|c| !c.is_empty())?, tag("command-args")?);
    let line = format!("{cmd} {args}");
    Some(line.trim().to_string())
}

/// What a person typed in a user message of a transcript: a slash command
/// as "/name args", else the text without harness envelopes.
fn typed_text(text: &str) -> String {
    match command_line(text) {
        Some(line) => {
            // Text typed after the command's envelope belongs to it.
            let rest = strip_envelopes(text);
            if rest.is_empty() || line.contains(&rest) {
                line
            } else {
                format!("{line}\n{rest}")
            }
        }
        None => strip_envelopes(text),
    }
}

fn subject(text: &str) -> String {
    if let Some(line) = command_line(text) {
        return line.chars().take(80).collect();
    }
    let t = strip_envelopes(text);
    if t.starts_with("This session is being continued from a previous conversation") || t.starts_with("Caveat:") {
        return String::new();
    }
    let line = t.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    if line.starts_with('<') && line.ends_with('>') {
        return String::new();
    }
    line.chars().take(80).collect()
}

/// The JSON lines of a file. A line that is not UTF-8 is read lossily, a
/// half-written last line is skipped, and a lone surrogate escape (which
/// JavaScript writes and serde refuses) is replaced, so one odd line does not
/// end the transcript there.
fn read_lines(path: &Path, max_bytes: Option<u64>) -> Vec<Value> {
    let Ok(f) = fs::File::open(path) else { return Vec::new() };
    let reader: Box<dyn Read> = match max_bytes {
        Some(n) => Box::new(f.take(n)),
        None => Box::new(f),
    };
    let mut reader = BufReader::new(reader);
    let mut out = Vec::new();
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let line = String::from_utf8_lossy(&buf);
        let line = line.trim().trim_start_matches('\u{feff}');
        if line.is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(line) {
            Ok(v) => out.push(v),
            Err(_) if line.contains("\\ud") || line.contains("\\uD") => {
                if let Ok(v) = serde_json::from_str::<Value>(&lone_surrogates_replaced(line)) {
                    out.push(v);
                }
            }
            Err(_) => {}
        }
    }
    out
}

/// `\uD800`…`\uDFFF` escapes that are not a high + low pair become `\uFFFD`.
fn lone_surrogates_replaced(line: &str) -> String {
    let b = line.as_bytes();
    let hex = |i: usize| -> Option<u16> {
        (i + 6 <= b.len() && b[i] == b'\\' && b[i + 1] == b'u').then(|| u16::from_str_radix(std::str::from_utf8(&b[i + 2..i + 6]).ok()?, 16).ok()).flatten()
    };
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while i < b.len() {
        // An escaped backslash is not the start of an escape.
        if b[i] == b'\\' && i + 1 < b.len() && b[i + 1] == b'\\' {
            out.push_str("\\\\");
            i += 2;
            continue;
        }
        if let Some(u) = hex(i) {
            if (0xD800..0xDC00).contains(&u) && hex(i + 6).is_some_and(|l| (0xDC00..0xE000).contains(&l)) {
                out.push_str(&line[i..i + 12]);
                i += 12;
                continue;
            }
            if (0xD800..0xE000).contains(&u) {
                out.push_str("\\ufffd");
                i += 6;
                continue;
            }
        }
        let ch = line[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Opens another program's SQLite database for reading only, the way that
/// sees what it wrote last: through its WAL (`mode=ro`), with a busy timeout
/// and `query_only`; only when that cannot open (no `-shm` and a folder that
/// cannot be written) as `immutable`, which misses what is still in the WAL.
/// A WAL-mode database whose program is closed (no `-wal`, no `-shm`) is
/// opened `immutable` first: everything is in the main file then, and a
/// read-only connection would leave an empty `-wal` and a `-shm` in the other
/// program's folder.
pub(super) fn open_db(path: &Path) -> Option<rusqlite::Connection> {
    use rusqlite::{Connection, OpenFlags};
    if !path.is_file() {
        return None;
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_URI;
    let uri = |extra: &str| format!("file:{}?{extra}", path.to_string_lossy().replace('\\', "/").replace('%', "%25").replace('?', "%3f").replace('#', "%23"));
    let usable = |c: Connection| -> Option<Connection> {
        let _ = c.busy_timeout(std::time::Duration::from_secs(2));
        let _ = c.pragma_update(None, "query_only", 1);
        c.query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get::<_, i64>(0)).ok().map(|_| c)
    };
    let beside = |suffix: &str| {
        let mut p = path.as_os_str().to_owned();
        p.push(suffix);
        PathBuf::from(p).exists()
    };
    if wal_mode(path) && !beside("-wal") && !beside("-shm") {
        if let Some(c) = Connection::open_with_flags(uri("immutable=1"), flags).ok().and_then(usable) {
            return Some(c);
        }
    }
    Connection::open_with_flags(uri("mode=ro"), flags).ok().and_then(usable).or_else(|| Connection::open_with_flags(uri("immutable=1"), flags).ok().and_then(usable))
}

/// Whether a SQLite file's header says it is in WAL mode (bytes 18 and 19 are 2).
fn wal_mode(path: &Path) -> bool {
    let mut head = [0u8; 20];
    fs::File::open(path).and_then(|mut f| f.read_exact(&mut head)).is_ok() && head.starts_with(b"SQLite format 3\0") && head[18] == 2 && head[19] == 2
}

fn read_json(path: &Path) -> Option<Value> {
    let bytes = fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()
}

fn content_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| match p.get("type").and_then(Value::as_str) {
                Some("text" | "input_text" | "output_text") => p.get("text").and_then(Value::as_str).map(str::to_string),
                None => p.as_str().map(str::to_string),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn clip(s: &str) -> String {
    if s.chars().count() <= MAX_TOOL_CHARS {
        return s.to_string();
    }
    let head: String = s.chars().take(MAX_TOOL_CHARS).collect();
    format!("{head}\n[... truncated on import]")
}

// ---------------------------------------------------------------------------
// Claude Code: ~/.claude/projects/<dir>/<session>.jsonl

/// Lists a Claude Code transcript without parsing every line: transcripts
/// run to hundreds of megabytes, mostly tool results. Only lines that can
/// hold what is needed (the working folder, a typed prompt, a summary) are
/// parsed; answers are counted by their type.
fn claude_summary(path: &Path) -> Option<ForeignSession> {
    let Ok(f) = fs::File::open(path) else { return None };
    let mut reader = BufReader::new(f);
    let mut buf = Vec::new();
    let mut cwd = String::new();
    let mut title = String::new();
    let mut turns = 0;
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let line = String::from_utf8_lossy(&buf);
        if line.contains("\"isSidechain\":true") {
            continue;
        }
        let parse = || serde_json::from_str::<Value>(line.trim()).ok();
        if line.contains("\"type\":\"assistant\"") {
            turns += 1;
            if cwd.is_empty() && line.contains("\"cwd\":") {
                cwd = parse().and_then(|v| v.get("cwd").and_then(Value::as_str).map(str::to_string)).unwrap_or_default();
            }
        } else if line.contains("\"type\":\"user\"") && !line.contains("\"type\":\"tool_result\"") {
            let Some(v) = parse() else { continue };
            if cwd.is_empty() {
                cwd = v.get("cwd").and_then(Value::as_str).unwrap_or("").to_string();
            }
            if v.get("type").and_then(Value::as_str) != Some("user") || v.get("isMeta").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            let s = subject(&v.pointer("/message/content").map(content_text).unwrap_or_default());
            if !s.is_empty() {
                turns += 1;
                if title.is_empty() {
                    title = s;
                }
            }
        } else if title.is_empty() && line.contains("\"type\":\"summary\"") {
            if let Some(s) = parse().and_then(|v| v.get("summary").and_then(Value::as_str).map(|s| s.chars().take(80).collect::<String>())) {
                title = s;
            }
        } else if cwd.is_empty() && line.contains("\"cwd\":") {
            cwd = parse().and_then(|v| v.get("cwd").and_then(Value::as_str).map(str::to_string)).unwrap_or_default();
        }
    }
    (turns > 0).then(|| ForeignSession { source: "claude", path: path.to_path_buf(), id: path.to_string_lossy().to_string(), cwd, title, turns, modified_ms: modified_ms(path) })
}

pub fn parse_claude(lines: &[Value]) -> Vec<Msg> {
    let mut out: Vec<Msg> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    // message.id of the assistant message `out.last()` was built from.
    let mut last_assistant_id: Option<String> = None;
    let mut call_names: HashMap<String, String> = HashMap::new();
    let mut clock = Clock::default();
    for v in lines {
        clock.tick(&mut out, v);
        if v.get("isSidechain").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        if let Some(u) = v.get("uuid").and_then(Value::as_str) {
            if !seen.insert(u.to_string()) {
                continue;
            }
        }
        let content = v.pointer("/message/content").cloned().unwrap_or(Value::Null);
        match v.get("type").and_then(Value::as_str) {
            Some("user") => {
                // Harness notes, and the summary a compaction wrote (the
                // conversation it sums up is still in the file).
                if ["isMeta", "isCompactSummary", "isVisibleInTranscriptOnly"].iter().any(|k| v.get(*k).and_then(Value::as_bool) == Some(true)) {
                    continue;
                }
                last_assistant_id = None;
                if let Value::Array(parts) = &content {
                    let mut texts = Vec::new();
                    for p in parts {
                        match p.get("type").and_then(Value::as_str) {
                            Some("tool_result") => {
                                let id = p.get("tool_use_id").and_then(Value::as_str).unwrap_or("").to_string();
                                let mut body = p.get("content").map(content_text).unwrap_or_default();
                                if p.get("is_error").and_then(Value::as_bool) == Some(true) {
                                    body = format!("Error: {body}");
                                }
                                let name = call_names.get(&id).cloned();
                                out.push(Msg::tool(id, name, clip(&body)));
                            }
                            Some("text") => texts.push(p.get("text").and_then(Value::as_str).unwrap_or("").to_string()),
                            _ => {}
                        }
                    }
                    let text = typed_text(&texts.join("\n"));
                    if !text.is_empty() {
                        out.push(Msg::text("user", text));
                    }
                } else {
                    let text = typed_text(&content_text(&content));
                    if !text.is_empty() {
                        out.push(Msg::text("user", text));
                    }
                }
            }
            Some("assistant") => {
                if v.pointer("/message/role").and_then(Value::as_str) != Some("assistant") {
                    continue;
                }
                let mid = v.pointer("/message/id").and_then(Value::as_str).map(str::to_string);
                let merge = mid.is_some() && mid == last_assistant_id && out.last().is_some_and(|m| m.role == "assistant");
                if !merge {
                    out.push(Msg::text("assistant", String::new()));
                }
                last_assistant_id = mid;
                let msg = out.last_mut().unwrap();
                for p in content.as_array().into_iter().flatten() {
                    match p.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            let t = p.get("text").and_then(Value::as_str).unwrap_or("");
                            if !msg.content.is_empty() {
                                msg.content.push('\n');
                            }
                            msg.content.push_str(t);
                        }
                        Some("tool_use") => {
                            let id = p.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                            let name = p.get("name").and_then(Value::as_str).unwrap_or("tool").to_string();
                            call_names.insert(id.clone(), name.clone());
                            msg.calls.push((id, name, p.get("input").cloned().unwrap_or(json!({})).to_string()));
                        }
                        _ => {}
                    }
                }
                if let Value::String(s) = &content {
                    msg.content.push_str(s);
                }
            }
            _ => {}
        }
    }
    clock.done(&mut out);
    out
}

/// Which records of a Claude Code transcript were taken back. Who winds a
/// conversation back and asks something else leaves the old prompts and answers in
/// the file: the new ones follow the same record as they do (`parentUuid`), and the
/// branch with the newest message is the conversation. Only what plainly left that
/// branch counts. The parts of one answer and the results of its calls follow a
/// record side by side; what a compaction summed up was said, although the branch
/// may go on without it; and of a record with an unknown parent nobody knows.
fn taken_back(lines: &[Value]) -> HashSet<usize> {
    /// In front of the first prompt: a conversation can be wound back to there, too.
    const BEGINNING: usize = usize::MAX;
    fn word<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
        v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
    }
    fn answer(v: &Value) -> Option<&str> {
        v.pointer("/message/id").and_then(Value::as_str)
    }
    /// The calls a record makes, or has the results of.
    fn calls<'a>(v: &'a Value, kind: &str, id: &str) -> Vec<&'a str> {
        let parts = v.pointer("/message/content").and_then(Value::as_array);
        parts.into_iter().flatten().filter(|p| word(p, "type") == Some(kind)).filter_map(|p| word(p, id)).collect()
    }
    let says = |v: &Value, key: &str| v.get(key).and_then(Value::as_bool) == Some(true);
    let message = |v: &Value| matches!(word(v, "type"), Some("user" | "assistant")) && word(v, "uuid").is_some() && !["isSidechain", "isMeta", "isCompactSummary"].iter().any(|k| says(v, k));
    // (Of several with the same id the first counts, as in `parse_claude`.)
    let by_id: HashMap<&str, usize> = lines.iter().enumerate().rev().filter_map(|(i, v)| Some((word(v, "uuid")?, i))).collect();
    let up = |i: usize| -> Option<usize> {
        let v = lines.get(i)?;
        match word(v, "parentUuid").or_else(|| word(v, "logicalParentUuid")) {
            Some(id) => by_id.get(id).copied(),
            // (A compaction that does not say what it follows begins nothing.)
            None => (v.get("parentUuid").is_some_and(Value::is_null) && !says(v, "isCompactSummary") && word(v, "subtype") != Some("compact_boundary")).then_some(BEGINNING),
        }
    };

    let mut branch: HashSet<usize> = HashSet::new();
    // The records a compaction goes on from, and where in the file it stands.
    let mut summed: HashMap<usize, usize> = HashMap::new();
    let mut at = lines.iter().rev().filter(|v| message(v)).find_map(|v| by_id.get(word(v, "uuid")?).copied());
    while let Some(i) = at.filter(|i| branch.insert(*i)) {
        at = up(i);
        if let Some(n) = at.filter(|n| *n != BEGINNING && word(&lines[i], "parentUuid").is_none()) {
            summed.insert(n, i);
        }
    }

    // Where the records that lead to one leave the branch; `None`: they were never on it.
    let mut known: HashMap<usize, Option<usize>> = HashMap::new();
    let mut left_at = |i: usize| -> Option<usize> {
        let (mut path, mut at) = (Vec::new(), Some(i));
        let found = loop {
            let Some(n) = at else { break None };
            if branch.contains(&n) {
                break Some(n);
            }
            if let Some(k) = known.get(&n).copied() {
                break k;
            }
            // (Those that follow each other in a circle lead nowhere.)
            known.insert(n, None);
            path.push(n);
            at = up(n);
        };
        known.extend(path.into_iter().map(|n| (n, found)));
        found
    };
    let answers: HashSet<&str> = branch.iter().filter_map(|i| answer(lines.get(*i)?)).collect();
    let mut made: HashSet<&str> = HashSet::new();
    let mut gone = HashSet::new();
    for (i, v) in lines.iter().enumerate() {
        let stays = !message(v)
            || branch.contains(&i)
            || left_at(i).is_none_or(|n| summed.get(&n).is_some_and(|compacted| i < *compacted))
            || answer(v).is_some_and(|id| answers.contains(id))
            || calls(v, "tool_result", "tool_use_id").iter().any(|id| made.contains(id));
        if stays {
            made.extend(calls(v, "tool_use", "id"));
        } else {
            gone.insert(i);
        }
    }
    gone
}

/// A Claude Code transcript as the conversation it is now.
fn claude_messages(path: &Path) -> Vec<Msg> {
    let mut lines = read_lines(path, None);
    let gone = taken_back(&lines);
    let mut at = 0..;
    lines.retain(|_| at.next().is_some_and(|i| !gone.contains(&i)));
    parse_claude(&lines)
}

/// Makes an imported history valid for providers: duplicate call ids are
/// renamed, results without a call before them are dropped, and calls left
/// without a result get a placeholder right after their own results.
pub fn repair(msgs: Vec<Msg>) -> Vec<Msg> {
    repair_with(msgs, HashSet::new(), true)
}

/// [`repair`] for a part that goes after messages already stored: call ids in
/// `used` are taken, and it may begin with an answer or a result.
fn repair_with(msgs: Vec<Msg>, mut used: HashSet<String>, lead_with_user: bool) -> Vec<Msg> {
    let mut out: Vec<Msg> = Vec::new();
    let mut n = 0usize;
    // (original id, id used here, tool name) of the calls waiting for a result.
    let mut open: Vec<(String, String, String)> = Vec::new();
    let close = |out: &mut Vec<Msg>, open: &mut Vec<(String, String, String)>| {
        for (_, id, name) in open.drain(..) {
            out.push(Msg::tool(id, Some(name), NO_RESULT.into()));
        }
    };
    for mut m in msgs {
        if m.role == "tool" {
            let orig = m.call_id.clone().unwrap_or_default();
            if let Some(pos) = open.iter().position(|(o, _, _)| *o == orig) {
                let (_, id, name) = open.remove(pos);
                m.call_id = Some(id);
                m.name = m.name.or(Some(name));
                out.push(m);
            }
            continue;
        }
        close(&mut out, &mut open);
        if m.role == "assistant" {
            for call in &mut m.calls {
                let orig = call.0.clone();
                if call.0.is_empty() || used.contains(&call.0) {
                    loop {
                        n += 1;
                        let candidate = format!("imported_call_{n}");
                        if !used.contains(&candidate) {
                            call.0 = candidate;
                            break;
                        }
                    }
                }
                used.insert(call.0.clone());
                open.push((orig, call.0.clone(), call.1.clone()));
            }
            if m.content.trim().is_empty() && m.calls.is_empty() {
                continue;
            }
        }
        out.push(m);
    }
    close(&mut out, &mut open);
    // Providers want the history to start with a user message.
    while lead_with_user && out.first().is_some_and(|m| m.role != "user") {
        out.remove(0);
    }
    out
}

// ---------------------------------------------------------------------------
// MiniMax Agent: ~/.minimax/v2/sessions/<y>/<m>/<d>/<time>-session_<id>/messages.jsonl

/// What MiniMax's own database says about a session.
#[derive(Debug, Clone, Default)]
struct MiniMaxRow {
    cwd: String,
    title: String,
    /// "conversation", "task" (a helper's), "cron" …
    kind: String,
    hidden: bool,
}

/// MiniMax's sessions table (`v2/sqlite/runtime-state.sqlite`), read only.
fn minimax_rows(dir: &Path) -> HashMap<String, MiniMaxRow> {
    let db = dir.join("v2").join("sqlite").join("runtime-state.sqlite");
    let read = |conn: rusqlite::Connection| -> rusqlite::Result<HashMap<String, MiniMaxRow>> {
        let mut out = HashMap::new();
        let mut stmt = conn.prepare("SELECT session_id, record_json FROM local_runtime_sessions")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for (id, record) in rows.flatten() {
            let v: Value = serde_json::from_str(&record).unwrap_or_default();
            let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
            out.insert(id, MiniMaxRow { cwd: s("workspaceDir"), title: s("title"), kind: s("sessionKind"), hidden: s("visibility") == "hidden" });
        }
        // Newer versions keep these in columns of their own.
        if let Ok(mut stmt) = conn.prepare("SELECT session_id, coalesce(workspace_dir,''), coalesce(title,''), coalesce(session_kind,''), coalesce(visibility,'') FROM local_runtime_sessions") {
            if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?))) {
                for (id, cwd, title, kind, vis) in rows.flatten() {
                    let row = out.entry(id).or_default();
                    if !cwd.is_empty() {
                        row.cwd = cwd;
                    }
                    if !title.is_empty() {
                        row.title = title;
                    }
                    if !kind.is_empty() {
                        row.kind = kind;
                    }
                    if !vis.is_empty() {
                        row.hidden = vis == "hidden";
                    }
                }
            }
        }
        Ok(out)
    };
    open_db(&db).and_then(|conn| read(conn).ok()).unwrap_or_default()
}

/// The session id of a MiniMax session folder: its `manifest.json`, else the
/// base64 in the folder's name.
fn minimax_id(messages: &Path) -> String {
    let dir = messages.parent().unwrap_or(Path::new(""));
    if let Some(id) = read_json(&dir.join("manifest.json")).and_then(|m| m.get("sessionId").and_then(Value::as_str).map(str::to_string)) {
        return id;
    }
    use base64::Engine;
    let name = dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let encoded = name.rsplit_once("session_").map(|(_, e)| e).unwrap_or("");
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(encoded.trim_end_matches('='))
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(encoded.trim_end_matches('=')))
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .unwrap_or_else(|| messages.to_string_lossy().to_string())
}

/// Turns worth counting: what was typed, and answers with words.
fn count_turns(msgs: &[Msg]) -> usize {
    msgs.iter().filter(|m| m.role == "user" || (m.role == "assistant" && !m.content.trim().is_empty())).count()
}

fn first_subject(msgs: &[Msg]) -> String {
    msgs.iter().filter(|m| m.role == "user").map(|m| subject(&m.content)).find(|s| !s.is_empty()).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Finding conversations

/// A conversation as listed, before its transcript is read.
pub(super) struct Candidate {
    pub source: &'static str,
    /// The transcript file, or the database that holds the conversation.
    pub path: PathBuf,
    /// The session id within a database; empty for one file per conversation
    /// (the path is its id then).
    pub id: String,
    /// When it last changed (ms since 1970).
    pub modified_ms: i64,
    /// What a listing already knows (a database row, an index file): with all
    /// three the transcript is not read to list it.
    pub cwd: Option<String>,
    pub title: Option<String>,
    pub turns: Option<usize>,
}

impl Candidate {
    /// A transcript file of its own.
    pub(super) fn file(source: &'static str, path: PathBuf) -> Self {
        Self { source, modified_ms: modified_ms(&path), path, id: String::new(), cwd: None, title: None, turns: None }
    }
}

fn files_in(dir: &Path, ext: &str) -> Vec<PathBuf> {
    fs::read_dir(dir).map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.is_file() && p.extension().and_then(|x| x.to_str()) == Some(ext)).collect()).unwrap_or_default()
}

fn subdirs(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir).map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect()).unwrap_or_default()
}

/// Every transcript of `source` (all sources with `None`), newest first. Only
/// folders are listed here; nothing is read.
fn candidates(base: &Path, source: Option<&str>) -> Vec<Candidate> {
    let want = |s: &str| source.is_none_or(|x| x == s);
    let mut paths: Vec<(&'static str, PathBuf)> = Vec::new();
    if want("claude") {
        for d in subdirs(&claude_dir(base).join("projects")) {
            paths.extend(files_in(&d, "jsonl").into_iter().map(|p| ("claude", p)));
        }
    }
    if want("codex") {
        let codex = codex_dir(base);
        for root in [codex.join("sessions"), codex.join("archived_sessions")] {
            for e in walkdir::WalkDir::new(root).max_depth(4).into_iter().flatten() {
                let name = e.file_name().to_string_lossy();
                // The TypeScript CLI's one-document `.json` rollouts lie in `sessions` itself.
                let old_document = e.depth() == 1 && name.ends_with(".json");
                if e.file_type().is_file() && name.starts_with("rollout-") && (name.ends_with(".jsonl") || old_document) {
                    paths.push(("codex", e.path().to_path_buf()));
                }
            }
        }
    }
    if want("minimax") {
        for e in walkdir::WalkDir::new(minimax_dir(base).join("v2").join("sessions")).min_depth(5).max_depth(5).into_iter().flatten() {
            if e.file_type().is_file() && e.file_name() == "messages.jsonl" {
                paths.push(("minimax", e.path().to_path_buf()));
            }
        }
    }
    if want("aizen") {
        paths.extend(files_in(&base.join(".aizen").join("sessions"), "json").into_iter().map(|p| ("aizen", p)));
    }
    if want("pi") {
        let mut seen = HashSet::new();
        for (root, nested) in pi_session_roots(base) {
            let dirs = if nested { subdirs(&root) } else { vec![root] };
            for d in dirs {
                for p in files_in(&d, "jsonl") {
                    if seen.insert(p.clone()) {
                        paths.push(("pi", p));
                    }
                }
            }
        }
    }
    let mut out: Vec<Candidate> = paths.into_iter().map(|(source, path)| Candidate::file(source, path)).collect();
    if want("qoder") {
        out.extend(qoder::list(base));
    }
    if want("opencode") {
        out.extend(opencode::list(base, "opencode"));
    }
    if want("kilo") {
        out.extend(opencode::list(base, "kilo"));
    }
    if want("grok") {
        out.extend(grok::list(base));
    }
    if want("workbuddy") {
        out.extend(workbuddy::list(base, "workbuddy"));
    }
    if want("codebuddy") {
        out.extend(workbuddy::list(base, "codebuddy"));
    }
    if want("qwen") {
        out.extend(qwen::list(base));
    }
    if want("gemini") {
        out.extend(qwen::list_gemini(base));
    }
    if want("antigravity") {
        out.extend(antigravity::list(base));
    }
    leave_out_own(&mut out, &index_read());
    out.sort_by(|a, b| b.modified_ms.cmp(&a.modified_ms).then_with(|| b.path.cmp(&a.path)));
    out
}

/// Summaries already read, by source, path and id, with the stamp they were
/// read at: listing again (the Settings page, `/import`, the sync pass)
/// reads only what changed.
static SUMMARIES: Mutex<Option<HashMap<String, ((i64, u64), Option<ForeignSession>)>>> = Mutex::new(None);

/// Reads candidates into sessions; what several of them share is read once.
#[derive(Default)]
struct Reader {
    minimax: Option<HashMap<String, MiniMaxRow>>,
}

/// A conversation whose listing told everything (a database row, an index
/// file): nothing to read, and no stamp to take (a query each, every minute
/// for a followed source).
fn listed(c: &Candidate) -> Option<Option<ForeignSession>> {
    if matches!(c.source, "claude" | "codex" | "minimax" | "aizen" | "pi" | "workbuddy" | "codebuddy") {
        return None;
    }
    let (Some(cwd), Some(title), Some(turns)) = (&c.cwd, &c.title, c.turns) else { return None };
    let id = if c.id.is_empty() { c.path.to_string_lossy().to_string() } else { c.id.clone() };
    Some((turns > 0).then(|| ForeignSession { source: c.source, path: c.path.clone(), id, cwd: cwd.clone(), title: title.clone(), turns, modified_ms: c.modified_ms }))
}

impl Reader {
    fn summary(&mut self, base: &Path, c: &Candidate) -> Option<ForeignSession> {
        if let Some(s) = listed(c) {
            return s;
        }
        let key = format!("{}|{}|{}", c.source, c.path.to_string_lossy(), c.id);
        let at = stamp_of(c.source, &c.path, &c.id);
        if let Some((seen, s)) = SUMMARIES.lock().unwrap_or_else(|p| p.into_inner()).as_ref().and_then(|m| m.get(&key)) {
            if *seen == at {
                return s.clone().map(|mut s| {
                    s.modified_ms = c.modified_ms;
                    s
                });
            }
        }
        let s = self.read_summary(base, c);
        SUMMARIES.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert_with(HashMap::new).insert(key, (at, s.clone()));
        s
    }

    fn read_summary(&mut self, base: &Path, c: &Candidate) -> Option<ForeignSession> {
        let path = c.path.clone();
        let session = |id: String, cwd: String, title: String, turns: usize| ForeignSession { source: c.source, path: path.clone(), id, cwd, title, turns, modified_ms: c.modified_ms };
        match c.source {
            "claude" => claude_summary(&c.path),
            "codex" => codex::summary(&c.path),
            "minimax" => {
                let id = minimax_id(&c.path);
                let rows = self.minimax.get_or_insert_with(|| minimax_rows(&minimax_dir(base)));
                let row = rows.get(&id).cloned().unwrap_or_default();
                // A helper's or a scheduled job's session is not a chat.
                if row.hidden || matches!(row.kind.as_str(), "task" | "peek" | "cron") {
                    return None;
                }
                let msgs = pi::parse_minimax(&read_lines(&c.path, None));
                let turns = count_turns(&msgs);
                let title = if row.title.trim().is_empty() { first_subject(&msgs) } else { row.title.chars().take(80).collect() };
                (turns > 0).then(|| session(id, row.cwd, title, turns))
            }
            "aizen" => {
                let doc = read_json(&c.path)?;
                let msgs = aizen::parse(&doc);
                let turns = count_turns(&msgs);
                (turns > 0).then(|| session(c.path.to_string_lossy().to_string(), aizen::cwd(&doc), first_subject(&msgs), turns))
            }
            "pi" => {
                let lines = read_lines(&c.path, None);
                let header = lines.first().filter(|h| h.get("type").and_then(Value::as_str) == Some("session"))?;
                let id = header.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
                let msgs = pi::parse_pi(&lines);
                let turns = count_turns(&msgs);
                let name = pi::session_name(&lines);
                let title = if name.is_empty() { first_subject(&msgs) } else { name };
                (turns > 0).then(|| session(id, pi::session_cwd(&lines), title, turns))
            }
            // The title a transcript gave itself is known only once it is read.
            "workbuddy" | "codebuddy" => workbuddy::summary(c),
            // Sources that list from a database or an index: what the listing
            // knows is used, the rest is read from the transcript.
            _ => {
                if let Some(s) = listed(c) {
                    return s;
                }
                let id = if c.id.is_empty() { c.path.to_string_lossy().to_string() } else { c.id.clone() };
                let msgs = raw_messages(c.source, &c.path, &c.id);
                let turns = c.turns.unwrap_or_else(|| count_turns(&msgs));
                let title = c.title.clone().filter(|t| !t.trim().is_empty()).unwrap_or_else(|| first_subject(&msgs));
                (turns > 0).then(|| session(id, c.cwd.clone().unwrap_or_default(), title, turns))
            }
        }
    }
}

/// Conversations of every source, newest first. With `project`, only those
/// recorded in that folder or below it.
pub fn list(project: Option<&str>, limit: usize) -> Vec<ForeignSession> {
    list_from(project, None, limit)
}

/// Conversations of one source (all with `None`), newest first. With
/// `project`, only those recorded in that folder or below it.
pub fn list_from(project: Option<&str>, source: Option<&str>, limit: usize) -> Vec<ForeignSession> {
    let base = home();
    let mut reader = Reader::default();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for c in candidates(&base, source) {
        if out.len() >= limit {
            break;
        }
        let Some(s) = reader.summary(&base, &c) else { continue };
        if project.is_some_and(|proj| !belongs(&s.cwd, proj)) {
            continue;
        }
        // pi copies a session it imports: the newest copy counts.
        if seen.insert(s.key()) {
            out.push(s);
        }
    }
    out
}

/// The sources that have transcripts here, with how many files each has
/// (counted, not read).
pub fn counts() -> Vec<(&'static str, usize)> {
    let all = candidates(&home(), None);
    SOURCES.iter().map(|(id, _)| (*id, all.iter().filter(|c| c.source == *id).count())).filter(|(_, n)| *n > 0).collect()
}

/// The messages of a conversation as they are written, before [`repair`].
/// `id` is the session id within a database (ignored for one file per
/// conversation).
fn raw_messages(source: &str, path: &Path, id: &str) -> Vec<Msg> {
    match source {
        "claude" => claude_messages(path),
        "codex" => codex::messages(path),
        "minimax" => pi::parse_minimax(&read_lines(path, None)),
        "pi" => pi::parse_pi(&read_lines(path, None)),
        "aizen" => read_json(path).map(|d| aizen::parse(&d)).unwrap_or_default(),
        "qoder" => qoder::messages(path, id),
        "opencode" | "kilo" => opencode::messages(path, id),
        "grok" => grok::messages(path, id),
        "workbuddy" | "codebuddy" => workbuddy::messages(path, id),
        "qwen" => qwen::messages(path, id),
        "gemini" => qwen::messages_gemini(path, id),
        "antigravity" => antigravity::messages(path, id),
        _ => Vec::new(),
    }
}

/// What changes when a conversation changes: (modified, size) of its file,
/// or what its database says about that one session.
fn stamp_of(source: &str, path: &Path, id: &str) -> (i64, u64) {
    match source {
        "qoder" => qoder::stamp(path, id),
        "opencode" | "kilo" => opencode::stamp(path, id),
        "antigravity" => antigravity::stamp(path, id),
        _ => stamp(path),
    }
}

/// The session id to hand to [`raw_messages`]: a database's own, else none.
fn db_id(s: &ForeignSession) -> &str {
    if s.id == s.path.to_string_lossy() {
        ""
    } else {
        &s.id
    }
}

/// The messages of a conversation, repaired.
pub fn messages(s: &ForeignSession) -> Vec<Msg> {
    repair(raw_messages(s.source, &s.path, db_id(s)))
}

// ---------------------------------------------------------------------------
// Which chat each conversation became: <data>/imports.json

static INDEX_LOCK: Mutex<()> = Mutex::new(());

fn index_path() -> PathBuf {
    crate::config::data_dir().join("imports.json")
}

fn index_read() -> serde_json::Map<String, Value> {
    read_json(&index_path()).and_then(|v| v.as_object().cloned()).unwrap_or_default()
}

fn index_update(f: impl FnOnce(&mut serde_json::Map<String, Value>)) {
    let _guard = INDEX_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let path = index_path();
    // A file that is there but cannot be read just now (a scanner holds it)
    // is never written over with only this change: every chat it knew would
    // be imported again. One that is not JSON is kept aside.
    let mut tries = 0;
    let mut map = loop {
        match fs::read(&path) {
            Ok(bytes) => match serde_json::from_str::<Value>(String::from_utf8_lossy(&bytes).trim_start_matches('\u{feff}')) {
                Ok(Value::Object(m)) => break m,
                _ => {
                    let _ = fs::rename(&path, path.with_extension(format!("broken-{}.json", chrono::Utc::now().timestamp_millis())));
                    break serde_json::Map::new();
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break serde_json::Map::new(),
            Err(_) if tries < 3 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(_) => return,
        }
    };
    f(&mut map);
    let tmp = path.with_extension("json.tmp");
    if fs::write(&tmp, serde_json::to_string_pretty(&Value::Object(map)).unwrap_or_default()).is_ok() {
        for attempt in 0..4 {
            if fs::rename(&tmp, &path).is_ok() {
                break;
            }
            if attempt < 3 {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }
}

/// The chat a conversation was imported as (it may have been deleted since).
pub fn imported_chat(s: &ForeignSession) -> Option<String> {
    index_read().get("chats").and_then(|c| c.get(s.key())).and_then(Value::as_str).map(str::to_string)
}

/// The sessions `coding_agent` had a CLI work in: copies of what the user sees in the
/// chat that ordered the work, not conversations of his. (Codex says so in its files
/// itself, see [`codex`].)
fn own_sessions(index: &serde_json::Map<String, Value>) -> HashSet<&str> {
    index.get("own").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect()
}

/// PUNI has this CLI work in `session`, by the name the CLI has for it.
pub(crate) fn remember_own(agent: &str, session: &str) {
    let Some(source) = source_id(agent).filter(|s| *s != "codex" && !session.is_empty()) else { return };
    let key = format!("{source}:{session}");
    // (One that goes on is known already.)
    if own_sessions(&index_read()).contains(key.as_str()) {
        return;
    }
    index_update(|m| {
        if let Some(own) = m.entry("own").or_insert_with(|| json!([])).as_array_mut() {
            own.push(json!(key));
        }
    });
}

fn leave_out_own(found: &mut Vec<Candidate>, index: &serde_json::Map<String, Value>) {
    let own = own_sessions(index);
    if own.is_empty() {
        return;
    }
    found.retain(|c| {
        // (A file of its own is named after the session.)
        let name = if c.id.is_empty() { c.path.file_stem().unwrap_or_default().to_string_lossy() } else { c.id.as_str().into() };
        !own.contains(format!("{}:{name}", c.source).as_str())
    });
}

fn remember_import(key: &str, chat_id: &str) {
    index_update(|m| {
        let chats = m.entry("chats").or_insert_with(|| json!({}));
        if let Some(o) = chats.as_object_mut() {
            o.insert(key.to_string(), json!(chat_id));
        }
    });
}

// ---------------------------------------------------------------------------
// Importing and keeping in sync

/// One import of a conversation, or one sync of a chat, at a time: two at
/// once (opening the chat, the minute pass, `/import sync`, a click in
/// Settings) read the same counts and would both add what is new, or make
/// two chats of one conversation.
static ONE_AT_A_TIME: Mutex<Option<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = Mutex::new(None);

async fn one_at_a_time(what: String) -> tokio::sync::OwnedMutexGuard<()> {
    let lock = ONE_AT_A_TIME.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert_with(HashMap::new).entry(what).or_default().clone();
    lock.lock_owned().await
}

/// A SHA-256 over length-prefixed strings, shortened: what tells that a chat
/// or a transcript is still what it was.
struct Fingerprint(ring::digest::Context);

impl Fingerprint {
    fn new() -> Self {
        Self(ring::digest::Context::new(&ring::digest::SHA256))
    }
    fn put(&mut self, s: &str) {
        self.0.update(&(s.len() as u64).to_le_bytes());
        self.0.update(s.as_bytes());
    }
    fn done(self) -> String {
        self.0.finish().as_ref()[..16].iter().map(|b| format!("{b:02x}")).collect()
    }
}

/// The fingerprint of a chat's messages (role and text), as stored.
fn chat_fingerprint<'a>(msgs: impl Iterator<Item = (&'a str, &'a str)>) -> String {
    let mut fp = Fingerprint::new();
    for (role, content) in msgs {
        fp.put(role);
        fp.put(content);
    }
    fp.done()
}

/// The fingerprint of a transcript as read: every message but the last in
/// full, the last by its role only (an answer still being written grows).
fn raw_fingerprint(raw: &[Msg]) -> String {
    let mut fp = Fingerprint::new();
    if let Some((last, before)) = raw.split_last() {
        for m in before {
            fp.put(&m.role);
            fp.put(&m.content);
            fp.put(m.call_id.as_deref().unwrap_or(""));
            fp.put(&m.calls.len().to_string());
            for (id, name, args) in &m.calls {
                fp.put(id);
                fp.put(name);
                fp.put(args);
            }
        }
        fp.put(&last.role);
    }
    fp.done()
}

/// When the last of a transcript's messages was said (0 or less: it has no times).
fn newest(raw: &[Msg]) -> i64 {
    raw.iter().map(|m| m.at).max().unwrap_or(0)
}

/// The turns of a transcript: where each begins, and its mark. The first half of a mark
/// ([`question`]) stands for what was asked, the second for all that was said.
fn turns(raw: &[Msg]) -> Vec<(usize, String)> {
    let begins: Vec<usize> = (0..raw.len()).filter(|i| raw[*i].role == "user").collect();
    let mark = |part: &[Msg]| chat_fingerprint(part.iter().map(|m| (m.role.as_str(), m.content.as_str())))[..8].to_string();
    begins.iter().enumerate().map(|(k, &i)| (i, mark(&raw[i..=i]) + &mark(&raw[i..begins.get(k + 1).copied().unwrap_or(raw.len())]))).collect()
}

fn question(mark: &str) -> &str {
    mark.get(..8).unwrap_or(mark)
}

/// Where what is new begins in a transcript that does not begin any more with what was
/// read of it (`had`: the marks of its turns then), always with a question: it was wound
/// back and went on from there, or its beginning was summed up. `now`: its turns.
/// `until`: nothing read then was said later; without it the last turn both have tells.
/// `None`: they have none.
fn behind_the_known(raw: &[Msg], now: &[(usize, String)], had: &[&str], until: Option<i64>) -> Option<usize> {
    let mut at = match until {
        Some(until) => {
            let l = raw.iter().rposition(|m| m.at <= until).map_or(0, |i| i + 1);
            // The rest of the answer that was read last.
            if l > 0 && raw[l - 1].at == until && raw.get(l).is_some_and(|m| m.role != "user") {
                return Some(l);
            }
            now.partition_point(|(i, _)| *i < l)
        }
        // By the questions: of an old answer a tool's result may be cleared later.
        None => match now.iter().zip(had).take_while(|((_, n), h)| question(n) == question(h)).count() {
            0 => 1 + now.iter().rposition(|(_, n)| had.contains(&n.as_str()))?,
            same => same,
        },
    };
    while now.get(at).is_some_and(|(_, n)| had.contains(&n.as_str())) {
        at += 1;
    }
    Some(now.get(at).map_or(raw.len(), |(i, _)| *i))
}

/// How long a question that is being answered over there waits for the end of its answer.
/// (Stopped there, it never has one.)
const ANSWERED_WITHIN: i64 = 600_000;

/// What [`import`] did.
#[derive(Debug, Clone, PartialEq)]
pub struct Imported {
    pub chat_id: String,
    /// It had been imported before: that chat was brought up to date.
    pub existed: bool,
    /// Messages added to the chat.
    pub added: usize,
}

/// Imports a transcript as a new local chat. One imported before is brought up
/// to date instead, unless its chat was deleted or started over with `/new`:
/// whoever asks for it by hand gets it anew (the minute pass goes by the index,
/// which still knows it, and leaves it alone).
pub async fn import(state: &AppState, s: &ForeignSession) -> Result<Imported, String> {
    let _one = one_at_a_time(format!("conversation:{}", s.key())).await;
    if let Some(chat_id) = imported_chat(s) {
        let key = crate::events::local_session_key(&chat_id);
        if is_imported(state, &key) {
            let added = sync_chat(state, &key).await?;
            return Ok(Imported { chat_id, existed: true, added });
        }
    }
    let (source, path, id) = (s.source, s.path.clone(), db_id(s).to_string());
    // The stamp before the transcript, off the async workers (a database's is
    // a query): what is written while it is read comes in with the next sync.
    let ((mtime, size), raw) = tokio::task::spawn_blocking(move || (stamp_of(source, &path, &id), raw_messages(source, &path, &id))).await.unwrap_or_default();
    let msgs = repair(raw.clone());
    if msgs.is_empty() {
        return Err("The conversation has no messages to import.".into());
    }
    let cfg = state.config.read().await.clone();
    let cwd = if !s.cwd.is_empty() && Path::new(&s.cwd).is_dir() { s.cwd.clone() } else { cfg.agents.defaults.workspace.clone() };
    let scope = WorkspaceScope::new(&cwd, cfg.tools.restrict_to_workspace);
    let chat_id = uuid::Uuid::new_v4().to_string();
    let key = crate::events::local_session_key(&chat_id);
    let title = format!("{}: {}", s.source_label(), if s.title.is_empty() { "imported chat" } else { &s.title });
    let from = json!({
        "source": s.source, "path": s.path.to_string_lossy(), "id": s.id, "db_id": db_id(s),
        "raw": raw.len(), "raw_fp": raw_fingerprint(&raw), "raw_at": newest(&raw), "turns": turns(&raw).into_iter().map(|(_, mark)| mark).collect::<Vec<_>>(),
        "stored": msgs.len(), "fp": chat_fingerprint(msgs.iter().map(|m| (m.role.as_str(), m.content.as_str()))),
        "mtime": mtime, "size": size,
    });
    {
        let db = state.db.lock().unwrap();
        db.atomically(|| {
            db.ensure_session(&key, Some(&scope), None).map_err(|e| e.to_string())?;
            let last = write_messages(&db, &key, &msgs, 0, mtime)?;
            db.set_title_and_preview(&key, Some(&title), Some(&preview_of(&msgs)), last).map_err(|e| e.to_string())?;
            db.update_metadata(&key, |meta| {
                meta.insert("imported_from".into(), from.clone());
            })
            .map_err(|e| e.to_string())
        })?;
    }
    remember_import(&s.key(), &chat_id);
    state.broadcast_all(&json!({ "event": "sessions_changed" })).await;
    Ok(Imported { chat_id, existed: false, added: msgs.len() })
}

fn preview_of(msgs: &[Msg]) -> String {
    msgs.iter().rev().find(|m| m.role == "assistant" && !m.content.trim().is_empty()).map(|m| m.content.chars().take(120).collect()).unwrap_or_default()
}

/// Brings an imported chat up to date with the transcript it came from and
/// returns how many messages it gained. A chat nobody wrote in here since is
/// rebuilt from its source (the other CLI may have rewound or compacted it);
/// one that went on here gets what came after what was read last, at its
/// end, and keeps doing so (it is never rebuilt over again), also when the
/// conversation was wound back there meanwhile: whole turns, and a line in the
/// chat says so. A chat whose turn is running is left for later; a source that is
/// gone or reads empty leaves the chat as it is.
pub async fn sync_chat(state: &AppState, key: &str) -> Result<usize, String> {
    let _one = one_at_a_time(format!("chat:{key}")).await;
    let from = state.db.lock().unwrap().get_metadata(key).get("imported_from").cloned().ok_or_else(|| "This chat was not imported from another CLI.".to_string())?;
    let source = from.get("source").and_then(Value::as_str).and_then(source_id).ok_or_else(|| "Unknown source.".to_string())?;
    let mut path = PathBuf::from(from.get("path").and_then(Value::as_str).unwrap_or(""));
    let db_id = from.get("db_id").and_then(Value::as_str).unwrap_or("").to_string();
    // Off the async workers: a database's stamp is a query that may wait for its lock.
    let (p, id) = (path.clone(), db_id.clone());
    let (mut exists, (mut mtime, mut size)) = tokio::task::spawn_blocking(move || (p.is_file(), stamp_of(source, &p, &id))).await.map_err(|e| e.to_string())?;
    if !exists {
        // A conversation its CLI moved (Codex archives a rollout into
        // `archived_sessions/`) is found again by its own id.
        let want = from.get("id").and_then(Value::as_str).unwrap_or("").to_string();
        if !want.is_empty() && want != path.to_string_lossy() {
            let id = db_id.clone();
            let found = tokio::task::spawn_blocking(move || {
                let s = list_from(None, Some(source), usize::MAX).into_iter().find(|s| s.id == want)?;
                let at = stamp_of(source, &s.path, &id);
                Some((s.path, at))
            })
            .await
            .ok()
            .flatten();
            if let Some((moved, at)) = found {
                let shown = moved.to_string_lossy().to_string();
                let _ = state.db.lock().unwrap().update_metadata(key, |meta| {
                    if let Some(f) = meta.get_mut("imported_from").and_then(Value::as_object_mut) {
                        f.insert("path".into(), json!(shown));
                    }
                });
                (path, exists, (mtime, size)) = (moved, true, at);
            }
        }
        if !exists {
            return Err(format!("The original conversation is gone ({}).", path.display()));
        }
    }
    let num = |k: &str| from.get(k).and_then(Value::as_i64).unwrap_or(-1);
    // Nothing read so far was said after this. Up to version 0.7.2 only the time the
    // file was written last was kept: about the same, but what was written while it
    // was being read is newer.
    let read_until = from.get("raw_at").and_then(Value::as_i64);
    let until = read_until.unwrap_or_else(|| num("mtime"));
    // (0, 0) is a stamp that could not be read: the conversation is read to tell.
    let unchanged = (mtime, size) != (0, 0) && num("mtime") == mtime && num("size") == size as i64;
    // (0.7.2 left out some prompts: what it has imported is read once more. And so is
    // one with a question that waited long enough for its answer.)
    let quiet = chrono::Utc::now().timestamp_millis() - mtime >= ANSWERED_WITHIN;
    let waits = from.get("waits").and_then(Value::as_bool) == Some(true);
    if unchanged && read_until.is_some() && !(waits && quiet) {
        return Ok(0);
    }
    let chat_id = crate::events::chat_id_from_key(key).to_string();
    if crate::sessions::is_running(state, &chat_id).await {
        return Ok(0);
    }
    // Whether a message has the time it was said at for good. (In Qoder's database a
    // whole answer is one row, with the time it was written last: it grows.)
    let keeps_times = source != "qoder" || db_id.is_empty();
    let p = path.clone();
    let raw = tokio::task::spawn_blocking(move || raw_messages(source, &p, &db_id)).await.unwrap_or_default();
    // Nothing read (a database locked or being rewritten): tried again later.
    // Recorded as 0 messages, the next good read would add the whole
    // conversation again to a chat that went on here.
    if raw.is_empty() {
        return Ok(0);
    }
    let mut msgs = repair(raw.clone());
    let count = |k: &str| from.get(k).and_then(Value::as_u64).map(|n| n as usize);
    let (added, changed) = {
        let db = state.db.lock().unwrap();
        // Asked again where no turn can start: one that began while the
        // transcript was read must not find its chat rebuilt under it, and one
        // that begins now waits for this lock and reads the result. (And the
        // chat may be gone, or have started over with `/new`.)
        if state.active_turns.try_read().map_or(true, |t| t.contains_key(&chat_id)) || db.get_metadata(key).get("imported_from").is_none() {
            return Ok(0);
        }
        let current = db.get_messages(key).map_err(|e| e.to_string())?;
        // Untouched: exactly what the import (or the last rebuild) wrote. As
        // many messages is not enough: a prompt edited here and answered again
        // keeps the count.
        let untouched = from.get("went_on").and_then(Value::as_bool) != Some(true)
            && match from.get("fp").and_then(Value::as_str) {
                Some(fp) => count("stored") == Some(current.len()) && chat_fingerprint(current.iter().map(|m| (m.role.as_str(), m.content.as_str()))) == fp,
                // An earlier build kept no fingerprint: untouched while the chat
                // is an earlier state of its source.
                None => current.len() <= msgs.len() && current.iter().zip(&msgs).all(|(c, m)| c.role == m.role && c.content == m.content),
            };
        if untouched && msgs.is_empty() {
            return Ok(0);
        }
        // The messages and what the chat knows of its source change together
        // (a rebuild that fails half-way never leaves it emptied).
        db.atomically(|| {
            let mut fields: Vec<(&str, Value)> = vec![("mtime", json!(mtime)), ("size", json!(size))];
            let now = turns(&raw);
            let up_to = |n: usize| {
                let marks: Vec<&str> = now.iter().filter(|(i, _)| *i < n).map(|(_, mark)| mark.as_str()).collect();
                [("raw", json!(n)), ("raw_fp", json!(raw_fingerprint(&raw[..n]))), ("raw_at", json!(until.max(newest(&raw[..n])))), ("turns", json!(marks))]
            };
            let (added, changed) = if untouched {
                let same = msgs.len() == current.len() && msgs.iter().zip(&current).all(|(m, c)| m.role == c.role && m.content == c.content);
                if !same {
                    let stand = msgs.iter().zip(&current).take_while(|(m, c)| m.role == c.role && m.content == c.content).count();
                    // Of a transcript without times (Grok, Aizen) the messages known
                    // already keep theirs: only what is new was said just now. (In
                    // one that has times, one without stands behind the one before.)
                    if msgs.iter().all(|m| m.at <= 0) {
                        let (n, end) = (msgs.len() as i64, if mtime > 0 { mtime } else { chrono::Utc::now().timestamp_millis() });
                        for (i, m) in msgs.iter_mut().enumerate() {
                            m.at = if i < stand { current[i].created_at_ms } else { end - (n - i as i64) };
                        }
                    }
                    db.clear_messages_and_events(key).map_err(|e| e.to_string())?;
                    let last = write_messages(&db, key, &msgs, 0, mtime)?;
                    let _ = db.set_title_and_preview(key, None, Some(&preview_of(&msgs)), last);
                    // A checkpoint stands for the messages it was made of, not
                    // for what the source has in their place now.
                    if db.get_metadata(key).get("archived_upto").and_then(Value::as_u64).is_some_and(|n| n > stand as u64) {
                        db.update_metadata(key, |meta| crate::context::ARCHIVED.iter().for_each(|k| {
                            meta.remove(*k);
                        }))
                        .map_err(|e| e.to_string())?;
                    }
                }
                fields.extend(up_to(raw.len()));
                fields.push(("stored", json!(msgs.len())));
                fields.push(("fp", json!(chat_fingerprint(msgs.iter().map(|m| (m.role.as_str(), m.content.as_str()))))));
                (msgs.len().saturating_sub(current.len()), !same)
            } else {
                // The chat went on here: what the source has after what was
                // read last is added at its end. While the source still
                // begins with what was read then, that is what stands behind
                // it. (Of the last message only the role is compared, an answer
                // grows; and the questions: another one may stand in its place, or,
                // as the times tell, the same one once more.) One that was wound back
                // has it behind the last turn both have. The first version kept no
                // counts: what comes from now on is new.
                let had: Option<Vec<&str>> = from.get("turns").and_then(Value::as_array).map(|t| t.iter().filter_map(Value::as_str).collect());
                let asked = had.as_ref().is_none_or(|h| now.len() >= h.len() && now.iter().zip(h).all(|((_, n), h)| question(n) == question(h)));
                let same = |n: &usize| asked && from.get("raw_fp").and_then(Value::as_str).is_none_or(|fp| raw.len() >= *n && raw_fingerprint(&raw[..*n]) == fp);
                let read = count("raw").filter(same);
                let timed = keeps_times && until > 0 && raw.iter().any(|m| m.at > 0);
                let later = if timed { raw.iter().position(|m| m.at > until) } else { None };
                let mut wound_back = false;
                let start = match (read_until, read) {
                    (Some(_), Some(n)) if later.is_none_or(|l| l >= n || raw[l].role != "user") => Some(n),
                    (Some(_), _) => {
                        let start = behind_the_known(&raw, &now, had.as_deref().unwrap_or_default(), timed.then_some(until));
                        // (Not when only something in an old answer was changed.)
                        let grown = had.as_ref().filter(|_| asked).and_then(|h| now.get(h.len())).map(|(i, _)| *i);
                        wound_back = start.is_none_or(|n| Some(n) != grown && raw.get(n).is_none_or(|m| m.role == "user"));
                        start
                    }
                    (None, _) if unchanged || count("raw").is_none() => None,
                    // (What was written here since tells nothing of the source.)
                    (None, _) => read_by_072(&raw, count("raw").unwrap_or(0), read, until, &current[..count("stored").unwrap_or(0).min(current.len())]),
                };
                // A question comes with its answer: one that is being answered there waits,
                // or what is said here meanwhile would stand between them.
                let answered = raw.last().is_some_and(|m| m.role == "assistant" && m.calls.is_empty() && !m.content.trim().is_empty());
                let end = if answered || quiet || start.is_none() && !wound_back { raw.len() } else { now.last().map_or(0, |(i, _)| *i).max(start.unwrap_or(0)) };
                let used: HashSet<String> = current.iter().filter_map(|m| m.tool_calls.as_ref()).filter_map(Value::as_array).flatten().filter_map(|c| c.get("id").and_then(Value::as_str).map(str::to_string)).collect();
                let tail = match start {
                    Some(n) if end > n => repair_with(raw[n..end].to_vec(), used, false),
                    _ => Vec::new(),
                };
                let label = source_label(source);
                let told = if wound_back && !tail.is_empty() {
                    Some(crate::say!(
                        "In {label} this conversation is no longer the one above: it was wound back or shortened there. What follows was said there since.",
                        "Bên {label}, cuộc trò chuyện này không còn như phần ở trên: đã được quay lại hoặc rút gọn. Từ đây là phần mới bên đó."
                    ))
                } else if start.is_none() && had.is_some() {
                    Some(crate::say!(
                        "In {label} this conversation was rewritten, and nothing of what was brought in before is left of it. PUNI cannot tell what is new there, so nothing was added. What is said there from now on comes in as before.",
                        "Bên {label}, cuộc trò chuyện này đã được viết lại, không còn phần nào giống phần đã nhập trước đây. PUNI không biết chắc đâu là phần mới nên chưa thêm gì. Từ giờ, câu hỏi mới bên đó vẫn được thêm vào đây như trước."
                    ))
                } else {
                    None
                };
                // (Behind what was said here and the end of its turn, also
                // when it is older: a fork takes events by their time.)
                let mut here = current.last().map_or(0, |m| m.created_at_ms).max(db.last_event_ms(key));
                if let Some(text) = &told {
                    here += 1;
                    let turn = format!("import-{}", uuid::Uuid::new_v4().simple());
                    let event = json!({ "event": "message", "kind": "notice", "turn_phase": "activity", "text": text, "chat_id": chat_id, "turn_id": turn, "turn_seq": 1, "created_at_ms": here });
                    db.append_thread_event(key, Some(&turn), 1, &event, here).map_err(|e| e.to_string())?;
                }
                if !tail.is_empty() {
                    let last = write_messages(&db, key, &tail, here, mtime)?;
                    let preview = Some(preview_of(&tail))
                        .filter(|p| !p.is_empty())
                        .or_else(|| current.iter().rev().find(|m| m.role == "assistant" && !m.content.trim().is_empty()).map(|m| m.content.chars().take(120).collect()))
                        .unwrap_or_default();
                    let _ = db.set_title_and_preview(key, None, Some(&preview), last);
                }
                // Without news what was read stays what it was: what was only taken back
                // there may come back (OpenCode's /redo), and is known then.
                if !tail.is_empty() || start.is_none() || had.is_none() {
                    fields.extend(up_to(end));
                }
                fields.push(("waits", json!(end < raw.len())));
                fields.push(("stored", json!(current.len() + tail.len())));
                fields.push(("went_on", json!(true)));
                (tail.len(), !tail.is_empty() || told.is_some())
            };
            // A chat of the first version learns the id its conversation is known by.
            if from.get("id").is_none() {
                fields.push(("id", json!(path.to_string_lossy())));
                fields.push(("db_id", json!("")));
            }
            let mut next = from.as_object().cloned().unwrap_or_default();
            for (k, v) in fields {
                next.insert(k.to_string(), v);
            }
            // Written only when something differs (a stamp that cannot be
            // read brings the pass here every minute).
            if Value::Object(next.clone()) != from {
                next.insert("synced_at".into(), json!(chrono::Utc::now().timestamp_millis()));
                db.update_metadata(key, |meta| {
                    meta.insert("imported_from".into(), Value::Object(next.clone()));
                })
                .map_err(|e| e.to_string())?;
            }
            Ok((added, changed))
        })?
    };
    if from.get("id").is_none() {
        let conversation = format!("{source}:{}", path.to_string_lossy());
        if !index_read().get("chats").is_some_and(|c| c.get(&conversation).is_some()) {
            remember_import(&conversation, &chat_id);
        }
    }
    if changed {
        state.send_to_chat(&chat_id, &json!({ "event": "thread_synced", "added": added })).await;
        state.broadcast_all(&json!({ "event": "sessions_changed" })).await;
    }
    Ok(added)
}

/// Whether a chat was imported from another CLI (it can be synced).
pub fn is_imported(state: &AppState, key: &str) -> bool {
    state.db.lock().unwrap().get_metadata(key).get("imported_from").is_some()
}

/// One pass of keeping chats in sync with the sources in
/// `tools.coding.syncSources`: their imported chats get what was added there,
/// and their conversations of the last week that are not here yet come in
/// (the newest few per pass). Returns how many chats changed.
pub async fn sync_pass(state: &AppState) -> usize {
    let sources: Vec<&'static str> = state.config.read().await.tools.coding.sync_sources.iter().filter_map(|s| source_id(s)).collect();
    // Since when a source no longer followed was followed is forgotten:
    // following it again brings the last week, not everything since then.
    if index_read().get("since").and_then(Value::as_object).is_some_and(|o| o.keys().any(|k| !sources.contains(&k.as_str()))) {
        index_update(|m| {
            if let Some(o) = m.get_mut("since").and_then(Value::as_object_mut) {
                o.retain(|k, _| sources.contains(&k.as_str()));
            }
        });
    }
    if sources.is_empty() {
        return 0;
    }
    let mut changed = 0;
    // Chats imported before.
    let chats: Vec<(String, String)> = index_read().get("chats").and_then(Value::as_object).map(|o| o.iter().filter_map(|(k, v)| v.as_str().map(|c| (k.clone(), c.to_string()))).collect()).unwrap_or_default();
    for (k, chat_id) in &chats {
        if !sources.iter().any(|s| k.starts_with(&format!("{s}:"))) {
            continue;
        }
        let key = crate::events::local_session_key(chat_id);
        if !state.db.lock().unwrap().session_exists(&key) {
            continue;
        }
        if sync_chat(state, &key).await.unwrap_or(0) > 0 {
            changed += 1;
        }
    }
    // Conversations not here yet. Since when a source is followed is kept, so
    // turning it on brings the last week and not years of history.
    let now = chrono::Utc::now().timestamp_millis();
    let mut since: HashMap<String, i64> = HashMap::new();
    // Written only when a source is new to it, not every minute.
    let kept = index_read().get("since").and_then(Value::as_object).cloned().unwrap_or_default();
    if sources.iter().all(|s| kept.contains_key(*s)) {
        since.extend(sources.iter().map(|s| (s.to_string(), kept[*s].as_i64().unwrap_or(now))));
    } else {
        index_update(|m| {
            let s = m.entry("since").or_insert_with(|| json!({}));
            if let Some(o) = s.as_object_mut() {
                for src in &sources {
                    let at = o.entry(src.to_string()).or_insert_with(|| json!(now - 7 * 86_400_000)).as_i64().unwrap_or(now);
                    since.insert(src.to_string(), at);
                }
            }
        });
    }
    let known: Arc<HashSet<String>> = Arc::new(chats.into_iter().map(|(k, _)| k).collect());
    for src in sources {
        let from = since.get(src).copied().unwrap_or(now);
        let skip = known.clone();
        let list = tokio::task::spawn_blocking(move || new_since(src, from, &skip, 10)).await.unwrap_or_default();
        let mut brought = 0;
        for s in list {
            if brought >= 5 {
                break;
            }
            match import(state, &s).await {
                Ok(_) => {
                    brought += 1;
                    changed += 1;
                }
                Err(_) => {
                    REFUSED.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert_with(HashMap::new).insert(s.key(), s.modified_ms);
                }
            }
        }
    }
    changed
}

/// Conversations the pass could not import (nothing in them to import), with
/// when they last changed: not read whole again every minute until they change.
static REFUSED: Mutex<Option<HashMap<String, i64>>> = Mutex::new(None);

/// What the pass may bring in: conversations of `source` changed since
/// `from` that are not in `known` (nor refused unchanged), newest first.
/// Older ones are not looked at, and a known one is not read to be listed
/// where its file or row tells its key (all sources but MiniMax and pi,
/// whose ids are inside): an imported conversation still being written is
/// read by its sync, not a second time by this listing.
fn new_since(source: &'static str, from: i64, known: &HashSet<String>, limit: usize) -> Vec<ForeignSession> {
    let base = home();
    let mut reader = Reader::default();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let refused = |s: &ForeignSession| REFUSED.lock().unwrap_or_else(|p| p.into_inner()).as_ref().and_then(|m| m.get(&s.key())) == Some(&s.modified_ms);
    for c in candidates(&base, Some(source)) {
        if out.len() >= limit || c.modified_ms < from {
            break;
        }
        if !matches!(c.source, "minimax" | "pi") {
            let id = if c.id.is_empty() { c.path.to_string_lossy().to_string() } else { c.id.clone() };
            if known.contains(&format!("{}:{id}", c.source)) {
                continue;
            }
        }
        let Some(s) = reader.summary(&base, &c) else { continue };
        // pi copies a session it imports: the newest copy counts.
        if seen.insert(s.key()) && !known.contains(&s.key()) && !refused(&s) {
            out.push(s);
        }
    }
    out
}

/// Keeps the chats of `tools.coding.syncSources` in sync, once a minute.
pub fn spawn_sync_loop(state: Arc<AppState>) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            sync_pass(&state).await;
        }
    });
}

/// Stores messages and the thread events the GUI shows, after what the chat
/// already holds.
///
/// Each gets the time it was said, later than `after` and than the one before
/// it (by their times messages are told apart). Of those without one the last
/// was said at `end`, when the transcript was written last. Returns the time of
/// the last one.
fn write_messages(db: &crate::db::DbStore, key: &str, msgs: &[Msg], after: i64, end: i64) -> Result<i64, String> {
    let now = chrono::Utc::now().timestamp_millis();
    let end = if end > 0 { end.min(now) } else { now };
    let mut last = after;
    let mut turn_id = uuid::Uuid::new_v4().simple().to_string();
    let mut seq = 0i64;
    let mut ev = |db: &crate::db::DbStore, turn: &str, event: Value, at: i64| {
        seq += 1;
        let mut e = event;
        e["turn_id"] = json!(turn);
        e["turn_seq"] = json!(seq);
        e["created_at_ms"] = json!(at);
        let _ = db.append_thread_event(key, Some(turn), seq, &e, at);
    };
    // A part that begins with an answer continues a turn: it gets its own.
    let mut open_turn = msgs.first().is_some_and(|m| m.role != "user");
    for (i, m) in msgs.iter().enumerate() {
        let said = if m.at > 0 { m.at.min(now) } else if i == 0 { end - msgs.len() as i64 } else { last + 1 };
        let at = said.max(last + 1);
        last = at;
        let tool_calls = (!m.calls.is_empty()).then(|| {
            Value::Array(m.calls.iter().map(|(id, name, args)| json!({ "id": id, "type": "function", "function": { "name": name, "arguments": args } })).collect())
        });
        db.append_message(
            key,
            &StoredMessage { role: m.role.clone(), content: m.content.clone(), tool_calls, tool_call_id: m.call_id.clone(), name: m.name.clone(), media: None, created_at_ms: at, unseen: None },
        )
        .map_err(|e| e.to_string())?;
        match m.role.as_str() {
            "user" => {
                if open_turn {
                    ev(db, &turn_id, json!({ "event": "turn_end", "turn_phase": "complete", "outcome": "completed" }), at);
                }
                turn_id = uuid::Uuid::new_v4().simple().to_string();
                open_turn = true;
                ev(db, &turn_id, json!({ "event": "user_message", "turn_phase": "user", "text": m.content, "origin": "user" }), at);
            }
            "assistant" => {
                if !m.content.trim().is_empty() {
                    ev(db, &turn_id, json!({ "event": "stream_end", "turn_phase": "answer", "stream_id": format!("imp_{at}_{i}"), "text": m.content, "resuming": !m.calls.is_empty() }), at);
                }
                for (_, name, args) in &m.calls {
                    let hint = crate::tools::format_tool_hint(name, args, 80);
                    ev(db, &turn_id, json!({ "event": "message", "turn_phase": "activity", "kind": "tool_hint", "text": hint, "tool_events": [{ "name": name, "status": "done" }] }), at);
                }
            }
            _ => {}
        }
    }
    if open_turn {
        ev(db, &turn_id, json!({ "event": "turn_end", "turn_phase": "complete", "outcome": "completed" }), last + 1);
    }
    Ok(last)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// "What did I do this week?" goes by these times.
    #[test]
    fn messages_keep_the_time_they_were_said_at() {
        let ms = |s: &str| chrono::DateTime::parse_from_rfc3339(s).unwrap().timestamp_millis();
        let line = |at: &str, kind: &str, text: &str| json!({"type": kind, "uuid": uuid::Uuid::new_v4().to_string(), "timestamp": at, "message": {"role": kind, "id": uuid::Uuid::new_v4().to_string(), "content": text}});
        let msgs = repair(parse_claude(&[line("2026-03-01T08:00:00Z", "user", "hỏi"), line("2026-03-01T08:01:00Z", "assistant", "đáp"), line("2026-05-01T08:00:00Z", "user", "hỏi tiếp"), line("2026-05-01T08:00:00Z", "assistant", "đáp tiếp")]));
        assert_eq!(msgs.iter().map(|m| m.at).collect::<Vec<_>>(), ["2026-03-01T08:00:00Z", "2026-03-01T08:01:00Z", "2026-05-01T08:00:00Z", "2026-05-01T08:00:00Z"].map(ms));

        let root = std::env::temp_dir().join(format!("puni-times-{}", uuid::Uuid::new_v4().simple()));
        let db = crate::db::DbStore::open(&root.join("s.sqlite3")).unwrap();
        let times = |key: &str| db.get_messages(key).unwrap().iter().map(|m| m.created_at_ms).collect::<Vec<_>>();
        db.ensure_session("a", None, None).unwrap();
        let last = write_messages(&db, "a", &msgs, 0, 0).unwrap();
        let may = ms("2026-05-01T08:00:00Z");
        // No two messages have the same time.
        assert_eq!((times("a"), last), (vec![ms("2026-03-01T08:00:00Z"), ms("2026-03-01T08:01:00Z"), may, may + 1], may + 1));
        // Behind what was said in the chat here.
        write_messages(&db, "a", &msgs[..1], may + 500, 0).unwrap();
        assert_eq!(times("a").last(), Some(&(may + 501)));
        // A transcript without times ends when its file was written last, one
        // from the future now.
        let bare = [Msg::text("user", "a".into()), Msg::text("assistant", "b".into())];
        db.ensure_session("b", None, None).unwrap();
        write_messages(&db, "b", &bare, 0, may).unwrap();
        assert_eq!(times("b"), [may - 2, may - 1]);
        let mut ahead = bare[0].clone();
        ahead.at = ms("2090-01-01T00:00:00Z");
        db.ensure_session("c", None, None).unwrap();
        write_messages(&db, "c", &[ahead], 0, 0).unwrap();
        assert!(times("c")[0] <= chrono::Utc::now().timestamp_millis());

        for (v, want) in [
            (json!({"timestamp": 1_770_000_000}), Some(1_770_000_000_000)),
            (json!({"timestamp": 1_770_000_000_123i64}), Some(1_770_000_000_123)),
            (json!({"time": {"created": 1_770_000_000_123i64}}), Some(1_770_000_000_123)),
            (json!({"created_at": "1770000000123"}), Some(1_770_000_000_123)),
            (json!({"timestamp": 1}), None),
            (json!({"timestamp": "yesterday"}), None),
            (json!({}), None),
        ] {
            assert_eq!(time_of(&v), want, "{v}");
        }
    }

    /// The conversations on this computer, as counts only (no words of them):
    /// `cargo test -p punibot-core --lib real_conversations -- --ignored --nocapture`,
    /// with `PUNI_FOREIGN_SOURCE=<id>` for one source.
    #[test]
    #[ignore]
    fn real_conversations() {
        let only = std::env::var("PUNI_FOREIGN_SOURCE").ok();
        println!("files per source: {:?}", counts());
        for (id, _) in SOURCES.iter().filter(|(id, _)| only.as_deref().is_none_or(|o| o == *id)) {
            let started = std::time::Instant::now();
            let list = list_from(None, Some(id), 50);
            println!("== {id}: {} conversations listed in {:?}", list.len(), started.elapsed());
            for s in list.iter().take(8) {
                let t = std::time::Instant::now();
                let m = messages(s);
                let count = |r: &str| m.iter().filter(|x| x.role == r).count();
                let calls: usize = m.iter().map(|x| x.calls.len()).sum();
                let first_user = m.first().map(|x| x.role == "user").unwrap_or(false);
                if m.is_empty() {
                    let raw = raw_messages(s.source, &s.path, db_id(s));
                    println!("   (nothing after repair: {} raw messages, first roles {:?}; {})", raw.len(), raw.iter().take(5).map(|x| x.role.as_str()).collect::<Vec<_>>(), s.path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default());
                }
                println!(
                    "   turns {:>4} | user {:>4} assistant {:>4} tool {:>5} calls {:>5} | starts with user: {first_user} | cwd set: {} | title chars: {:>3} | read in {:?}",
                    s.turns,
                    count("user"),
                    count("assistant"),
                    count("tool"),
                    calls,
                    !s.cwd.is_empty(),
                    s.title.chars().count(),
                    t.elapsed()
                );
            }
        }
    }

    /// A Claude Code transcript of (prompt, answer) turns.
    fn transcript(file: &Path, turns: &[(&str, &str)]) {
        let line = |v: Value| format!("{v}\n");
        let lines: String = turns
            .iter()
            .enumerate()
            .flat_map(|(i, (q, a))| {
                [
                    line(json!({"type":"user","uuid":format!("u{i}{q}"),"message":{"role":"user","content":q}})),
                    line(json!({"type":"assistant","uuid":format!("a{i}{a}"),"message":{"id":format!("m{i}{a}"),"role":"assistant","content":[{"type":"text","text":a}]}})),
                ]
            })
            .collect();
        fs::write(file, lines).unwrap();
    }

    fn of_claude(file: &Path) -> ForeignSession {
        ForeignSession { source: "claude", path: file.to_path_buf(), id: file.to_string_lossy().to_string(), cwd: String::new(), title: "t".into(), turns: 1, modified_ms: 0 }
    }

    /// Another way is tried in a copy of an imported chat: what the other CLI
    /// goes on with belongs to the chat that was imported, and to no other.
    #[tokio::test]
    async fn a_copy_of_an_imported_chat_does_not_follow_its_source() {
        let (state, _, root) = crate::ask_user::tests::state_with_chat();
        let texts = |key: &str| -> Vec<String> { state.db.lock().unwrap().get_messages(key).unwrap().into_iter().map(|m| m.content).collect() };
        let file = root.join("conv.jsonl");
        let mut turns = vec![("p1", "r1"), ("p2", "r2")];
        transcript(&file, &turns);
        let key = crate::events::local_session_key(&import(&state, &of_claude(&file)).await.unwrap().chat_id);
        let second = state.db.lock().unwrap().get_messages(&key).unwrap()[2].created_at_ms;
        let mut copies = Vec::new();
        for until in [None, Some(second)] {
            copies.push(crate::events::local_session_key(&crate::sessions::fork(&state, &key, until).await.unwrap()));
        }
        turns.push(("p3", "r3"));
        transcript(&file, &turns);
        for (copy, own) in copies.iter().zip([4, 2]) {
            assert!(!is_imported(&state, copy) && sync_chat(&state, copy).await.is_err());
            assert_eq!(texts(copy).len(), own);
        }
        assert_eq!((sync_chat(&state, &key).await, texts(&key).len()), (Ok(2), 6));
        let _ = fs::remove_dir_all(root);
    }

    /// A transcript that has no times (Grok, Aizen) grows: what was said weeks
    /// ago was not said just now.
    #[tokio::test]
    async fn messages_without_a_time_keep_the_one_they_have() {
        let (state, _, root) = crate::ask_user::tests::state_with_chat();
        let file = root.join("conv.jsonl");
        let touch = |days: u64| fs::File::options().write(true).open(&file).unwrap().set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(days * 86_400)).unwrap();
        let mut turns = vec![("p1", "r1"), ("p2", "r2")];
        transcript(&file, &turns);
        touch(30);
        let key = crate::events::local_session_key(&import(&state, &of_claude(&file)).await.unwrap().chat_id);
        let times = || state.db.lock().unwrap().get_messages(&key).unwrap().iter().map(|m| m.created_at_ms).collect::<Vec<_>>();
        let (first, day) = (times(), 86_400_000);
        let now = chrono::Utc::now().timestamp_millis();
        assert!(first.iter().all(|t| (now - t - 30 * day).abs() < day), "{first:?}");
        turns.push(("p3", "r3"));
        transcript(&file, &turns);
        touch(1);
        assert_eq!(sync_chat(&state, &key).await, Ok(2));
        let then = times();
        assert_eq!(then[..4], first[..]);
        assert!(then[4..].iter().all(|t| (now - t - day).abs() < day / 2), "{then:?}");
        let _ = fs::remove_dir_all(root);
    }

    /// The other CLI wound its conversation back: a checkpoint of what was said
    /// there before would hide what is said there now.
    #[tokio::test]
    async fn a_checkpoint_goes_with_the_messages_it_was_made_of() {
        let (state, _, root) = crate::ask_user::tests::state_with_chat();
        let file = root.join("conv.jsonl");
        let mut turns = vec![("p1", "r1"), ("p2", "r2"), ("p3", "r3")];
        transcript(&file, &turns);
        let key = crate::events::local_session_key(&import(&state, &of_claude(&file)).await.unwrap().chat_id);
        let upto = || state.db.lock().unwrap().get_metadata(&key).get("archived_upto").cloned();
        state
            .db
            .lock()
            .unwrap()
            .update_metadata(&key, |m| {
                m.insert("archived_summary".into(), json!("S"));
                m.insert("archived_upto".into(), json!(4));
            })
            .unwrap();
        // It only grew: the checkpoint still stands for its beginning.
        turns.push(("p4", "r4"));
        transcript(&file, &turns);
        assert_eq!((sync_chat(&state, &key).await, upto()), (Ok(2), Some(json!(4))));
        transcript(&file, &[("p1", "r1"), ("another way", "yes"), ("p3", "r3"), ("p4", "r4"), ("p5", "r5")]);
        assert_eq!((sync_chat(&state, &key).await, upto()), (Ok(2), None));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn a_closed_wal_database_is_read_without_leaving_files() {
        let dir = std::env::temp_dir().join(format!("puni-foreign-wal-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("app.db");
        {
            let c = rusqlite::Connection::open(&db).unwrap();
            c.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE t (x INTEGER); INSERT INTO t VALUES (7);").unwrap();
        }
        let beside = |s: &str| dir.join(format!("app.db{s}")).exists();
        assert!(wal_mode(&db) && !beside("-wal") && !beside("-shm"));
        let c = open_db(&db).unwrap();
        assert_eq!(c.query_row("SELECT x FROM t", [], |r| r.get::<_, i64>(0)).unwrap(), 7);
        drop(c);
        assert!(!beside("-wal") && !beside("-shm"), "reading left files beside the database");
        // While the program has it open, what is still in its WAL is seen.
        let writer = rusqlite::Connection::open(&db).unwrap();
        writer.execute_batch("PRAGMA wal_autocheckpoint=0; INSERT INTO t VALUES (8);").unwrap();
        let c = open_db(&db).unwrap();
        assert_eq!(c.query_row("SELECT count(*) FROM t", [], |r| r.get::<_, i64>(0)).unwrap(), 2);
        drop((c, writer));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_transcript_read_again_is_told_by_what_came_before_its_last_message() {
        let user = Msg::text("user", "fix it".into());
        let mut answer = Msg::text("assistant", "Looking".into());
        let read_then = raw_fingerprint(&[user.clone(), answer.clone()]);
        // The answer was still being written: it grew, the rest is the same.
        answer.content.push_str(" at the parser.");
        answer.calls.push(("t1".into(), "Read".into(), "{}".into()));
        assert_eq!(raw_fingerprint(&[user.clone(), answer.clone()]), read_then);
        // An earlier message rewritten (rewound, compacted) is another transcript.
        assert_ne!(raw_fingerprint(&[Msg::text("user", "fix that".into()), answer.clone()]), read_then);
        assert_ne!(raw_fingerprint(&[user.clone(), Msg::tool("t1".into(), None, "x".into())]), read_then);
        // Role and text of a chat: an edited prompt with as many messages differs.
        let chat = |texts: &[(&str, &str)]| chat_fingerprint(texts.iter().copied());
        assert_ne!(chat(&[("user", "q"), ("assistant", "a")]), chat(&[("user", "q2"), ("assistant", "a")]));
        assert_ne!(chat(&[("user", "ab"), ("assistant", "")]), chat(&[("user", "a"), ("assistant", "b")]));
    }

    /// What PUNI had Aizen and Claude Code do is no conversation of the user's.
    #[test]
    fn work_puni_ordered_itself_is_not_listed() {
        let base = std::env::temp_dir().join(format!("puni-own-{}", uuid::Uuid::new_v4().simple()));
        let (aizen, claude) = (base.join(".aizen").join("sessions"), base.join(".claude").join("projects").join("C--a"));
        let mut found = Vec::new();
        for (source, dir, files) in [("aizen", &aizen, ["sua-loi.json", "sua-loi-2.json"]), ("claude", &claude, ["0f-1.jsonl", "0f-2.jsonl"])] {
            fs::create_dir_all(dir).unwrap();
            for f in files {
                fs::write(dir.join(f), "{}").unwrap();
                found.push(Candidate::file(source, dir.join(f)));
            }
        }
        // (In a database a session has its id.)
        found.push(Candidate { id: "ses_1".into(), ..Candidate::file("opencode", base.join("opencode.db")) });
        let left = |own: Value| {
            let mut all: Vec<Candidate> = found.iter().map(|c| Candidate { id: c.id.clone(), ..Candidate::file(c.source, c.path.clone()) }).collect();
            leave_out_own(&mut all, json!({ "chats": {}, "own": own }).as_object().unwrap());
            all.iter().map(|c| if c.id.is_empty() { c.path.file_name().unwrap().to_string_lossy().into_owned() } else { c.id.clone() }).collect::<Vec<_>>()
        };
        let all = ["sua-loi.json", "sua-loi-2.json", "0f-1.jsonl", "0f-2.jsonl", "ses_1"];
        assert_eq!(left(json!(["aizen:sua-loi", "claude:0f-2", "opencode:ses_1"])), ["sua-loi-2.json", "0f-1.jsonl"]);
        // The same name in another CLI is somebody else.
        assert_eq!(left(json!(["claude:sua-loi", "aizen:0f-1", "codex:x"])), all);
        assert_eq!((left(json!([])), left(Value::Null)), (all.map(String::from).to_vec(), all.map(String::from).to_vec()));
        // And in the list that everything is made from.
        let _alone = ALONE.lock().unwrap_or_else(|p| p.into_inner());
        let name = format!("own-{}", uuid::Uuid::new_v4().simple());
        fs::write(aizen.join(format!("{name}.json")), "{}").unwrap();
        fs::create_dir_all(index_path().parent().unwrap()).unwrap();
        let listed = || candidates(&base, Some("aizen")).len();
        assert_eq!(listed(), 3);
        for _ in 0..2 {
            remember_own("aizen", &name);
        }
        for (agent, session) in [("aizen", ""), ("codex", name.as_str()), ("copilot", name.as_str())] {
            remember_own(agent, session);
        }
        assert_eq!(listed(), 2);
        let index = index_read();
        assert_eq!(index["own"].as_array().unwrap().iter().filter(|k| k.as_str().unwrap().contains(&name)).count(), 1);
        let _ = fs::remove_dir_all(&base);
    }

    /// Held by tests that look for what they have just written into the index: the
    /// next one replaces the file.
    pub(crate) static ALONE: Mutex<()> = Mutex::new(());

    #[test]
    fn an_index_that_cannot_be_read_is_never_written_over() {
        let _alone = ALONE.lock().unwrap_or_else(|p| p.into_inner());
        let path = index_path();
        // Never the real data folder.
        if !path.starts_with(std::env::temp_dir()) {
            return;
        }
        let _ = fs::create_dir_all(path.parent().unwrap());
        let _guard = INDEX_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let before = fs::read(&path).ok();
        drop(_guard);
        fs::write(&path, b"{ not json").unwrap();
        remember_import("test:broken-index", "chat-1");
        assert_eq!(index_read()["chats"]["test:broken-index"], "chat-1");
        let kept = fs::read_dir(path.parent().unwrap()).unwrap().flatten().find(|e| e.file_name().to_string_lossy().starts_with("imports.broken-"));
        let kept = kept.expect("the unreadable index was kept aside").path();
        assert_eq!(fs::read(&kept).unwrap(), b"{ not json");
        let _ = fs::remove_file(kept);
        match before {
            Some(b) => fs::write(&path, b).unwrap(),
            None => {
                let _ = fs::remove_file(&path);
            }
        }
    }

    #[test]
    fn claude_compaction_summaries_are_not_prompts() {
        let lines = vec![
            json!({"type":"user","uuid":"u1","message":{"role":"user","content":"fix it"}}),
            json!({"type":"assistant","uuid":"a1","message":{"id":"m1","role":"assistant","content":[{"type":"text","text":"Fixed."}]}}),
            json!({"type":"user","uuid":"c1","isCompactSummary":true,"isVisibleInTranscriptOnly":true,"message":{"role":"user","content":"This session is being continued from a previous conversation …"}}),
            json!({"type":"user","uuid":"u2","message":{"role":"user","content":"now the tests"}}),
        ];
        let texts: Vec<String> = repair(parse_claude(&lines)).into_iter().map(|m| m.content).collect();
        assert_eq!(texts, ["fix it", "Fixed.", "now the tests"]);
    }

    /// A record of a Claude Code transcript; a prompt when its id begins with a "u".
    fn record(id: &str, parent: Option<&str>, text: &str) -> Value {
        let kind = if id.starts_with('u') { "user" } else { "assistant" };
        json!({ "type": kind, "uuid": id, "parentUuid": parent, "isSidechain": false, "message": { "role": kind, "id": format!("m-{id}"), "content": text } })
    }

    fn write_records(file: &Path, records: &[Value]) {
        fs::write(file, records.iter().map(|r| format!("{r}\n")).collect::<String>()).unwrap();
    }

    /// People write prompts in tags, too, and speak of those of the harness.
    #[test]
    fn only_what_the_harness_wrote_is_taken_out() {
        let lines = |prompt: &str| {
            vec![
                json!({ "type": "user", "uuid": "u1", "message": { "role": "user", "content": prompt } }),
                json!({ "type": "assistant", "uuid": "a1", "message": { "role": "assistant", "id": "m1", "content": "Done." } }),
            ]
        };
        let typed = |prompt: &str| repair(parse_claude(&lines(prompt))).into_iter().map(|m| m.content).collect::<Vec<String>>();
        for prompt in [
            "<instructions>Refactor the parser and keep the tests green.</instructions>",
            "<instructions>\nSửa lỗi này\n</instructions>\n\n<input>\n1, 2\n</input>",
            "Why does <system-reminder> show up in my transcript, and how do I turn it off?",
            "What do <command-name>x</command-name> and <command-args>y</command-args> mean?",
            "Is <bash-input>ls</bash-input> typed by me?",
            "<system-reminder> never ends",
            "if a < b { c } else { <turn_aborted }",
        ] {
            assert_eq!(typed(prompt), [prompt, "Done."]);
        }
        // Blocks of their own go, wherever the harness puts them.
        for (text, kept) in [
            ("<system-reminder>\nctx\n</system-reminder>\nfix it", "fix it"),
            ("fix it\n\n<system-reminder>\nctx\n</system-reminder>", "fix it"),
            ("fix it<system-reminder>a</system-reminder><user-prompt-submit-hook>b</user-prompt-submit-hook>\n", "fix it"),
            ("<ide_opened_file>a.rs</ide_opened_file>\n  <ide_selection>x</ide_selection>why <b>this</b>?", "why <b>this</b>?"),
            ("<bash-stdout>x</bash-stdout><bash-stderr></bash-stderr>", ""),
            ("<user_instructions>\nbe brief\n</user_instructions>\n\nfix it", "fix it"),
            ("Why <system-reminder>?\n<system-reminder>ctx</system-reminder>", "Why <system-reminder>?"),
            ("<command-name>/x</command-name>\n            <command-message>x</command-message>\n            <command-args>src</command-args>", "/x src"),
        ] {
            assert_eq!(typed_text(text), kept, "{text}");
        }
    }

    /// 0.7.2 read less of such a conversation: that is no change of it. (Without times,
    /// as in Grok; with them see below.)
    #[tokio::test]
    async fn a_chat_imported_by_072_goes_on_where_it_was() {
        let (state, _, root) = crate::ask_user::tests::state_with_chat();
        let texts = |key: &str| -> Vec<String> { state.db.lock().unwrap().get_messages(key).unwrap().into_iter().map(|m| m.content).collect() };
        let stored = |role: &str, content: &str| StoredMessage { role: role.into(), content: content.into(), tool_calls: None, tool_call_id: None, name: None, media: None, created_at_ms: 1, unseen: None };
        let asked = ["<instructions>Refactor the parser.</instructions>", "Why does <system-reminder> show up?"];
        for went_on in [true, false] {
            let file = root.join(format!("{went_on}.jsonl"));
            let mut turns = vec![(asked[0], "r1"), (asked[1], "r2")];
            transcript(&file, &turns);
            let key = crate::events::local_session_key(&import(&state, &of_claude(&file)).await.unwrap().chat_id);
            assert_eq!(texts(&key), [asked[0], "r1", asked[1], "r2"]);
            // What it was then: the first prompt gone and its answer with it, the
            // second one cut off.
            let raw = [Msg::text("assistant", "r1".into()), Msg::text("user", "Why does".into()), Msg::text("assistant", "r2".into())];
            let then = [("user", "Why does"), ("assistant", "r2")];
            {
                let db = state.db.lock().unwrap();
                db.clear_messages_and_events(&key).unwrap();
                then.iter().for_each(|(role, text)| db.append_message(&key, &stored(role, text)).unwrap());
                db.update_metadata(&key, |m| {
                    let from = m["imported_from"].as_object_mut().unwrap();
                    from.extend([("raw".to_string(), json!(3)), ("raw_fp".to_string(), json!(raw_fingerprint(&raw))), ("stored".to_string(), json!(2)), ("fp".to_string(), json!(chat_fingerprint(then.into_iter())))]);
                    from.remove("raw_at");
                })
                .unwrap();
                if went_on {
                    db.append_message(&key, &stored("user", "said here")).unwrap();
                }
            }
            turns.push(("p3", "r3"));
            transcript(&file, &turns);
            assert_eq!(sync_chat(&state, &key).await, Ok(if went_on { 2 } else { 4 }));
            let want = if went_on { vec!["Why does", "r2", "said here", "p3", "r3"] } else { vec![asked[0], "r1", asked[1], "r2", "p3", "r3"] };
            assert_eq!(texts(&key), want);
            // And from there on as always.
            turns.push(("p4", "r4"));
            transcript(&file, &turns);
            assert_eq!(sync_chat(&state, &key).await, Ok(2));
            assert_eq!(texts(&key)[want.len()..], ["p4", "r4"]);
        }
        let _ = fs::remove_dir_all(root);
    }

    /// Nothing says when it was said there, and people say the same again.
    #[tokio::test]
    async fn what_is_new_in_a_chat_of_072_without_times_comes_whole() {
        let (state, _, root) = crate::ask_user::tests::state_with_chat();
        let texts = |key: &str| -> Vec<String> { state.db.lock().unwrap().get_messages(key).unwrap().into_iter().map(|m| m.content).collect() };
        // Prompts (">…") and answers; `lost`: with what 0.7.2 did not read.
        let write = |file: &Path, source: &str, said: &[&str], lost: bool| {
            let said: Vec<&str> = said.iter().copied().filter(|t| lost || *t != LOST).collect();
            if source == "grok" {
                let line = |(i, t): (usize, &&str)| match t.strip_prefix('>') {
                    Some(p) => json!({ "type": "user", "prompt_index": i, "content": [{ "type": "text", "text": p }] }),
                    None => json!({ "type": "assistant", "content": t }),
                };
                return write_records(file, &said.iter().enumerate().map(line).collect::<Vec<Value>>());
            }
            let message = |(i, t): (usize, &&str)| match t.strip_prefix('>') {
                Some(p) => json!({ "role": "user", "content": p, "aizen_user_turn_id": format!("t{i}") }),
                None => json!({ "role": "assistant", "content": t }),
            };
            fs::write(file, json!({ "version": 3, "messages": said.iter().enumerate().map(message).collect::<Vec<Value>>() }).to_string()).unwrap();
        };
        const LOST: &str = "><instructions>Refactor the parser.</instructions>";
        let cases: [&[&str]; 4] = [
            &[">p1", "r1"],
            &[">p1", "Done.", LOST, "Done."],
            // (Not answered yet; the second one is no harness's.)
            &[">p1", "r1", LOST, ">p2"],
            &[">p1", "r1", "><b>x</b> is not bold"],
        ];
        let next = ["><Button> does not react", "r2", ">tiếp tục", "Done."];
        for (i, (source, said)) in ["aizen", "grok"].into_iter().flat_map(|s| cases.map(|c| (s, c))).enumerate() {
            let case = format!("{source} {said:?}");
            let file = root.join(format!("{i}.jsonl"));
            write(&file, source, said, false);
            let key = crate::events::local_session_key(&import(&state, &ForeignSession { source, ..of_claude(&file) }).await.unwrap().chat_id);
            let mut want = texts(&key);
            {
                let db = state.db.lock().unwrap();
                db.update_metadata(&key, |m| {
                    assert!(m["imported_from"].as_object_mut().unwrap().remove("raw_at").is_some());
                })
                .unwrap();
                for (role, text) in [("user", "tiếp tục"), ("assistant", "Done.")] {
                    let here = StoredMessage { role: role.into(), content: text.into(), tool_calls: None, tool_call_id: None, name: None, media: None, created_at_ms: chrono::Utc::now().timestamp_millis(), unseen: None };
                    db.append_message(&key, &here).unwrap();
                    want.push(text.into());
                }
            }
            let mut all = said.to_vec();
            for new in [&next[..], &[">p4", "r4"]] {
                all.extend(new);
                write(&file, source, &all, true);
                assert_eq!(sync_chat(&state, &key).await, Ok(new.len()), "{case}");
                want.extend(new.iter().map(|t| t.trim_start_matches('>').to_string()));
                assert_eq!(texts(&key), want, "{case}");
            }
        }
        let _ = fs::remove_dir_all(root);
    }

    /// What it left out is there at the next look, and a chat that went on here gets what
    /// is new, once: also where Codex's answers around the lost prompt were one.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_chat_of_072_is_read_once_more() {
        // (What has been imported before is looked up in the index.)
        let _alone = ALONE.lock().unwrap_or_else(|p| p.into_inner());
        fs::create_dir_all(index_path().parent().unwrap()).unwrap();
        let (state, _, root) = crate::ask_user::tests::state_with_chat();
        let texts = |key: &str| -> Vec<String> { state.db.lock().unwrap().get_messages(key).unwrap().into_iter().map(|m| m.content).collect() };
        let begun = chrono::Utc::now().timestamp_millis() - 3_600_000;
        // One a minute: a prompt (">"), an answer ("<"), a call ("c") or its result ("r").
        let line = |source: &str, (i, (who, text)): (usize, &(char, &str))| {
            let message = |role: &str, content: Value| json!({ "type": role, "uuid": format!("{i}"), "message": { "role": role, "id": format!("m{i}"), "content": content } });
            let item = |payload: Value| json!({ "type": "response_item", "payload": payload });
            let mut v = match (source, *who) {
                ("claude", '>') => message("user", json!(text)),
                ("claude", '<') => message("assistant", json!([{ "type": "text", "text": text }])),
                ("claude", 'c') => message("assistant", json!([{ "type": "tool_use", "id": text, "name": "Read", "input": {} }])),
                ("claude", _) => message("user", json!([{ "type": "tool_result", "tool_use_id": text, "content": format!("result {text}") }])),
                (_, '>') => item(json!({ "type": "message", "role": "user", "content": [{ "type": "input_text", "text": text }] })),
                (_, '<') => item(json!({ "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": text }] })),
                (_, 'c') => item(json!({ "type": "function_call", "name": "shell", "arguments": "{}", "call_id": text })),
                _ => item(json!({ "type": "function_call_output", "call_id": text, "output": format!("result {text}") })),
            };
            v["timestamp"] = json!(begun + i as i64 * 60_000);
            v
        };
        // The file as it was a second after its last record; `lost`: with what 0.7.2 did not read.
        let write = |file: &Path, source: &str, said: &[(char, &str)], lost: bool| {
            let records: Vec<Value> = said.iter().enumerate().filter(|(_, (_, text))| lost || !text.starts_with("<instructions>")).map(|r| line(source, r)).collect();
            write_records(file, &records);
            let at = records.last().unwrap()["timestamp"].as_i64().unwrap() + 1_000;
            fs::File::options().write(true).open(file).unwrap().set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_millis(at as u64)).unwrap();
        };
        const LOST: (char, &str) = ('>', "<instructions>Refactor the parser.</instructions>");
        let cases: [&[(char, &str)]; 5] = [
            &[('>', "p1"), ('<', "r1"), ('c', "c1"), ('r', "c1"), ('<', "r2")],
            &[('>', "p1"), ('<', "r1"), LOST, ('<', "r2")],
            &[('>', "p1"), ('<', "r1"), LOST, ('c', "c1"), ('r', "c1"), ('<', "r2")],
            &[LOST, ('<', "r0"), ('>', "p1"), ('c', "c1"), ('r', "c1"), ('<', "r1")],
            // (Not answered yet.)
            &[('>', "p1"), ('<', "r1"), LOST, ('>', "p2")],
        ];
        let next = [('>', "p3"), ('c', "c3"), ('r', "c3"), ('<', "r3")];
        for (i, (source, said)) in ["claude", "codex"].into_iter().flat_map(|s| cases.map(|c| (s, c))).enumerate() {
            // It went on here or not; and there, before this version looked at it?
            for (k, (went_on, grown)) in [(true, true), (true, false), (false, false)].into_iter().enumerate() {
                let case = format!("{source} {said:?} {went_on} {grown}");
                let file = root.join(format!("{i}-{k}.jsonl"));
                write(&file, source, said, false);
                let found = ForeignSession { source, ..of_claude(&file) };
                let key = crate::events::local_session_key(&import(&state, &found).await.unwrap().chat_id);
                write(&file, source, said, true);
                {
                    let db = state.db.lock().unwrap();
                    db.update_metadata(&key, |m| {
                        let from = m["imported_from"].as_object_mut().unwrap();
                        assert!(from.remove("raw_at").is_some());
                        from.insert("size".into(), json!(stamp(&file).1));
                    })
                    .unwrap();
                    if went_on {
                        let here = StoredMessage { role: "user".into(), content: "said here".into(), tool_calls: None, tool_call_id: None, name: None, media: None, created_at_ms: chrono::Utc::now().timestamp_millis(), unseen: None };
                        db.append_message(&key, &here).unwrap();
                    }
                }
                let mut want = texts(&key);
                if !grown {
                    // Asked for by hand; the file is what it was.
                    let whole: Vec<String> = messages(&found).into_iter().map(|m| m.content).collect();
                    let added = if went_on { 0 } else { whole.len() - want.len() };
                    let again = import(&state, &found).await.unwrap();
                    assert_eq!((again.existed, again.added), (true, added), "{case}");
                    want = if went_on { want } else { whole };
                    assert_eq!((texts(&key), sync_chat(&state, &key).await), (want.clone(), Ok(0)), "{case}");
                }
                let all = [said, &next[..], &[('>', "p4"), ('<', "r4")]].concat();
                write(&file, source, &all[..said.len() + 4], true);
                assert_eq!(sync_chat(&state, &key).await, Ok(4), "{case}");
                want.extend(["p3", "", "result c3", "r3"].map(String::from));
                assert_eq!(texts(&key), want, "{case}");
                // And from there on as always.
                write(&file, source, &all, true);
                assert_eq!(sync_chat(&state, &key).await, Ok(2), "{case}");
                want.extend(["p4", "r4"].map(String::from));
                assert_eq!(texts(&key), want, "{case}");
            }
        }
        let _ = fs::remove_dir_all(root);
    }

    /// Wound back to before B, and C was asked instead; or to the very beginning.
    #[test]
    fn what_was_taken_back_in_claude_code_is_left_out() {
        let file = std::env::temp_dir().join(format!("puni-rewound-{}.jsonl", uuid::Uuid::new_v4().simple()));
        let said = |source: &str, records: &[Value]| {
            write_records(&file, records);
            repair(raw_messages(source, &file, "")).into_iter().map(|m| m.content).collect::<Vec<String>>()
        };
        let (a, b) = ([record("u1", None, "A"), record("a1", Some("u1"), "answer A")], [record("u2", Some("a1"), "B"), record("a2", Some("u2"), "answer B")]);
        let c = [record("u3", Some("a1"), "C"), record("a3", Some("u3"), "answer C")];
        let all = [&a[..], &b, &c].concat();
        for source in ["claude", "qoder"] {
            assert_eq!(said(source, &all), ["A", "answer A", "C", "answer C"], "{source}");
        }
        // Until something else is asked nobody can tell.
        assert_eq!(said("claude", &all[..4]), ["A", "answer A", "B", "answer B"]);
        // What came after the prompt that was taken back is gone with it.
        let more = [&a[..], &b, &[record("u4", Some("a2"), "B2"), record("a4", Some("u4"), "answer B2")], &c].concat();
        assert_eq!(said("claude", &more), ["A", "answer A", "C", "answer C"]);
        let anew = [&a[..], &[record("u9", None, "Z"), record("a9", Some("u9"), "answer Z")]].concat();
        assert_eq!(said("claude", &anew), ["Z", "answer Z"]);
        let _ = fs::remove_file(&file);
    }

    #[test]
    fn what_only_looks_taken_back_stays() {
        let with = |mut r: Value, more: Value| {
            for (k, v) in more.as_object().unwrap() {
                r[k] = v.clone();
            }
            r
        };
        let call = |id: &str, parent: &str, call: &str| with(record(id, Some(parent), ""), json!({ "message": { "role": "assistant", "id": "m-work", "content": [{ "type": "tool_use", "id": call, "name": "Read", "input": {} }] } }));
        let result = |id: &str, parent: &str, call: &str| with(record(id, Some(parent), ""), json!({ "message": { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": call, "content": format!("result {call}") }] } }));
        // Two calls of one answer: each result follows its own call.
        let work = [
            record("u1", None, "A"),
            call("a1", "u1", "t1"),
            call("a2", "a1", "t2"),
            result("u-r1", "a1", "t1"),
            result("u-r2", "a2", "t2"),
            with(record("a-side", Some("u-r2"), "a helper's words"), json!({ "isSidechain": true })),
            record("a3", Some("u-r2"), "answer A"),
        ];
        let rewound = [record("u2", Some("a3"), "B"), record("a4", Some("u2"), "answer B"), record("u3", Some("a3"), "C"), record("a5", Some("u3"), "answer C")];
        let compacted = |follows: Option<&str>| {
            let boundary = json!({ "type": "system", "subtype": "compact_boundary", "uuid": "b1", "parentUuid": null, "logicalParentUuid": follows });
            [boundary, with(record("u-sum", Some("b1"), "This session is being continued …"), json!({ "isCompactSummary": true })), record("u4", Some("u-sum"), "D"), record("a6", Some("u4"), "answer D")]
        };
        let said = |records: &[Value]| {
            let gone = taken_back(records);
            let kept: Vec<Value> = records.iter().enumerate().filter(|(i, _)| !gone.contains(i)).map(|(_, r)| r.clone()).collect();
            repair(parse_claude(&kept)).into_iter().map(|m| m.content).collect::<Vec<String>>()
        };
        let begins = ["A", "", "result t1", "result t2", "answer A"];
        let whole = |rest: &[&str]| begins.iter().chain(rest).map(|s| s.to_string()).collect::<Vec<_>>();

        assert_eq!(said(&work), whole(&[]));
        // The newest message is the result that came last, of the first call.
        let late = [&work[..3], &[work[4].clone(), work[3].clone()]].concat();
        assert_eq!(said(&late), ["A", "", "result t2", "result t1"]);
        assert_eq!(said(&[&work[..], &rewound].concat()), whole(&["C", "answer C"]));
        // What was said before a compaction is known by what that one follows.
        assert_eq!(said(&[&work[..], &rewound, &compacted(Some("a5"))].concat()), whole(&["C", "answer C", "D", "answer D"]));
        // Summed up from "answer A" on, or it is not said from where: nothing is lost.
        for follows in [Some("a3"), Some("gone"), None] {
            assert_eq!(said(&[&work[..], &rewound, &compacted(follows)].concat()), whole(&["B", "answer B", "C", "answer C", "D", "answer D"]), "{follows:?}");
        }
        // Records with an unknown parent, in a circle, or without any.
        let mut lost = rewound.clone();
        lost[2]["parentUuid"] = json!("gone");
        assert_eq!(said(&[&work[..], &lost].concat()), whole(&["B", "answer B", "C", "answer C"]));
        let mut circle = [&work[..], &rewound].concat();
        circle[0]["parentUuid"] = json!("a3");
        assert_eq!(said(&circle), whole(&["C", "answer C"]));
        let mut old = [&work[..], &rewound].concat();
        for r in &mut old {
            r.as_object_mut().unwrap().remove("parentUuid");
        }
        assert_eq!(said(&old), whole(&["B", "answer B", "C", "answer C"]));
        for r in &mut old {
            r.as_object_mut().unwrap().remove("uuid");
        }
        assert_eq!(said(&old), whole(&["B", "answer B", "C", "answer C"]));
        assert!(taken_back(&[]).is_empty());
    }

    /// A chat nobody wrote in here becomes what the conversation is now. One that
    /// went on here keeps every word, and gets what was said there instead of B.
    /// (These records have no times; with them see below.)
    #[tokio::test]
    async fn an_imported_chat_follows_a_conversation_that_was_wound_back() {
        let (state, _, root) = crate::ask_user::tests::state_with_chat();
        let texts = |key: &str| -> Vec<String> { state.db.lock().unwrap().get_messages(key).unwrap().into_iter().map(|m| m.content).collect() };
        let mut records = vec![record("u1", None, "A"), record("a1", Some("u1"), "answer A"), record("u2", Some("a1"), "B"), record("a2", Some("u2"), "answer B")];
        let (mut keys, files) = (Vec::new(), ["left.jsonl", "used.jsonl"].map(|f| root.join(f)));
        for file in &files {
            write_records(file, &records);
            keys.push(crate::events::local_session_key(&import(&state, &of_claude(file)).await.unwrap().chat_id));
        }
        let here = StoredMessage { role: "user".into(), content: "said here".into(), tool_calls: None, tool_call_id: None, name: None, media: None, created_at_ms: chrono::Utc::now().timestamp_millis(), unseen: None };
        state.db.lock().unwrap().append_message(&keys[1], &here).unwrap();

        records.extend([record("u3", Some("a1"), "C"), record("a3", Some("u3"), "answer C")]);
        files.iter().for_each(|f| write_records(f, &records));
        for (key, added) in keys.iter().zip([0, 2]) {
            assert_eq!(sync_chat(&state, key).await, Ok(added));
        }
        assert_eq!(texts(&keys[0]), ["A", "answer A", "C", "answer C"]);
        assert_eq!(texts(&keys[1]), ["A", "answer A", "B", "answer B", "said here", "C", "answer C"]);
        records.extend([record("u4", Some("a3"), "D"), record("a4", Some("u4"), "answer D")]);
        files.iter().for_each(|f| write_records(f, &records));
        for key in &keys {
            assert_eq!(sync_chat(&state, key).await, Ok(2));
        }
        assert_eq!(texts(&keys[0]), ["A", "answer A", "C", "answer C", "D", "answer D"]);
        assert_eq!(texts(&keys[1])[4..], ["said here", "C", "answer C", "D", "answer D"]);
        let _ = fs::remove_dir_all(root);
    }

    /// The chat went on here, and there the conversation was wound back to before B.
    /// The pass falls where it likes: while B is answered or behind it, while the new
    /// question is answered or behind it.
    #[tokio::test]
    async fn what_is_asked_after_a_rewind_comes_once_and_with_its_question() {
        let (state, _, root) = crate::ask_user::tests::state_with_chat();
        let texts = |key: &str| -> Vec<String> { state.db.lock().unwrap().get_messages(key).unwrap().into_iter().map(|m| m.content).collect() };
        let begun = chrono::Utc::now().timestamp_millis() - 3_600_000;
        let said = |minute: i64, id: &str, parent: Option<&str>, text: &str| {
            let mut r = record(id, parent, text);
            r["timestamp"] = json!(begun + minute * 60_000);
            r
        };
        // The file as it was a second after its last record.
        let write = |file: &Path, records: &[Value]| {
            write_records(file, records);
            let at = records.last().unwrap()["timestamp"].as_i64().unwrap() + 1_000;
            fs::File::options().write(true).open(file).unwrap().set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_millis(at as u64)).unwrap();
        };
        let old = [said(0, "u1", None, "A"), said(1, "a1", Some("u1"), "answer A"), said(2, "u2", Some("a1"), "B"), said(3, "a2", Some("u2"), "answer B")];
        let here = StoredMessage { role: "user".into(), content: "said here".into(), tool_calls: None, tool_call_id: None, name: None, media: None, created_at_ms: chrono::Utc::now().timestamp_millis(), unseen: None };
        // The records there are at the import and at each pass. 0.7.2 kept no time of
        // the last message.
        let cases: [(&str, bool, usize, &[usize]); 9] = [
            ("claude", false, 4, &[6]),
            ("claude", false, 4, &[5, 6]),
            ("claude", false, 3, &[6]),
            ("claude", false, 3, &[5, 6]),
            ("claude", false, 3, &[4, 6]),
            ("claude", true, 4, &[6]),
            ("claude", true, 4, &[5, 6]),
            ("qoder", false, 4, &[6]),
            ("qoder", false, 3, &[5, 6]),
        ];
        for (i, (source, by_072, first, passes)) in cases.into_iter().enumerate() {
            // Something else, or the same once more (of which 0.7.2 kept nothing that
            // tells it from the first time).
            for (k, asked) in ["C", "B"].into_iter().enumerate().take(if by_072 { 1 } else { 2 }) {
                let case = format!("{source} {by_072} {first} {passes:?} {asked}");
                let file = root.join(format!("{i}-{k}.jsonl"));
                let all = [&old[..], &[said(4, "u3", Some("a1"), asked), said(5, "a3", Some("u3"), "answer C"), said(6, "u4", Some("a3"), "D"), said(7, "a4", Some("u4"), "answer D")]].concat();
                write(&file, &all[..first]);
                let key = crate::events::local_session_key(&import(&state, &ForeignSession { source, ..of_claude(&file) }).await.unwrap().chat_id);
                let mut want = texts(&key);
                assert_eq!(want.len(), first, "{case}");
                {
                    let db = state.db.lock().unwrap();
                    db.append_message(&key, &here).unwrap();
                    if by_072 {
                        db.update_metadata(&key, |m| {
                            assert!(m["imported_from"].as_object_mut().unwrap().remove("raw_at").is_some());
                        })
                        .unwrap();
                    }
                }
                want.push("said here".into());
                want.extend(passes.contains(&4).then(|| "answer B".to_string()));
                want.extend([asked, "answer C"].map(String::from));
                for n in passes {
                    write(&file, &all[..*n]);
                    sync_chat(&state, &key).await.unwrap();
                }
                assert_eq!(texts(&key), want, "{case}");
                // And from there on as always.
                write(&file, &all);
                assert_eq!(sync_chat(&state, &key).await, Ok(2), "{case}");
                want.extend(["D", "answer D"].map(String::from));
                assert_eq!(texts(&key), want, "{case}");
            }
        }

        // What 0.7.2 had read of a conversation wound back before that was counted
        // with the part taken back: it has it all, and gets only what is new.
        let file = root.join("before.jsonl");
        let mut all = [&old[..], &[said(4, "u3", Some("a2"), "C"), said(5, "a3", Some("u3"), "answer C")]].concat();
        write(&file, &all);
        let key = crate::events::local_session_key(&import(&state, &of_claude(&file)).await.unwrap().chat_id);
        {
            let db = state.db.lock().unwrap();
            db.append_message(&key, &here).unwrap();
            db.update_metadata(&key, |m| {
                m["imported_from"].as_object_mut().unwrap().remove("raw_at");
            })
            .unwrap();
        }
        all[4]["parentUuid"] = json!("a1");
        all.extend([said(6, "u4", Some("a3"), "D"), said(7, "a4", Some("u4"), "answer D")]);
        write(&file, &all);
        assert_eq!(sync_chat(&state, &key).await, Ok(2));
        assert_eq!(texts(&key), ["A", "answer A", "B", "answer B", "C", "answer C", "said here", "D", "answer D"]);
        let _ = fs::remove_dir_all(root);
    }

    /// What was read then, what stands there now ("?A" asks), and where what is new begins.
    #[test]
    fn what_is_new_begins_behind_the_last_common_turn() {
        let said = |all: &str| all.split(' ').map(|t| Msg::text(if t.starts_with('?') { "user" } else { "assistant" }, t.into())).collect::<Vec<Msg>>();
        let found = |then: &[Msg], now: &[Msg], until: Option<i64>| {
            let had = turns(then);
            let had: Vec<&str> = had.iter().map(|(_, mark)| mark.as_str()).collect();
            behind_the_known(now, &turns(now), &had, until)
        };
        for (then, now, want) in [
            ("?A a ?B b", "?A a ?C c", Some(2)),
            ("?A a ?B b ?C c", "?A a ?D d ?E e", Some(2)),
            // Only taken back.
            ("?A a ?B b", "?A a", Some(2)),
            // A tool's result in an old answer was cleared.
            ("?A a ?B b", "?A cleared ?B b ?C c", Some(4)),
            // Its beginning was summed up, or what stood behind it.
            ("?A a ?B b", "?S s ?B b ?C c", Some(4)),
            ("?A a ?B b ?C c", "?A a ?C c ?D d", Some(4)),
            ("?A a ?B b", "?X x ?Y y", None),
        ] {
            assert_eq!(found(&said(then), &said(now), None), want, "{then} -> {now}");
        }
        // With times: the same question once more, a sum in front that was written just
        // now, all of it written anew, and the rest of an answer.
        let at = |all: &str, times: &[i64]| said(all).into_iter().zip(times).map(|(m, at)| Msg { at: *at, ..m }).collect::<Vec<Msg>>();
        let then = at("?A a ?B b", &[1, 2, 3, 4]);
        let timed: [(&str, &[i64], usize); 5] = [
            ("?A a ?B other", &[1, 2, 5, 6], 2),
            ("?S s ?B b ?C c", &[7, 7, 3, 4, 8, 9], 4),
            ("?A a ?B b ?C c", &[11, 12, 13, 14, 15, 16], 4),
            ("?A changed ?B b more ?C c", &[1, 2, 3, 4, 5, 6, 7], 4),
            ("?A a", &[1, 2], 2),
        ];
        for (now, times, want) in timed {
            assert_eq!(found(&then, &at(now, times), Some(4)), Some(want), "{now}");
        }
    }

    /// As in Codex (`thread_rolled_back`), with times and without: B was taken back and C
    /// asked instead. The pass falls where it likes.
    #[tokio::test]
    async fn after_a_rewind_whole_turns_come_in() {
        let (state, _, root) = crate::ask_user::tests::state_with_chat();
        let texts = |key: &str| -> Vec<String> { state.db.lock().unwrap().get_messages(key).unwrap().into_iter().map(|m| m.content).collect() };
        // The questions in the thread, and "-" for a line of PUNI's own.
        let shown = |key: &str| -> Vec<String> {
            let (events, _, _) = state.db.lock().unwrap().get_thread_events(key, 1000).unwrap();
            let of = |e: &Value| if e["kind"] == "notice" { Some("-".to_string()) } else { (e["event"] == "user_message").then(|| e["text"].as_str().unwrap().to_string()) };
            events.iter().filter_map(of).collect()
        };
        let begun = chrono::Utc::now().timestamp_millis() - 3_600_000;
        let said = |role: &str, text: &str| json!({ "type": "response_item", "payload": { "type": "message", "role": role, "content": [{ "type": if role == "user" { "input_text" } else { "output_text" }, "text": text }] } });
        let turn = |q: &str| [said("user", q), said("assistant", &format!("answer {q}"))];
        let undo = [json!({ "type": "event_msg", "payload": { "type": "thread_rolled_back", "num_turns": 1 } })];
        let all = [&turn("A")[..], &turn("B"), &undo, &turn("C"), &turn("D"), &turn("E")].concat();
        let passes: [&[usize]; 4] = [&[7], &[5, 7], &[6, 7], &[5, 6, 7]];
        for (timed, (k, passes)) in [true, false].into_iter().flat_map(|t| passes.iter().enumerate().map(move |p| (t, p))) {
            let case = format!("{timed} {passes:?}");
            let file = root.join(format!("{timed}-{k}.jsonl"));
            let write = |n: usize| {
                let mut records = all[..n].to_vec();
                if timed {
                    records.iter_mut().enumerate().for_each(|(i, r)| r["timestamp"] = json!(begun + i as i64 * 1_000));
                }
                write_records(&file, &records);
            };
            write(4);
            let key = crate::events::local_session_key(&import(&state, &ForeignSession { source: "codex", ..of_claude(&file) }).await.unwrap().chat_id);
            let here = StoredMessage { role: "user".into(), content: "said here".into(), tool_calls: None, tool_call_id: None, name: None, media: None, created_at_ms: chrono::Utc::now().timestamp_millis(), unseen: None };
            state.db.lock().unwrap().append_message(&key, &here).unwrap();
            let mut want: Vec<String> = ["A", "answer A", "B", "answer B", "said here"].map(String::from).to_vec();
            for n in *passes {
                // (C waits for its answer.)
                assert_eq!(texts(&key), want, "{case}");
                write(*n);
                sync_chat(&state, &key).await.unwrap();
            }
            want.extend(["C", "answer C"].map(String::from));
            assert_eq!(texts(&key), want, "{case}");
            write(9);
            assert_eq!(sync_chat(&state, &key).await, Ok(2), "{case}");
            want.extend(["D", "answer D"].map(String::from));

            // E is stopped there: without the end of an answer it comes after a while.
            write(10);
            assert_eq!((sync_chat(&state, &key).await, texts(&key)), (Ok(0), want.clone()), "{case}");
            assert_eq!(sync_chat(&state, &key).await, Ok(0), "{case}");
            fs::File::options().write(true).open(&file).unwrap().set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(1_200)).unwrap();
            state.db.lock().unwrap().update_metadata(&key, |m| m["imported_from"]["mtime"] = json!(stamp(&file).0)).unwrap();
            assert_eq!(sync_chat(&state, &key).await, Ok(1), "{case}");
            write(11);
            assert_eq!(sync_chat(&state, &key).await, Ok(1), "{case}");
            want.extend(["E", "answer E"].map(String::from));
            assert_eq!(texts(&key), want, "{case}");
            assert_eq!(shown(&key), ["A", "B", "-", "C", "D", "E"], "{case}");
        }

        // Nothing of what was read is left: that is said, once, and nothing is added
        // but what is asked from then on.
        let file = root.join("other.jsonl");
        write_records(&file, &[turn("A"), turn("B")].concat());
        let key = crate::events::local_session_key(&import(&state, &ForeignSession { source: "codex", ..of_claude(&file) }).await.unwrap().chat_id);
        let here = StoredMessage { role: "user".into(), content: "said here".into(), tool_calls: None, tool_call_id: None, name: None, media: None, created_at_ms: chrono::Utc::now().timestamp_millis(), unseen: None };
        state.db.lock().unwrap().append_message(&key, &here).unwrap();
        let mut records = [turn("X"), turn("Y"), turn("Z")].concat();
        let last = records.pop().unwrap();
        for _ in 0..2 {
            write_records(&file, &records);
            assert_eq!(sync_chat(&state, &key).await, Ok(0));
        }
        assert_eq!((texts(&key).len(), shown(&key)), (5, ["A", "B", "-"].map(String::from).to_vec()));
        records.push(last);
        write_records(&file, &records);
        assert_eq!(sync_chat(&state, &key).await, Ok(2));
        assert_eq!((&texts(&key)[4..], &shown(&key)[2..]), (&["said here", "Z", "answer Z"].map(String::from)[..], &["-", "Z"].map(String::from)[..]));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn claude_lines_merge_and_results_follow_calls() {
        let lines: Vec<Value> = [
            json!({"type":"user","uuid":"u1","cwd":"C:/p","message":{"role":"user","content":"<command-name>/x</command-name>fix the parser"}}),
            json!({"type":"assistant","uuid":"a1","message":{"id":"m1","role":"assistant","content":[{"type":"text","text":"Looking."}]}}),
            json!({"type":"assistant","uuid":"a2","message":{"id":"m1","role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Read","input":{"file_path":"a.rs"}}]}}),
            json!({"type":"assistant","uuid":"a3","message":{"id":"m1","role":"assistant","content":[{"type":"tool_use","id":"t2","name":"Grep","input":{"pattern":"x"}}]}}),
            json!({"type":"user","uuid":"u2","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"fn a"},{"type":"tool_result","tool_use_id":"t2","content":"x","is_error":true}]}}),
            json!({"type":"user","uuid":"u2","message":{"role":"user","content":"duplicate line"}}),
            json!({"type":"assistant","uuid":"a4","isSidechain":true,"message":{"id":"m9","role":"assistant","content":[{"type":"text","text":"side"}]}}),
            json!({"type":"assistant","uuid":"a5","message":{"id":"m2","role":"assistant","content":[{"type":"text","text":"Done."}]}}),
        ]
        .into();
        let m = repair(parse_claude(&lines));
        let roles: Vec<&str> = m.iter().map(|x| x.role.as_str()).collect();
        assert_eq!(roles, ["user", "assistant", "tool", "tool", "assistant"]);
        assert_eq!(m[0].content, "fix the parser");
        assert_eq!(m[1].content, "Looking.");
        assert_eq!(m[1].calls.len(), 2);
        assert_eq!(m[3].content, "Error: x");
        assert_eq!(m[3].name.as_deref(), Some("Grep"));
    }

    #[test]
    fn codex_items_and_repair() {
        let lines: Vec<Value> = [
            json!({"type":"session_meta","payload":{"cwd":"C:/p"}}),
            json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>x</environment_context>"}]}}),
            json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"add a test"}]}}),
            json!({"type":"response_item","payload":{"type":"function_call","call_id":"c1","name":"shell","arguments":"{\"command\":[\"ls\"]}"}}),
            json!({"type":"response_item","payload":{"type":"custom_tool_call","call_id":"c2","name":"apply_patch","input":"*** Begin Patch"}}),
            json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"c1","output":"a.rs"}}),
            json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Added."}]}}),
            json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"zz","output":"orphan"}}),
        ]
        .into();
        let m = repair(codex::parse(&lines));
        let roles: Vec<&str> = m.iter().map(|x| x.role.as_str()).collect();
        assert_eq!(roles, ["user", "assistant", "tool", "tool", "assistant"]);
        assert_eq!(m[1].calls[1].2, r#"{"input":"*** Begin Patch"}"#);
        // c2 had no result: the placeholder sits right after c1's result.
        assert_eq!((m[3].call_id.as_deref(), m[3].content.as_str()), (Some("c2"), NO_RESULT));
    }

    #[test]
    fn duplicate_ids_are_renamed() {
        let mut a1 = Msg::text("assistant", String::new());
        a1.calls.push(("x".into(), "t".into(), "{}".into()));
        let a2 = a1.clone();
        let m = repair(vec![Msg::text("user", "hi".into()), a1, Msg::tool("x".into(), None, "1".into()), a2, Msg::tool("x".into(), None, "2".into())]);
        assert_eq!(m[2].call_id.as_deref(), Some("x"));
        assert_eq!(m[3].calls[0].0, "imported_call_1");
        assert_eq!((m[4].call_id.as_deref(), m[4].content.as_str()), (Some("imported_call_1"), "2"));
        assert_eq!(subject("<task-notification>\n<task-id>x</task-id>\n</task-notification>"), "");
        assert_eq!(subject("<bash-input>ls</bash-input> fix it\nmore"), "fix it");
        assert_eq!(subject("<command-message>goal</command-message>\n<command-name>/goal</command-name>\n<command-args>ship it</command-args>"), "/goal ship it");
        // A chat that began with a slash command keeps it as what was typed.
        let lines = vec![
            json!({"type":"user","uuid":"u1","message":{"role":"user","content":"<command-message>goal</command-message>\n<command-name>/goal</command-name>\n<command-args>ship it</command-args>"}}),
            json!({"type":"assistant","uuid":"a1","message":{"id":"m1","role":"assistant","content":[{"type":"text","text":"On it."}]}}),
        ];
        let m = repair(parse_claude(&lines));
        assert_eq!((m.len(), m[0].content.as_str()), (2, "/goal ship it"));
        assert!(belongs("C:\\Proj\\sub", "c:/proj") && !belongs("C:/projX", "C:/proj") && !belongs("C:/", "C:/proj"));
    }
}
