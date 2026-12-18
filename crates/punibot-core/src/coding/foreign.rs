//! Importing conversations recorded by other coding CLIs (Claude Code and
//! Codex), so a chat started there can be continued here. Ported from aizen's
//! `foreign_session.rs` with its known gaps fixed: Claude lines that belong to
//! one API message are merged, every `tool_result` part is kept, Codex
//! `custom_tool_call.input` is read, and an unanswered call gets its
//! placeholder result right after it, not at the end of the history.

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use crate::db::StoredMessage;
use crate::state::{AppState, WorkspaceScope};

/// One conversation found on disk.
#[derive(Debug, Clone)]
pub struct ForeignSession {
    /// "claude" or "codex".
    pub source: &'static str,
    pub path: PathBuf,
    pub cwd: String,
    pub title: String,
    pub turns: usize,
    pub modified_ms: i64,
}

impl ForeignSession {
    pub fn source_label(&self) -> &'static str {
        match self.source {
            "claude" => "Claude Code",
            _ => "Codex",
        }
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
}

impl Msg {
    fn text(role: &str, content: String) -> Self {
        Self { role: role.into(), content, calls: Vec::new(), call_id: None, name: None }
    }
    fn tool(id: String, name: Option<String>, content: String) -> Self {
        Self { role: "tool".into(), content, calls: Vec::new(), call_id: Some(id), name }
    }
}

const NO_RESULT: &str = "(no result recorded; imported from another CLI's transcript)";
/// Longest tool result kept from an imported transcript.
const MAX_TOOL_CHARS: usize = 4000;

fn home() -> PathBuf {
    std::env::var_os("PUNIBOT_FOREIGN_HOME").map(PathBuf::from).or_else(dirs::home_dir).unwrap_or_default()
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

/// Strips harness envelopes (`<system-reminder>`, `<command-name>` …) from a prompt.
pub fn strip_envelopes(text: &str) -> String {
    const TAGS: &[&str] = &[
        "local-command-caveat",
        "local-command-stdout",
        "local-command-stderr",
        "command-name",
        "command-message",
        "command-args",
        "environment_context",
        "system-reminder",
        "user-prompt-submit-hook",
        "user_instructions",
        "instructions",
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
    let mut s = text.to_string();
    for tag in TAGS {
        let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
        while let Some(start) = s.find(&open) {
            match s[start..].find(&close) {
                Some(end) => s.replace_range(start..start + end + close.len(), ""),
                None => s.truncate(start),
            }
        }
    }
    s.trim().to_string()
}

/// The first line a person typed, for a title: not harness text, not a
/// leftover tag, not a compaction summary.
fn subject(text: &str) -> String {
    // A slash command typed in the other CLI: "/name args".
    let tag = |name: &str| text.split_once(&format!("<{name}>")).and_then(|(_, r)| r.split_once(&format!("</{name}>"))).map(|(v, _)| v.trim().to_string());
    if let (Some(cmd), Some(args)) = (tag("command-name"), tag("command-args")) {
        let line = format!("{cmd} {args}");
        return line.trim().chars().take(80).collect();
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

fn read_lines(path: &Path, max_bytes: Option<u64>) -> Vec<Value> {
    let Ok(f) = fs::File::open(path) else { return Vec::new() };
    let reader: Box<dyn Read> = match max_bytes {
        Some(n) => Box::new(f.take(n)),
        None => Box::new(f),
    };
    BufReader::new(reader).lines().map_while(Result::ok).filter_map(|l| serde_json::from_str(l.trim()).ok()).collect()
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

fn claude_summary(path: &Path) -> Option<ForeignSession> {
    let lines = read_lines(path, None);
    let mut cwd = String::new();
    let mut title = String::new();
    let mut turns = 0;
    for v in &lines {
        if v.get("isSidechain").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        if cwd.is_empty() {
            if let Some(c) = v.get("cwd").and_then(Value::as_str) {
                cwd = c.to_string();
            }
        }
        match v.get("type").and_then(Value::as_str) {
            Some("assistant") => turns += 1,
            Some("user") if v.get("isMeta").and_then(Value::as_bool) != Some(true) => {
                let text = v.pointer("/message/content").map(content_text).unwrap_or_default();
                let s = subject(&text);
                if !s.is_empty() {
                    turns += 1;
                    if title.is_empty() {
                        title = s;
                    }
                }
            }
            Some("summary") if title.is_empty() => {
                if let Some(s) = v.get("summary").and_then(Value::as_str) {
                    title = s.chars().take(80).collect();
                }
            }
            _ => {}
        }
    }
    (turns > 0).then(|| ForeignSession { source: "claude", path: path.to_path_buf(), cwd, title, turns, modified_ms: modified_ms(path) })
}

pub fn parse_claude(lines: &[Value]) -> Vec<Msg> {
    let mut out: Vec<Msg> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    // message.id of the assistant message `out.last()` was built from.
    let mut last_assistant_id: Option<String> = None;
    let mut call_names: HashMap<String, String> = HashMap::new();
    for v in lines {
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
                if v.get("isMeta").and_then(Value::as_bool) == Some(true) {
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
                    let text = strip_envelopes(&texts.join("\n"));
                    if !text.is_empty() {
                        out.push(Msg::text("user", text));
                    }
                } else {
                    let text = strip_envelopes(&content_text(&content));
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
    out
}

// ---------------------------------------------------------------------------
// Codex: ~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl

fn codex_summary(path: &Path) -> Option<ForeignSession> {
    let head = read_lines(path, Some(64 * 1024));
    let cwd = head.iter().find(|v| v.get("type").and_then(Value::as_str) == Some("session_meta")).and_then(|v| v.pointer("/payload/cwd")).and_then(Value::as_str).unwrap_or("").to_string();
    let msgs = parse_codex(&read_lines(path, None));
    let title = msgs.iter().find(|m| m.role == "user").map(|m| subject(&m.content)).unwrap_or_default();
    let turns = msgs.iter().filter(|m| m.role == "user" || (m.role == "assistant" && !m.content.is_empty())).count();
    (turns > 0).then(|| ForeignSession { source: "codex", path: path.to_path_buf(), cwd, title, turns, modified_ms: modified_ms(path) })
}

pub fn parse_codex(lines: &[Value]) -> Vec<Msg> {
    let mut out: Vec<Msg> = Vec::new();
    let mut names: HashMap<String, String> = HashMap::new();
    for v in lines {
        if v.get("type").and_then(Value::as_str) != Some("response_item") {
            continue;
        }
        let Some(p) = v.get("payload") else { continue };
        match p.get("type").and_then(Value::as_str) {
            Some("message") => {
                let role = p.get("role").and_then(Value::as_str).unwrap_or("");
                if !matches!(role, "user" | "assistant") {
                    continue;
                }
                let mut text = p.get("content").map(content_text).unwrap_or_default();
                if role == "user" {
                    text = strip_envelopes(&text);
                    // Codex sends AGENTS.md as a user message.
                    if text.starts_with("# AGENTS.md instructions") {
                        continue;
                    }
                }
                if !text.trim().is_empty() {
                    out.push(Msg::text(role, text));
                }
            }
            Some(kind @ ("function_call" | "custom_tool_call" | "local_shell_call")) => {
                let id = p.get("call_id").or_else(|| p.get("id")).and_then(Value::as_str).unwrap_or("").to_string();
                let name = p.get("name").and_then(Value::as_str).unwrap_or(if kind == "local_shell_call" { "shell" } else { "tool" }).to_string();
                let args = match kind {
                    "function_call" => p.get("arguments").and_then(Value::as_str).unwrap_or("{}").to_string(),
                    "custom_tool_call" => json!({ "input": p.get("input").and_then(Value::as_str).unwrap_or("") }).to_string(),
                    _ => p.get("action").cloned().unwrap_or(json!({})).to_string(),
                };
                names.insert(id.clone(), name.clone());
                match out.last_mut() {
                    Some(m) if m.role == "assistant" => m.calls.push((id, name, args)),
                    _ => {
                        let mut m = Msg::text("assistant", String::new());
                        m.calls.push((id, name, args));
                        out.push(m);
                    }
                }
            }
            Some("function_call_output" | "custom_tool_call_output") => {
                let id = p.get("call_id").and_then(Value::as_str).unwrap_or("").to_string();
                let output = match p.get("output") {
                    Some(Value::String(s)) => s.clone(),
                    Some(o) => o.get("content").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| o.to_string()),
                    None => String::new(),
                };
                let name = names.get(&id).cloned();
                out.push(Msg::tool(id, name, clip(&output)));
            }
            _ => {}
        }
    }
    out
}

/// Makes an imported history valid for providers: duplicate call ids are
/// renamed, results without a call before them are dropped, and calls left
/// without a result get a placeholder right after their own results.
pub fn repair(msgs: Vec<Msg>) -> Vec<Msg> {
    let mut out: Vec<Msg> = Vec::new();
    let mut used: HashSet<String> = HashSet::new();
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
    while out.first().is_some_and(|m| m.role != "user") {
        out.remove(0);
    }
    out
}

/// Conversations of both CLIs, newest first. With `project`, only those
/// recorded in that folder or below it.
pub fn list(project: Option<&str>, limit: usize) -> Vec<ForeignSession> {
    let base = home();
    let mut files: Vec<(PathBuf, &'static str)> = Vec::new();
    if let Ok(dirs) = fs::read_dir(base.join(".claude").join("projects")) {
        for d in dirs.flatten() {
            if let Ok(entries) = fs::read_dir(d.path()) {
                for e in entries.flatten() {
                    let p = e.path();
                    if p.extension().and_then(|x| x.to_str()) == Some("jsonl") {
                        files.push((p, "claude"));
                    }
                }
            }
        }
    }
    for e in walkdir::WalkDir::new(base.join(".codex").join("sessions")).max_depth(4).into_iter().flatten() {
        let name = e.file_name().to_string_lossy();
        if e.file_type().is_file() && name.starts_with("rollout-") && name.ends_with(".jsonl") {
            files.push((e.path().to_path_buf(), "codex"));
        }
    }
    files.sort_by_key(|(p, _)| std::cmp::Reverse(modified_ms(p)));
    let mut out = Vec::new();
    for (p, source) in files {
        if out.len() >= limit {
            break;
        }
        let s = if source == "claude" { claude_summary(&p) } else { codex_summary(&p) };
        let Some(s) = s else { continue };
        if project.is_some_and(|proj| !belongs(&s.cwd, proj)) {
            continue;
        }
        out.push(s);
    }
    out
}

/// The messages of a transcript, repaired.
pub fn messages(s: &ForeignSession) -> Vec<Msg> {
    let lines = read_lines(&s.path, None);
    repair(if s.source == "claude" { parse_claude(&lines) } else { parse_codex(&lines) })
}

/// Imports a transcript as a new local chat and returns its chat id.
pub async fn import(state: &AppState, s: &ForeignSession) -> Result<String, String> {
    let msgs = messages(s);
    if msgs.is_empty() {
        return Err("The conversation has no messages to import.".into());
    }
    let cfg = state.config.read().await.clone();
    let cwd = if !s.cwd.is_empty() && Path::new(&s.cwd).is_dir() { s.cwd.clone() } else { cfg.agents.defaults.workspace.clone() };
    let scope = WorkspaceScope::new(&cwd, cfg.tools.restrict_to_workspace);
    let chat_id = uuid::Uuid::new_v4().to_string();
    let key = crate::events::local_session_key(&chat_id);
    let base_ms = chrono::Utc::now().timestamp_millis() - msgs.len() as i64;
    let title = format!("{}: {}", s.source_label(), if s.title.is_empty() { "imported chat" } else { &s.title });
    write_import(state, &key, &scope, &title, s, &msgs, base_ms)?;
    state.broadcast_all(&json!({ "event": "sessions_changed" })).await;
    Ok(chat_id)
}

/// Stores the imported messages and the thread events the GUI shows.
fn write_import(state: &AppState, key: &str, scope: &WorkspaceScope, title: &str, s: &ForeignSession, msgs: &[Msg], base_ms: i64) -> Result<(), String> {
    let db = state.db.lock().unwrap();
    db.ensure_session(key, Some(scope), None).map_err(|e| e.to_string())?;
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
    let mut open_turn = false;
    for (i, m) in msgs.iter().enumerate() {
        let at = base_ms + i as i64;
        let tool_calls = (!m.calls.is_empty()).then(|| {
            Value::Array(m.calls.iter().map(|(id, name, args)| json!({ "id": id, "type": "function", "function": { "name": name, "arguments": args } })).collect())
        });
        db.append_message(
            key,
            &StoredMessage { role: m.role.clone(), content: m.content.clone(), tool_calls, tool_call_id: m.call_id.clone(), name: m.name.clone(), media: None, created_at_ms: at },
        )
        .map_err(|e| e.to_string())?;
        match m.role.as_str() {
            "user" => {
                if open_turn {
                    ev(&db, &turn_id, json!({ "event": "turn_end", "turn_phase": "complete", "outcome": "completed" }), at);
                }
                turn_id = uuid::Uuid::new_v4().simple().to_string();
                open_turn = true;
                ev(&db, &turn_id, json!({ "event": "user_message", "turn_phase": "user", "text": m.content, "origin": "user" }), at);
            }
            "assistant" => {
                if !m.content.trim().is_empty() {
                    ev(&db, &turn_id, json!({ "event": "stream_end", "turn_phase": "answer", "stream_id": format!("imp_{i}"), "text": m.content, "resuming": !m.calls.is_empty() }), at);
                }
                for (_, name, args) in &m.calls {
                    let hint = crate::tools::format_tool_hint(name, args, 80);
                    ev(&db, &turn_id, json!({ "event": "message", "turn_phase": "activity", "kind": "tool_hint", "text": hint, "tool_events": [{ "name": name, "status": "done" }] }), at);
                }
            }
            _ => {}
        }
    }
    if open_turn {
        ev(&db, &turn_id, json!({ "event": "turn_end", "turn_phase": "complete", "outcome": "completed" }), base_ms + msgs.len() as i64);
    }
    let preview: String = msgs.iter().rev().find(|m| m.role == "assistant" && !m.content.trim().is_empty()).map(|m| m.content.chars().take(120).collect()).unwrap_or_default();
    db.set_title_and_preview(key, Some(title), Some(&preview), chrono::Utc::now().timestamp_millis()).map_err(|e| e.to_string())?;
    let _ = db.update_metadata(key, |meta| {
        meta.insert("imported_from".into(), json!({ "source": s.source, "path": s.path.to_string_lossy() }));
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let m = repair(parse_codex(&lines));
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
        assert!(belongs("C:\\Proj\\sub", "c:/proj") && !belongs("C:/projX", "C:/proj") && !belongs("C:/", "C:/proj"));
    }
}
