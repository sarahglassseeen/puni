//! Qwen Code (`~/.qwen/projects/<folder>/chats/<session>.jsonl`) and Gemini
//! CLI (`~/.gemini/tmp/<hash>/chats/session-*.json`), which both keep the
//! model's messages as Gemini `parts` (`text`, `thought`, `functionCall`,
//! `functionResponse`, `inlineData`).
//!
//! Qwen Code writes one record per line, each with `uuid`, `parentUuid`,
//! `timestamp`, `cwd` and a `type`: `user`, `assistant` (`message.role` is
//! "model"), `tool_result` (a `functionResponse` part plus `toolCallResult`
//! with `status`) and `system` with a `subtype` (`ui_telemetry`,
//! `slash_command`, `chat_compression`, `at_command`). A slash command that
//! sends a prompt (`/init`) is followed, within milliseconds, by a `user`
//! record holding the whole expanded prompt: it reads as the command typed.
//!
//! Gemini CLI keeps one JSON document per conversation, `{sessionId,
//! projectHash, startTime, lastUpdated, messages}`, the messages typed `user`,
//! `gemini`, `info`, `error` or `warning`; a `gemini` message carries its tool
//! calls with their results (`toolCalls: [{id, name, args, result, status}]`).
//! Its folder name is a hash of the project folder, so the working folder is
//! known only where a `.project_root` file lies beside `chats` (newer builds).
//! Gemini CLI was not installed on the computer this was written on: its
//! format comes from its source, and a `.jsonl` variant is read leniently.
//!
//! Neither keeps an index, so what a listing needs (folder, title, turns) is
//! remembered per file from the last time it was read, while the file is
//! unchanged; a file not read yet is read when the listing reaches it.

use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use super::{clip, count_turns, files_in, first_subject, read_json, read_lines, stamp, strip_envelopes, subdirs, Candidate, Msg};

/// The marker after which Gemini's `@path` expansion puts the files it read.
const REFERENCED: &str = "--- Content from referenced files ---";
/// What Gemini's "next speaker" check sends when the model should go on.
const CONTINUE: &str = "Please continue.";
/// How soon after a slash command the prompt it sent is recorded (ms).
const COMMAND_PROMPT_MS: i64 = 2_000;

// ---------------------------------------------------------------------------
// What a listing remembers of a file it read.

#[derive(Clone)]
struct Known {
    stamp: (i64, u64),
    cwd: String,
    title: String,
    turns: usize,
}

fn known_map() -> &'static Mutex<HashMap<PathBuf, Known>> {
    static MAP: OnceLock<Mutex<HashMap<PathBuf, Known>>> = OnceLock::new();
    MAP.get_or_init(Default::default)
}

/// What the last read of a transcript found, while the file is unchanged.
fn known(path: &Path) -> Option<Known> {
    let now = stamp(path);
    known_map().lock().unwrap_or_else(|p| p.into_inner()).get(path).filter(|k| k.stamp == now).cloned()
}

/// Remembers what a read found; `at` is the file's stamp before it was read,
/// so a file that grew meanwhile is read again next time.
fn remember(path: &Path, at: (i64, u64), cwd: String, msgs: &[Msg]) {
    let k = Known { stamp: at, cwd, title: first_subject(msgs), turns: count_turns(msgs) };
    known_map().lock().unwrap_or_else(|p| p.into_inner()).insert(path.to_path_buf(), k);
}

// ---------------------------------------------------------------------------
// Gemini parts, shared by both.

/// The parts of a Gemini `content` (`PartListUnion`): a list, one part, or a
/// bare string (read as a text part).
fn part_list(content: &Value) -> Vec<&Value> {
    match content {
        Value::Array(a) => a.iter().collect(),
        Value::Null => Vec::new(),
        v => vec![v],
    }
}

/// The text of a part that is not a thought.
fn part_text(p: &Value) -> Option<&str> {
    match p {
        Value::String(s) => Some(s),
        Value::Object(_) if p.get("thought").and_then(Value::as_bool) != Some(true) => p.get("text").and_then(Value::as_str),
        _ => None,
    }
}

/// What a person typed, out of the parts of a user message: the text up to
/// the files an `@path` pulled in, without harness envelopes; pictures and
/// files attached become a short note.
fn typed_parts(parts: &[&Value]) -> String {
    let mut text = String::new();
    let mut notes: Vec<&str> = Vec::new();
    for p in parts {
        if let Some(t) = part_text(p) {
            if t.trim_start().starts_with(REFERENCED) {
                break;
            }
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(t);
        } else if let Some(mime) = p.pointer("/inlineData/mimeType").or_else(|| p.pointer("/fileData/mimeType")).and_then(Value::as_str) {
            notes.push(if mime.starts_with("image/") { "[image]" } else { "[attached file]" });
        }
    }
    if let Some(i) = text.find(REFERENCED) {
        text.truncate(i);
    }
    let mut out = strip_envelopes(&text);
    for n in notes {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(n);
    }
    out
}

/// The text of a model message: its text parts, thoughts left out.
fn answer_text(parts: &[&Value]) -> String {
    parts.iter().filter(|p| p.get("functionCall").is_none()).filter_map(|p| part_text(p)).collect::<String>().trim().to_string()
}

/// A call's arguments as JSON text.
fn args_text(args: Option<&Value>) -> String {
    match args {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => "{}".into(),
        Some(v) => v.to_string(),
    }
}

/// What a `functionResponse` gave back (`response.output`, else
/// `response.error`, else the whole response) and whether it is an error.
fn response_of(fr: &Value) -> (String, bool) {
    let text = |v: &Value| match v {
        Value::String(s) => s.clone(),
        v => v.to_string(),
    };
    let resp = fr.get("response").unwrap_or(&Value::Null);
    if let Some(o) = resp.get("output").filter(|v| !v.is_null()) {
        return (text(o), false);
    }
    if let Some(e) = resp.get("error").filter(|v| !v.is_null()) {
        return (text(e), true);
    }
    match resp {
        Value::Null => (String::new(), false),
        Value::Object(o) if o.is_empty() => (String::new(), false),
        v => (text(v), false),
    }
}

/// A tool result as stored: "Error: " in front when the call failed.
fn result_body(mut body: String, failed: bool, status: &str) -> String {
    if failed {
        if body.trim().is_empty() {
            body = if status == "cancelled" { "the call was cancelled".into() } else { "the call failed".into() };
        }
        body = format!("Error: {body}");
    }
    clip(&body)
}

fn str_at<'a>(v: &'a Value, pointer: &str) -> Option<&'a str> {
    v.pointer(pointer).and_then(Value::as_str)
}

// ---------------------------------------------------------------------------
// Qwen Code

fn qwen_dir(base: &Path) -> PathBuf {
    base.join(".qwen")
}

/// The working folder written in the first records of a transcript.
fn head_cwd(path: &Path) -> String {
    read_lines(path, Some(256 * 1024)).iter().find_map(|r| r.get("cwd").and_then(Value::as_str).filter(|c| !c.is_empty()).map(str::to_string)).unwrap_or_default()
}

/// Conversations of Qwen Code, newest first.
pub(super) fn list(base: &Path) -> Vec<Candidate> {
    let mut out = Vec::new();
    for project in subdirs(&qwen_dir(base).join("projects")) {
        for path in files_in(&project.join("chats"), "jsonl") {
            let mut c = Candidate::file("qwen", path);
            match known(&c.path) {
                Some(k) => {
                    c.cwd = Some(k.cwd);
                    c.title = Some(k.title);
                    c.turns = Some(k.turns);
                }
                None => c.cwd = Some(head_cwd(&c.path)),
            }
            out.push(c);
        }
    }
    out.sort_by(|a, b| b.modified_ms.cmp(&a.modified_ms));
    out
}

/// The messages of one Qwen Code conversation (before `repair`).
pub(super) fn messages(path: &Path, _id: &str) -> Vec<Msg> {
    let at = stamp(path);
    let lines = read_lines(path, None);
    let msgs = parse_qwen(&lines);
    let cwd = lines.iter().find_map(|r| r.get("cwd").and_then(Value::as_str).filter(|c| !c.is_empty())).unwrap_or("").to_string();
    remember(path, at, cwd, &msgs);
    msgs
}

/// The records of the branch a conversation ended on, root first: from the
/// last record back by `parentUuid` (`logicalParentUuid` across a new root).
/// A record written again under the same `uuid` counts once, as written last;
/// a parent that is missing (a line that could not be read) is taken to be
/// the record before. A file without ids is read as it is.
fn branch(lines: &[Value]) -> Vec<usize> {
    let uuid = |i: usize| lines[i].get("uuid").and_then(Value::as_str);
    let mut by_id: HashMap<&str, usize> = HashMap::new();
    for i in 0..lines.len() {
        if let Some(u) = uuid(i) {
            by_id.insert(u, i);
        }
    }
    let last_copy = |i: usize| uuid(i).is_some_and(|u| by_id.get(u) == Some(&i));
    let Some(leaf) = (0..lines.len()).rev().find(|&i| uuid(i).is_some()) else {
        return (0..lines.len()).collect();
    };
    let mut path = vec![leaf];
    let mut seen: HashSet<usize> = HashSet::from([leaf]);
    let mut cur = leaf;
    loop {
        let r = &lines[cur];
        let parent = r.get("parentUuid").and_then(Value::as_str).or_else(|| r.get("logicalParentUuid").and_then(Value::as_str));
        let Some(parent) = parent else { break };
        let next = match by_id.get(parent) {
            Some(&i) => i,
            None => match (0..cur).rev().find(|&i| last_copy(i)) {
                Some(i) => i,
                None => break,
            },
        };
        if !seen.insert(next) {
            break;
        }
        path.push(next);
        cur = next;
    }
    path.reverse();
    path
}

fn time_ms(r: &Value) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(r.get("timestamp")?.as_str()?).ok().map(|t| t.timestamp_millis())
}

/// Tool results of a record: one per `functionResponse` part (or, without
/// one, for `toolCallResult.callId`), failed when `toolCallResult.status` is
/// "error" or "cancelled" or the response is an error.
fn qwen_results(r: &Value, parts: &[&Value], names: &HashMap<String, String>, out: &mut Vec<Msg>) {
    let status = str_at(r, "/toolCallResult/status").unwrap_or("");
    let call_id = str_at(r, "/toolCallResult/callId");
    let mut results: Vec<(String, Option<String>, String, bool)> = Vec::new();
    let mut extra: Vec<&str> = Vec::new();
    for p in parts {
        if let Some(fr) = p.get("functionResponse") {
            let id = fr.get("id").and_then(Value::as_str).or(call_id).unwrap_or("").to_string();
            let name = fr.get("name").and_then(Value::as_str).map(str::to_string).or_else(|| names.get(&id).cloned());
            let (body, err) = response_of(fr);
            results.push((id, name, body, err));
        } else if let Some(t) = part_text(p).filter(|t| !t.trim().is_empty()) {
            extra.push(t);
        }
    }
    if results.is_empty() {
        let Some(id) = call_id else { return };
        results.push((id.to_string(), names.get(id).cloned(), String::new(), false));
    }
    let n = results.len();
    for (k, (id, name, mut body, err)) in results.into_iter().enumerate() {
        if k + 1 == n && !extra.is_empty() {
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str(&extra.join("\n"));
        }
        if body.trim().is_empty() {
            body = str_at(r, "/toolCallResult/resultDisplay").unwrap_or("").to_string();
        }
        let failed = err || matches!(status, "error" | "cancelled");
        out.push(Msg::tool(id, name, result_body(body, failed, status)));
    }
}

/// The messages of a Qwen Code transcript, along the branch it ended on.
pub(super) fn parse_qwen(lines: &[Value]) -> Vec<Msg> {
    let mut out: Vec<Msg> = Vec::new();
    let mut names: HashMap<String, String> = HashMap::new();
    // The slash command run just before (as typed, and when), and the query
    // of an `@path` command, until the next message.
    let mut command: Option<(String, Option<i64>)> = None;
    let mut at_query: Option<String> = None;
    let mut clock = super::Clock::default();
    for i in branch(lines) {
        let r = &lines[i];
        clock.tick(&mut out, r);
        if r.get("isSidechain").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let parts = r.pointer("/message/parts").map(part_list).unwrap_or_default();
        match r.get("type").and_then(Value::as_str) {
            Some("system") => match r.get("subtype").and_then(Value::as_str) {
                Some("slash_command") => {
                    if let Some(raw) = str_at(r, "/systemPayload/rawCommand").map(str::trim).filter(|c| !c.is_empty()) {
                        command = Some((raw.to_string(), time_ms(r)));
                    }
                }
                Some("at_command") => {
                    at_query = str_at(r, "/systemPayload/userText").map(str::trim).filter(|q| !q.is_empty()).map(str::to_string);
                }
                // ui_telemetry, chat_compression …
                _ => {}
            },
            Some("user") => {
                // Older builds wrote tool results as user messages.
                if parts.iter().any(|p| p.get("functionResponse").is_some()) {
                    qwen_results(r, &parts, &names, &mut out);
                }
                let mut text = typed_parts(&parts);
                if let Some(q) = at_query.take() {
                    if !text.is_empty() {
                        text = strip_envelopes(&q);
                    }
                }
                if let Some((raw, at)) = command.take() {
                    // A prompt the command sent (written at once), not one typed
                    // after it.
                    let sent_by_it = matches!((at, time_ms(r)), (Some(a), Some(b)) if (-500..=COMMAND_PROMPT_MS).contains(&(b - a)));
                    if sent_by_it && !text.is_empty() && text.trim() != raw {
                        text = raw;
                    }
                }
                if !text.is_empty() && text != CONTINUE {
                    out.push(Msg::text("user", text));
                }
            }
            Some("assistant") => {
                command = None;
                at_query = None;
                let mut msg = Msg::text("assistant", answer_text(&parts));
                for p in &parts {
                    if let Some(fc) = p.get("functionCall") {
                        let id = fc.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                        let name = fc.get("name").and_then(Value::as_str).unwrap_or("tool").to_string();
                        names.insert(id.clone(), name.clone());
                        msg.calls.push((id, name, args_text(fc.get("args"))));
                    }
                }
                if !msg.content.is_empty() || !msg.calls.is_empty() {
                    out.push(msg);
                }
            }
            Some("tool_result") => {
                command = None;
                at_query = None;
                qwen_results(r, &parts, &names, &mut out);
            }
            _ => {}
        }
    }
    clock.done(&mut out);
    out
}

// ---------------------------------------------------------------------------
// Gemini CLI

/// Gemini CLI's folder: `GEMINI_CLI_HOME` stands for the home folder (its
/// `.gemini`, or the folder itself when it holds `tmp`), else `~/.gemini`.
fn gemini_dir(base: &Path) -> PathBuf {
    if let Some(h) = super::env_dir("GEMINI_CLI_HOME") {
        let nested = h.join(".gemini");
        return if !nested.is_dir() && h.join("tmp").is_dir() { h } else { nested };
    }
    base.join(".gemini")
}

/// Conversations of Gemini CLI, newest first.
pub(super) fn list_gemini(base: &Path) -> Vec<Candidate> {
    gemini_sessions(&gemini_dir(base))
}

/// The session files under `<gemini>/tmp/<project>/chats`.
fn gemini_sessions(gemini: &Path) -> Vec<Candidate> {
    let mut out = Vec::new();
    for project in subdirs(&gemini.join("tmp")) {
        let chats = project.join("chats");
        let mut files = files_in(&chats, "json");
        files.extend(files_in(&chats, "jsonl"));
        files.retain(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("session-")));
        if files.is_empty() {
            continue;
        }
        let cwd = std::fs::read_to_string(project.join(".project_root")).map(|s| s.trim_start_matches('\u{feff}').trim().to_string()).unwrap_or_default();
        for path in files {
            let mut c = Candidate::file("gemini", path);
            c.cwd = Some(cwd.clone());
            if let Some(k) = known(&c.path) {
                c.title = Some(k.title);
                c.turns = Some(k.turns);
            }
            out.push(c);
        }
    }
    out.sort_by(|a, b| b.modified_ms.cmp(&a.modified_ms));
    out
}

/// A session file as one document. A `.jsonl` file is read as a header and
/// message records, a message written again under its `id` replacing the
/// earlier copy.
fn gemini_doc(path: &Path) -> Option<Value> {
    if path.extension().and_then(|x| x.to_str()) != Some("jsonl") {
        return read_json(path);
    }
    let mut head = serde_json::Map::new();
    let mut msgs: Vec<Value> = Vec::new();
    let mut at: HashMap<String, usize> = HashMap::new();
    for line in read_lines(path, None) {
        let Value::Object(o) = line else { continue };
        if let Some(Value::Array(all)) = o.get("messages") {
            msgs = all.clone();
            at = msgs.iter().enumerate().filter_map(|(i, m)| m.get("id").and_then(Value::as_str).map(|id| (id.to_string(), i))).collect();
            head.extend(o.into_iter().filter(|(k, _)| k != "messages"));
        } else if o.get("type").and_then(Value::as_str).is_some() {
            let id = o.get("id").and_then(Value::as_str).map(str::to_string);
            let m = Value::Object(o);
            match id.as_ref().and_then(|id| at.get(id)) {
                Some(&i) => msgs[i] = m,
                None => {
                    if let Some(id) = id {
                        at.insert(id, msgs.len());
                    }
                    msgs.push(m);
                }
            }
        } else {
            head.extend(o);
        }
    }
    head.insert("messages".into(), Value::Array(msgs));
    Some(Value::Object(head))
}

/// The result of a recorded call: its `functionResponse`s and text parts,
/// else `resultDisplay`; `None` for a call that never finished.
fn gemini_result(call: &Value) -> Option<String> {
    let status = call.get("status").and_then(Value::as_str).unwrap_or("");
    let result = call.get("result").filter(|r| !r.is_null());
    if result.is_none() && !matches!(status, "success" | "error" | "cancelled") {
        return None;
    }
    let mut body: Vec<String> = Vec::new();
    let mut err = false;
    for p in result.map(part_list).unwrap_or_default() {
        if let Some(fr) = p.get("functionResponse") {
            let (t, e) = response_of(fr);
            err |= e;
            if !t.is_empty() {
                body.push(t);
            }
        } else if let Some(t) = part_text(p).filter(|t| !t.trim().is_empty()) {
            body.push(t.to_string());
        }
    }
    let mut text = body.join("\n");
    if text.trim().is_empty() {
        text = call.get("resultDisplay").and_then(Value::as_str).unwrap_or("").to_string();
    }
    Some(result_body(text, err || matches!(status, "error" | "cancelled"), status))
}

/// The messages of a Gemini CLI conversation document.
pub(super) fn parse_gemini(doc: &Value) -> Vec<Msg> {
    // A helper's own conversation is not a chat.
    if doc.get("kind").and_then(Value::as_str) == Some("subagent") {
        return Vec::new();
    }
    let mut out: Vec<Msg> = Vec::new();
    let mut clock = super::Clock::default();
    for (n, m) in doc.get("messages").and_then(Value::as_array).into_iter().flatten().enumerate() {
        clock.tick(&mut out, m);
        let content = m.get("content").unwrap_or(&Value::Null);
        match m.get("type").and_then(Value::as_str) {
            Some("user") => {
                // What was shown for it (the query before `@path` expansion).
                let shown = m.get("displayContent").map(|d| typed_parts(&part_list(d))).unwrap_or_default();
                let text = if shown.is_empty() { typed_parts(&part_list(content)) } else { shown };
                if !text.is_empty() && text != CONTINUE {
                    out.push(Msg::text("user", text));
                }
            }
            Some("gemini" | "model") => {
                let mut msg = Msg::text("assistant", answer_text(&part_list(content)));
                let mut results = Vec::new();
                for (k, c) in m.get("toolCalls").and_then(Value::as_array).into_iter().flatten().enumerate() {
                    let id = c.get("id").and_then(Value::as_str).filter(|id| !id.is_empty()).map(str::to_string).unwrap_or_else(|| format!("gemini_call_{n}_{k}"));
                    let name = c.get("name").and_then(Value::as_str).unwrap_or("tool").to_string();
                    msg.calls.push((id.clone(), name.clone(), args_text(c.get("args"))));
                    if let Some(body) = gemini_result(c) {
                        results.push(Msg::tool(id, Some(name), body));
                    }
                }
                if !msg.content.is_empty() || !msg.calls.is_empty() {
                    out.push(msg);
                    out.extend(results);
                }
            }
            // info, error, warning: notes of the program, not the conversation.
            _ => {}
        }
    }
    clock.done(&mut out);
    out
}

/// The messages of one Gemini CLI conversation (before `repair`).
pub(super) fn messages_gemini(path: &Path, _id: &str) -> Vec<Msg> {
    let at = stamp(path);
    let msgs = gemini_doc(path).map(|d| parse_gemini(&d)).unwrap_or_default();
    remember(path, at, String::new(), &msgs);
    msgs
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rec(uuid: &str, parent: Option<&str>, ts: &str, kind: &str, extra: Value) -> Value {
        let mut v = json!({"uuid": uuid, "parentUuid": parent, "sessionId": "s1", "timestamp": format!("2026-04-11T10:{ts}Z"), "type": kind, "cwd": "C:\\p", "version": "0.14.5"});
        if let (Some(o), Value::Object(e)) = (v.as_object_mut(), extra) {
            o.extend(e);
        }
        v
    }

    fn user(uuid: &str, parent: &str, ts: &str, parts: Value) -> Value {
        rec(uuid, Some(parent), ts, "user", json!({"message": {"role": "user", "parts": parts}}))
    }

    fn model(uuid: &str, parent: &str, ts: &str, parts: Value) -> Value {
        rec(uuid, Some(parent), ts, "assistant", json!({"model": "coder-model", "message": {"role": "model", "parts": parts}}))
    }

    fn system(uuid: &str, parent: Option<&str>, ts: &str, subtype: &str, payload: Value) -> Value {
        rec(uuid, parent, ts, "system", json!({"subtype": subtype, "systemPayload": payload}))
    }

    fn roles(m: &[Msg]) -> Vec<&str> {
        m.iter().map(|x| x.role.as_str()).collect()
    }

    fn qwen_session() -> Vec<Value> {
        vec![
            system("s1", None, "00:00.000", "slash_command", json!({"phase": "invocation", "rawCommand": "/init"})),
            system("s2", Some("s1"), "00:00.010", "slash_command", json!({"phase": "result", "rawCommand": "/init", "outputHistoryItems": [{"type": "info", "text": "x"}]})),
            system("t1", Some("s2"), "00:00.020", "ui_telemetry", json!({"uiEvent": {}})),
            user("u1", "t1", "00:00.070", json!([{"text": "You are Qwen Code, an interactive CLI agent. Analyze the project and write QWEN.md …"}])),
            model("a1", "u1", "00:05.000", json!([{"text": "Let me think.", "thought": true}, {"text": "Wrote QWEN.md."}])),
            system("s3", Some("a1"), "01:00.000", "slash_command", json!({"phase": "invocation", "rawCommand": "/plan"})),
            system("s4", Some("s3"), "01:00.010", "slash_command", json!({"phase": "result", "rawCommand": "/plan"})),
            user("u2", "s4", "01:35.000", json!([{"text": "plan the parser"}, {"text": "<system-reminder>plan mode is on</system-reminder>"}])),
            model("a2", "u2", "01:40.000", json!([{"text": "Here is a plan."}])),
            system("s5", Some("a2"), "02:00.000", "at_command", json!({"filesRead": ["src/a.rs"], "status": "success", "userText": "@src/a.rs explain this"})),
            user("u3", "s5", "02:00.050", json!([{"text": "@src/a.rs explain this"}, {"text": "\n--- Content from referenced files ---"}, {"text": "\nContent from @src/a.rs:\n"}, {"text": "fn a() {}"}, {"text": "\n--- End of content ---"}])),
            model("a3", "u3", "02:05.000", json!([{"text": "It defines a."}])),
            user("u4", "a3", "03:00.000", json!([{"text": "and b.rs?"}, {"text": "\n--- Content from referenced files ---\nContent from @b.rs:\nfn b() {}"}, {"inlineData": {"mimeType": "image/png", "data": "AAAA"}}])),
            user("u5", "u4", "03:00.100", json!([{"text": "Please continue."}])),
            system("c1", Some("u5"), "03:01.000", "chat_compression", json!({"info": {}, "compressedHistory": [{"role": "user", "parts": [{"text": "summary of the chat"}]}]})),
            model("a4", "c1", "03:05.000", json!([{"text": "b.rs defines b."}])),
        ]
    }

    #[test]
    fn qwen_keeps_what_was_typed_and_drops_harness_text() {
        let m = super::super::repair(parse_qwen(&qwen_session()));
        let texts: Vec<(&str, &str)> = m.iter().map(|x| (x.role.as_str(), x.content.as_str())).collect();
        assert_eq!(
            texts,
            [
                // The prompt /init sent reads as the command typed.
                ("user", "/init"),
                ("assistant", "Wrote QWEN.md."),
                // Typed 35 s after /plan: the person's own words.
                ("user", "plan the parser"),
                ("assistant", "Here is a plan."),
                ("user", "@src/a.rs explain this"),
                ("assistant", "It defines a."),
                ("user", "and b.rs?"),
                ("assistant", "b.rs defines b."),
            ]
        );
        assert_eq!(first_subject(&m), "/init");
    }

    #[test]
    fn qwen_tool_calls_results_errors_and_side_chains() {
        let lines = vec![
            user("u1", "root", "00:00.000", json!([{"text": "list files"}])),
            model("a1", "u1", "00:01.000", json!([{"text": "hmm", "thought": true}, {"text": "Looking."}, {"functionCall": {"id": "c1", "name": "run_shell_command", "args": {"command": "ls"}}}, {"functionCall": {"id": "c2", "name": "read_file", "args": {"absolute_path": "x"}}}])),
            rec("r1", Some("a1"), "00:02.000", "tool_result", json!({"message": {"role": "user", "parts": [{"functionResponse": {"id": "c1", "name": "run_shell_command", "response": {"output": "a.rs"}}}]}, "toolCallResult": {"callId": "c1", "status": "success", "resultDisplay": "a.rs"}})),
            rec("r2", Some("r1"), "00:02.100", "tool_result", json!({"message": {"role": "user", "parts": [{"functionResponse": {"id": "c2", "name": "read_file", "response": {"error": "File not found"}}}]}, "toolCallResult": {"callId": "c2", "status": "error", "resultDisplay": "File not found", "error": {}, "errorType": "file_not_found"}})),
            rec("x1", Some("r2"), "00:02.200", "assistant", json!({"isSidechain": true, "message": {"role": "model", "parts": [{"text": "a helper's words"}]}})),
            model("a2", "x1", "00:03.000", json!([{"functionCall": {"id": "c3", "name": "edit", "args": {"file_path": "a.rs"}}}])),
            model("a3", "a2", "00:04.000", json!([{"text": "Done."}])),
        ];
        let m = super::super::repair(parse_qwen(&lines));
        assert_eq!(roles(&m), ["user", "assistant", "tool", "tool", "assistant", "tool", "assistant"]);
        assert_eq!(m[1].content, "Looking.");
        assert_eq!(m[1].calls[0], ("c1".to_string(), "run_shell_command".to_string(), r#"{"command":"ls"}"#.to_string()));
        assert_eq!((m[2].content.as_str(), m[2].name.as_deref()), ("a.rs", Some("run_shell_command")));
        assert_eq!(m[3].content, "Error: File not found");
        // The call without a result keeps its place; repair gives it one.
        assert_eq!(m[4].calls[0].1, "edit");
        assert_eq!(m[5].call_id.as_deref(), Some("c3"));
        assert!(!m.iter().any(|x| x.content.contains("helper")));
    }

    #[test]
    fn qwen_follows_the_branch_it_ended_on() {
        let lines = vec![
            user("u1", "root", "00:00.000", json!([{"text": "first question"}])),
            model("a1", "u1", "00:01.000", json!([{"text": "first answer"}])),
            user("u2", "a1", "00:02.000", json!([{"text": "old question"}])),
            model("a2", "u2", "00:03.000", json!([{"text": "old answer"}])),
            // Rewound to a1 and asked again.
            user("u3", "a1", "00:04.000", json!([{"text": "new question"}])),
            model("a3", "u3", "00:05.000", json!([{"text": "new answer"}])),
            system("t1", Some("a3"), "00:05.100", "ui_telemetry", json!({})),
        ];
        let m = parse_qwen(&lines);
        let texts: Vec<&str> = m.iter().map(|x| x.content.as_str()).collect();
        assert_eq!(texts, ["first question", "first answer", "new question", "new answer"]);
        // A record that could not be read does not cut the history off there.
        let mut broken = lines.clone();
        broken.remove(4);
        let texts: Vec<String> = parse_qwen(&broken).into_iter().map(|x| x.content).collect();
        assert_eq!(texts, ["first question", "first answer", "old question", "old answer", "new answer"]);
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("puni-foreign-{name}-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_lines(path: &Path, lines: &[Value]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn qwen_listing_knows_folder_title_and_turns() {
        let base = scratch("qwen");
        let chats = base.join(".qwen").join("projects").join("c--p").join("chats");
        write_lines(&chats.join("s1.jsonl"), &qwen_session());
        // Only a command that changed a setting: nothing to import.
        write_lines(&chats.join("s2.jsonl"), &[system("m1", None, "00:00.000", "slash_command", json!({"phase": "invocation", "rawCommand": "/model"}))]);
        let list1 = list(&base);
        assert_eq!(list1.len(), 2);
        let c = list1.iter().find(|c| c.path.ends_with("s1.jsonl")).unwrap();
        assert_eq!((c.source, c.cwd.as_deref(), c.title.is_none(), c.id.as_str()), ("qwen", Some("C:\\p"), true, ""));
        assert!(c.modified_ms > 0);
        let mut reader = super::super::Reader::default();
        let s = reader.summary(&base, c).expect("listed");
        assert_eq!((s.cwd.as_str(), s.title.as_str(), s.turns), ("C:\\p", "/init", 8));
        assert!(list1.iter().filter(|c| c.path.ends_with("s2.jsonl")).all(|c| reader.summary(&base, c).is_none()));
        // Read once, it is listed without being read again.
        let again = list(&base).into_iter().find(|c| c.path.ends_with("s1.jsonl")).unwrap();
        assert_eq!((again.title.as_deref(), again.turns), (Some("/init"), Some(8)));
        let _ = std::fs::remove_dir_all(&base);
    }

    fn gemini_conversation() -> Value {
        json!({"sessionId": "g1", "projectHash": "abc", "startTime": "2026-04-11T10:00:00Z", "lastUpdated": "2026-04-11T10:05:00Z", "messages": [
            {"id": "m1", "timestamp": "2026-04-11T10:00:00Z", "type": "info", "content": "Signed in."},
            {"id": "m2", "timestamp": "2026-04-11T10:00:01Z", "type": "user", "content": [{"text": "@a.rs fix the test"}, {"text": "\n--- Content from referenced files ---"}, {"text": "\nContent from @a.rs:\n"}, {"text": "fn a() {}"}, {"text": "\n--- End of content ---"}]},
            {"id": "m3", "timestamp": "2026-04-11T10:00:05Z", "type": "gemini", "content": "", "thoughts": [{"subject": "Reading", "description": "…"}], "toolCalls": [
                {"id": "t1", "name": "read_file", "args": {"absolute_path": "a.rs"}, "result": [{"functionResponse": {"id": "t1", "name": "read_file", "response": {"output": "fn a() {}"}}}], "status": "success"},
                {"id": "t2", "name": "run_shell_command", "args": {"command": "cargo test"}, "result": [{"functionResponse": {"id": "t2", "name": "run_shell_command", "response": {"error": "exit code 101"}}}], "status": "error"},
                {"id": "t3", "name": "write_file", "args": {"file_path": "a.rs"}, "status": "cancelled"},
                {"name": "glob", "args": {"pattern": "*.rs"}, "status": "executing"}
            ]},
            {"id": "m4", "timestamp": "2026-04-11T10:00:06Z", "type": "error", "content": "API error 429"},
            {"id": "m5", "timestamp": "2026-04-11T10:00:07Z", "type": "user", "content": "Please continue."},
            {"id": "m6", "timestamp": "2026-04-11T10:00:09Z", "type": "gemini", "content": [{"text": "thinking", "thought": true}, {"text": "Fixed the "}, {"text": "test."}]},
            {"id": "m7", "timestamp": "2026-04-11T10:01:00Z", "type": "user", "content": [{"text": "thanks <system-reminder>x</system-reminder>"}], "displayContent": "thanks!"}
        ]})
    }

    #[test]
    fn gemini_keeps_typed_text_tool_results_and_errors() {
        let m = super::super::repair(parse_gemini(&gemini_conversation()));
        assert_eq!(roles(&m), ["user", "assistant", "tool", "tool", "tool", "tool", "assistant", "user"]);
        assert_eq!(m[0].content, "@a.rs fix the test");
        assert_eq!(m[1].calls.len(), 4);
        assert_eq!(m[1].calls[1].2, r#"{"command":"cargo test"}"#);
        assert_eq!((m[2].content.as_str(), m[2].name.as_deref()), ("fn a() {}", Some("read_file")));
        assert_eq!(m[3].content, "Error: exit code 101");
        assert_eq!(m[4].content, "Error: the call was cancelled");
        // The call that never finished gets repair's placeholder.
        assert_eq!(m[5].call_id.as_deref(), Some("gemini_call_2_3"));
        assert_eq!(m[6].content, "Fixed the test.");
        assert_eq!(m[7].content, "thanks!");
    }

    #[test]
    fn gemini_skips_helpers_and_takes_the_last_copy_of_a_message() {
        let mut helper = gemini_conversation();
        helper["kind"] = json!("subagent");
        assert!(parse_gemini(&helper).is_empty());
        let dir = scratch("gemini-jsonl");
        let path = dir.join("session-2026-04-11T10-00-g1.jsonl");
        write_lines(
            &path,
            &[
                json!({"sessionId": "g1", "projectHash": "abc", "startTime": "2026-04-11T10:00:00Z"}),
                json!({"id": "m1", "type": "user", "content": "first wording"}),
                json!({"id": "m2", "type": "gemini", "content": "old answer"}),
                json!({"id": "m1", "type": "user", "content": "second wording"}),
                json!({"id": "m2", "type": "gemini", "content": "new answer"}),
            ],
        );
        let texts: Vec<String> = messages_gemini(&path, "").into_iter().map(|x| x.content).collect();
        assert_eq!(texts, ["second wording", "new answer"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gemini_listing_reads_the_project_root_when_there_is_one() {
        let gemini = scratch("gemini");
        let with_root = gemini.join("tmp").join("abc").join("chats").join("session-2026-04-11T10-00-g1.json");
        std::fs::create_dir_all(with_root.parent().unwrap()).unwrap();
        std::fs::write(&with_root, gemini_conversation().to_string()).unwrap();
        std::fs::write(gemini.join("tmp").join("abc").join(".project_root"), "C:\\proj\n").unwrap();
        let without = gemini.join("tmp").join("def").join("chats").join("session-2026-04-12T10-00-g2.json");
        std::fs::create_dir_all(without.parent().unwrap()).unwrap();
        std::fs::write(&without, gemini_conversation().to_string()).unwrap();
        std::fs::write(gemini.join("tmp").join("def").join("chats").join("checkpoint-x.json"), "[]").unwrap();
        let list = gemini_sessions(&gemini);
        assert_eq!(list.len(), 2);
        let c = list.iter().find(|c| c.path == with_root).unwrap();
        assert_eq!((c.source, c.cwd.as_deref()), ("gemini", Some("C:\\proj")));
        assert_eq!(list.iter().find(|c| c.path == without).unwrap().cwd.as_deref(), Some(""));
        let mut reader = super::super::Reader::default();
        let s = reader.summary(&gemini, c).expect("listed");
        assert_eq!((s.cwd.as_str(), s.title.as_str(), s.turns, s.modified_ms > 0), ("C:\\proj", "@a.rs fix the test", 3, true));
        let again = gemini_sessions(&gemini).into_iter().find(|c| c.path == with_root).unwrap();
        assert_eq!((again.title.as_deref(), again.turns), (Some("@a.rs fix the test"), Some(3)));
        let _ = std::fs::remove_dir_all(&gemini);
    }
}
