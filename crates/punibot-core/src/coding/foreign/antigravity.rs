//! Antigravity (`~/.gemini/antigravity`). Its index is the SQLite database
//! `conversation_summaries.db` (table `conversation_summaries`: id, title,
//! `workspace_uris` as a JSON list of percent-encoded `file:` URIs,
//! `last_modified_time`, `nesting_depth` > 0 for a helper's conversation,
//! `app_data_dir`). A conversation's steps are written one per line to
//! `brain/<id>/.system_generated/logs/transcript_full.jsonl`; older builds
//! wrote none, and their conversations cannot be brought in.
//!
//! Every step has `step_index`, `source`, `type` and `status`:
//! - `USER_INPUT` (`USER_EXPLICIT`): what was typed sits in `<USER_REQUEST>`,
//!   next to `<ADDITIONAL_METADATA>` and `<USER_SETTINGS_CHANGE>` of the
//!   harness; attached pictures in `media`.
//! - `PLANNER_RESPONSE`: the model's `content` (its `thinking` is left out)
//!   and `tool_calls` (`{name, args}`, without ids: they are named
//!   `agy_<step>_<k>` here).
//! - `GENERIC`: one result per call, right after the response, in the order
//!   of its calls; its first lines `Created At:` / `Completed At:` are dropped,
//!   and `status: ERROR` (with `error`) is a failed call.
//! - `SYSTEM_MESSAGE` (notes of the harness, messages from helpers),
//!   `CHECKPOINT` (a compaction) and `ERROR_MESSAGE` (API errors) are left out.

use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::{clip, count_turns, first_subject, modified_ms, open_db, read_lines, strip_envelopes, Candidate, Msg};

/// The folder of the default app data (`~/.gemini/antigravity`).
const APP_DIR: &str = "antigravity";

/// What the index says about one conversation.
#[derive(Debug, Default)]
struct Row {
    id: String,
    title: String,
    preview: String,
    uris: String,
    modified_ms: Option<i64>,
    depth: i64,
    parent: String,
    winner: String,
    app_dir: String,
}

/// A name that may stand as one component of a path (no folder, no `..`).
fn plain_name(s: &str) -> bool {
    !s.is_empty() && s != "." && s != ".." && !s.contains(['/', '\\', ':'])
}

/// Where Antigravity writes the steps of a conversation.
fn transcript(gemini: &Path, app_dir: &str, id: &str) -> PathBuf {
    let app = if plain_name(app_dir) { app_dir } else { APP_DIR };
    gemini.join(app).join("brain").join(id).join(".system_generated").join("logs").join("transcript_full.jsonl")
}

/// A time of the index (`2026-12-12 07:06:16.979909+00:00`, or a number) in
/// ms since 1970; `0001-01-01` (never) is none.
fn time_ms(v: rusqlite::types::Value) -> Option<i64> {
    use rusqlite::types::Value as V;
    let ms = match v {
        V::Text(s) => {
            let s = s.trim();
            chrono::DateTime::parse_from_rfc3339(&s.replacen(' ', "T", 1))
                .map(|t| t.timestamp_millis())
                .ok()
                .or_else(|| chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f").ok().map(|t| t.and_utc().timestamp_millis()))?
        }
        // Seconds, milliseconds or nanoseconds since 1970.
        V::Integer(n) if n > 100_000_000_000_000_000 => n / 1_000_000,
        V::Integer(n) if n > 100_000_000_000 => n,
        V::Integer(n) => n.saturating_mul(1000),
        V::Real(f) => (f * 1000.0) as i64,
        _ => return None,
    };
    (ms > 0).then_some(ms)
}

/// The rows of `conversation_summaries`; a column an older build lacks reads
/// as empty.
fn rows(conn: &rusqlite::Connection) -> Vec<Row> {
    let cols: HashSet<String> = match conn.prepare("SELECT name FROM pragma_table_info('conversation_summaries')") {
        Ok(mut stmt) => stmt.query_map([], |r| r.get::<_, String>(0)).map(|rows| rows.flatten().collect()).unwrap_or_default(),
        Err(_) => return Vec::new(),
    };
    if !cols.contains("conversation_id") {
        return Vec::new();
    }
    let col = |name: &str| if cols.contains(name) { format!("`{name}`") } else { "NULL".to_string() };
    let sql = format!(
        "SELECT conversation_id, {}, {}, {}, {}, {}, {}, {}, {} FROM conversation_summaries",
        col("title"),
        col("preview"),
        col("workspace_uris"),
        col("last_modified_time"),
        col("nesting_depth"),
        col("parent_conversation_id"),
        col("winning_conversation_id"),
        col("app_data_dir")
    );
    let Ok(mut stmt) = conn.prepare(&sql) else { return Vec::new() };
    let text = |r: &rusqlite::Row, i: usize| r.get::<_, Option<String>>(i).ok().flatten().unwrap_or_default();
    let read = |r: &rusqlite::Row| {
        Ok(Row {
            id: text(r, 0),
            title: text(r, 1),
            preview: text(r, 2),
            uris: text(r, 3),
            modified_ms: r.get::<_, rusqlite::types::Value>(4).ok().and_then(time_ms),
            depth: r.get::<_, Option<i64>>(5).ok().flatten().unwrap_or(0),
            parent: text(r, 6),
            winner: text(r, 7),
            app_dir: text(r, 8),
        })
    };
    stmt.query_map([], read).map(|rows| rows.flatten().collect()).unwrap_or_default()
}

/// Conversations of Antigravity, newest first: the top-level ones of the
/// index (not a helper's, not the side that lost a side-by-side run) whose
/// transcript exists. What the index lacks (how many turns) is read from the
/// transcript, skipping the tool results, once per change of the file.
pub(super) fn list(base: &Path) -> Vec<Candidate> {
    let gemini = base.join(".gemini");
    let Some(conn) = open_db(&gemini.join(APP_DIR).join("conversation_summaries.db")) else { return Vec::new() };
    let rows = rows(&conn);
    drop(conn);
    let mut out = Vec::new();
    for r in rows {
        if !plain_name(&r.id) || r.depth > 0 || !r.parent.trim().is_empty() {
            continue;
        }
        if !r.winner.trim().is_empty() && r.winner != r.id {
            continue;
        }
        let path = transcript(&gemini, &r.app_dir, &r.id);
        if !path.is_file() {
            continue;
        }
        let file_ms = modified_ms(&path);
        let (turns, subject) = listed(&path);
        let named = [&r.title, &r.preview].into_iter().map(|t| t.trim()).find(|t| !t.is_empty()).map(|t| t.chars().take(80).collect::<String>());
        out.push(Candidate {
            source: "antigravity",
            modified_ms: r.modified_ms.map_or(file_ms, |m| m.max(file_ms)),
            cwd: Some(cwd_of(&r.uris)),
            title: Some(named.unwrap_or(subject)),
            turns: Some(turns),
            path,
            id: r.id,
        });
    }
    out.sort_by(|a, b| b.modified_ms.cmp(&a.modified_ms));
    out
}

/// (turns, first prompt) of a transcript, remembered by its stamp.
fn listed(path: &Path) -> (usize, String) {
    static SEEN: Mutex<Option<HashMap<PathBuf, ((i64, u64), usize, String)>>> = Mutex::new(None);
    let stamp = super::stamp(path);
    if let Some((_, turns, subject)) = SEEN.lock().unwrap_or_else(|p| p.into_inner()).as_ref().and_then(|m| m.get(path)).filter(|e| e.0 == stamp) {
        return (*turns, subject.clone());
    }
    let msgs = parse(&light_steps(path));
    let found = (count_turns(&msgs), first_subject(&msgs));
    SEEN.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert_with(HashMap::new).insert(path.to_path_buf(), (stamp, found.0, found.1.clone()));
    found
}

/// The working folder: the first workspace of the conversation.
fn cwd_of(uris: &str) -> String {
    let list: Vec<Value> = serde_json::from_str(uris.trim()).unwrap_or_default();
    list.iter().filter_map(Value::as_str).map(path_of_uri).find(|p| !p.is_empty()).unwrap_or_default()
}

/// Whether `s` begins with a drive (`c:`, then the end or a slash).
fn has_drive(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b.len() == 2 || b[2] == b'/' || b[2] == b'\\')
}

/// A local path out of a `file:` URI (`file:///c%3A/Users/x` → `C:\Users\x`)
/// or a path written as it is; other URIs (a remote workspace) give none.
fn path_of_uri(uri: &str) -> String {
    let uri = uri.trim();
    let (raw, host) = match uri.strip_prefix("file://") {
        Some(rest) => {
            let rest = rest.strip_prefix("localhost").unwrap_or(rest);
            (rest, !rest.is_empty() && !rest.starts_with('/'))
        }
        None if uri.contains("://") => return String::new(),
        None => (uri, false),
    };
    // A path written as it is keeps a `%` of its name.
    let decoded = if uri.starts_with("file://") { String::from_utf8_lossy(&urlencoding::decode_binary(raw.as_bytes())).to_string() } else { raw.to_string() };
    if host {
        // file://server/share/x
        return format!(r"\\{}", decoded.replace('/', "\\").trim_end_matches('\\'));
    }
    let local = decoded.strip_prefix('/').filter(|r| has_drive(r)).unwrap_or(&decoded);
    if !has_drive(local) {
        return local.to_string();
    }
    let mut out = local[..1].to_uppercase() + &local[1..].replace('/', "\\");
    while out.len() > 3 && out.ends_with('\\') {
        out.pop();
    }
    if out.len() == 2 {
        out.push('\\');
    }
    out
}

/// The text between `<tag>` and `</tag>`, every time it occurs.
fn blocks(text: &str, tag: &str) -> Vec<String> {
    let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find(&open) {
        let after = &rest[start + open.len()..];
        match after.find(&close) {
            Some(end) => {
                out.push(after[..end].to_string());
                rest = &after[end + close.len()..];
            }
            None => {
                out.push(after.to_string());
                break;
            }
        }
    }
    out
}

/// `text` without Antigravity's own blocks (`<UPPER_CASE>…</UPPER_CASE>`).
fn without_blocks(text: &str) -> String {
    let mut s = text.to_string();
    let mut from = 0;
    while let Some(i) = s[from..].find('<').map(|i| i + from) {
        let name: String = s[i + 1..].chars().take_while(|c| c.is_ascii_uppercase() || *c == '_').collect();
        let closed = s[i + 1 + name.len()..].starts_with('>');
        if name.len() < 2 || !closed {
            from = i + 1;
            continue;
        }
        let close = format!("</{name}>");
        match s[i..].find(&close) {
            Some(end) => s.replace_range(i..i + end + close.len(), ""),
            None => s.truncate(i),
        }
        from = i;
    }
    s
}

/// The name of a file a `media` entry points to.
fn media_name(m: &Value) -> Option<String> {
    let uri = m.get("uri").and_then(Value::as_str)?;
    let path = path_of_uri(uri);
    let name = path.rsplit(['/', '\\']).next().unwrap_or("").trim();
    (!name.is_empty()).then(|| name.to_string())
}

/// What the person typed in a `USER_INPUT` step, with a line per picture or
/// file attached to it.
fn typed(step: &Value) -> String {
    let content = step.get("content").and_then(Value::as_str).unwrap_or("");
    let requests = blocks(content, "USER_REQUEST");
    let text = if requests.is_empty() { strip_envelopes(&without_blocks(content)) } else { strip_envelopes(&requests.join("\n\n")) };
    let mut lines: Vec<String> = Vec::new();
    if !text.is_empty() {
        lines.push(text);
    }
    for m in step.get("media").and_then(Value::as_array).into_iter().flatten() {
        if let Some(name) = media_name(m) {
            let image = m.get("mime_type").and_then(Value::as_str).is_some_and(|t| t.starts_with("image/"));
            lines.push(format!("[{}: {name}]", if image { "image" } else { "file" }));
        }
    }
    lines.join("\n")
}

/// A tool's result: its output without the `Created At:` / `Completed At:`
/// lines, or `Error: …` when the call failed.
fn result_text(step: &Value) -> String {
    let content = step.get("content").and_then(Value::as_str).unwrap_or("");
    let mut rest = content;
    loop {
        let end = rest.find('\n').unwrap_or(rest.len());
        let line = rest[..end].trim_start();
        if !(line.starts_with("Created At:") || line.starts_with("Completed At:")) {
            break;
        }
        rest = rest.get(end + 1..).unwrap_or("");
    }
    let body = rest.trim_matches(['\r', '\n']);
    if step.get("status").and_then(Value::as_str) != Some("ERROR") {
        return body.to_string();
    }
    let error = step.get("error").and_then(Value::as_str).map(str::trim).filter(|e| !e.is_empty());
    let detail = error.unwrap_or_else(|| body.strip_prefix("Encountered error in step execution:").unwrap_or(body).trim());
    format!("Error: {}", if detail.is_empty() { "the step failed" } else { detail })
}

/// Turns steps, in the order written, into imported messages.
///
/// Antigravity numbers its steps. When it goes back to an earlier step (a
/// revert, or a message edited and sent again), the steps from there on are
/// written again under the same numbers: a number seen before drops what was
/// built from that step on, so the conversation follows the branch it ended on.
pub fn parse(steps: &[Value]) -> Vec<Msg> {
    let mut out: Vec<Msg> = Vec::new();
    // (step number, messages before it), in the order of the numbers.
    let mut marks: Vec<(i64, usize)> = Vec::new();
    // (id, name) of the calls of the last response still waiting for a result.
    let mut waiting: VecDeque<(String, String)> = VecDeque::new();
    let mut clock = super::Clock::default();
    for (line, step) in steps.iter().enumerate() {
        clock.tick(&mut out, step);
        let index = step.get("step_index").and_then(Value::as_i64).unwrap_or(line as i64);
        let at = marks.partition_point(|(i, _)| *i < index);
        if at < marks.len() {
            out.truncate(marks[at].1);
            marks.truncate(at);
            waiting.clear();
        }
        marks.push((index, out.len()));
        match step.get("type").and_then(Value::as_str).unwrap_or("") {
            "USER_INPUT" => {
                waiting.clear();
                // `USER_IMPLICIT` steps are what the editor sent by itself.
                if step.get("source").and_then(Value::as_str).is_some_and(|s| s != "USER_EXPLICIT") {
                    continue;
                }
                let text = typed(step);
                if !text.is_empty() {
                    out.push(Msg::text("user", text));
                }
            }
            "PLANNER_RESPONSE" => {
                waiting.clear();
                let content = step.get("content").and_then(Value::as_str).unwrap_or("").trim().to_string();
                let mut msg = Msg::text("assistant", content);
                for (k, call) in step.get("tool_calls").and_then(Value::as_array).into_iter().flatten().enumerate() {
                    let id = format!("agy_{index}_{k}");
                    let name = call.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()).unwrap_or("tool").to_string();
                    let args = match call.get("args") {
                        Some(Value::String(s)) => s.clone(),
                        None | Some(Value::Null) => "{}".into(),
                        Some(v) => v.to_string(),
                    };
                    waiting.push_back((id.clone(), name.clone()));
                    msg.calls.push((id, name, args));
                }
                if !msg.content.is_empty() || !msg.calls.is_empty() {
                    out.push(msg);
                }
            }
            "GENERIC" => {
                if let Some((id, name)) = waiting.pop_front() {
                    out.push(Msg::tool(id, Some(name), clip(&result_text(step))));
                }
            }
            _ => {}
        }
    }
    clock.done(&mut out);
    out
}

/// The steps of a transcript for listing: tool results and notes of the
/// harness (most of a transcript's bytes) only as their number and type.
fn light_steps(path: &Path) -> Vec<Value> {
    let Ok(bytes) = fs::read(path) else { return Vec::new() };
    let mut out = Vec::new();
    for line in bytes.split(|b| *b == b'\n') {
        let head = &line[..line.len().min(256)];
        if let (Some(kind @ ("GENERIC" | "SYSTEM_MESSAGE" | "CHECKPOINT" | "ERROR_MESSAGE")), Some(index)) = (head_str(head, "type"), head_num(head, "step_index")) {
            // A line cut short (still being written) is not a step yet.
            if line.trim_ascii_end().ends_with(b"}") {
                out.push(json!({ "step_index": index, "type": kind }));
            }
            continue;
        }
        if let Some(v) = lean_line(line) {
            out.push(v);
        }
    }
    out
}

/// A step with what listing needs: the arguments of its calls (most of a
/// response's bytes) are skipped, the calls only counted.
#[derive(serde::Deserialize)]
struct Lean {
    step_index: Option<Value>,
    #[serde(rename = "type")]
    kind: Option<Value>,
    source: Option<Value>,
    status: Option<Value>,
    content: Option<Value>,
    media: Option<Value>,
    tool_calls: Option<Vec<serde::de::IgnoredAny>>,
}

/// One step for listing, read the way [`read_lines`] reads a line.
fn lean_line(line: &[u8]) -> Option<Value> {
    let text = String::from_utf8_lossy(line);
    let t = text.trim().trim_start_matches('\u{feff}');
    if t.is_empty() {
        return None;
    }
    let lean: Lean = serde_json::from_str(t).ok().or_else(|| if t.contains("\\ud") || t.contains("\\uD") { serde_json::from_str(&super::lone_surrogates_replaced(t)).ok() } else { None })?;
    let calls = lean.tool_calls.map(|c| vec![json!({}); c.len()]);
    Some(json!({ "step_index": lean.step_index, "type": lean.kind, "source": lean.source, "status": lean.status, "content": lean.content, "media": lean.media, "tool_calls": calls }))
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// The value of `"key":"…"` near the start of a line.
fn head_str<'a>(head: &'a [u8], key: &str) -> Option<&'a str> {
    let pat = format!("\"{key}\":\"");
    let at = find(head, pat.as_bytes())? + pat.len();
    let end = head[at..].iter().position(|b| *b == b'"')?;
    std::str::from_utf8(&head[at..at + end]).ok()
}

/// The value of `"key":123` near the start of a line.
fn head_num(head: &[u8], key: &str) -> Option<i64> {
    let pat = format!("\"{key}\":");
    let at = find(head, pat.as_bytes())? + pat.len();
    let digits: Vec<u8> = head[at..].iter().copied().take_while(|b| b.is_ascii_digit()).collect();
    std::str::from_utf8(&digits).ok()?.parse().ok()
}

/// The messages of one conversation, as written (before `repair`).
pub(super) fn messages(path: &Path, _id: &str) -> Vec<Msg> {
    parse(&read_lines(path, None))
}

/// What changes when the conversation changes: its transcript.
pub(super) fn stamp(path: &Path, _id: &str) -> (i64, u64) {
    super::stamp(path)
}

#[cfg(test)]
mod tests {
    use super::super::repair;
    use super::*;

    fn roles(m: &[Msg]) -> Vec<&str> {
        m.iter().map(|x| x.role.as_str()).collect()
    }

    fn user(i: i64, text: &str) -> Value {
        json!({"step_index":i,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-09T05:00:29Z",
               "content":format!("<USER_REQUEST>\n{text}\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is …\n</ADDITIONAL_METADATA>")})
    }

    fn answer(i: i64, text: &str) -> Value {
        json!({"step_index":i,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","model":"m","thinking":"hidden thoughts","content":text})
    }

    fn result(i: i64, output: &str) -> Value {
        json!({"step_index":i,"source":"MODEL","type":"GENERIC","status":"DONE","content":format!("Created At: 2026-12-09T12:00:36+07:00\nCompleted At: 2026-12-09T12:00:37+07:00\n{output}")})
    }

    #[test]
    fn keeps_typed_text_and_drops_the_harness() {
        let steps = vec![
            json!({"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE",
                   "content":"<USER_REQUEST>\nfix the parser\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nOpen files: a.rs\n</ADDITIONAL_METADATA>\n<USER_SETTINGS_CHANGE>\nmode: plan\n</USER_SETTINGS_CHANGE>",
                   "media":[{"mime_type":"image/png","uri":"C:/Users/x/shot 1.png"},{"mime_type":"application/pdf","uri":"file:///c%3A/docs/a%25b.pdf"}]}),
            json!({"step_index":1,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","content":"The following is a <SYSTEM_MESSAGE> not actually sent by the user."}),
            answer(2, "  Looking at it.  "),
            json!({"step_index":3,"source":"SYSTEM","type":"CHECKPOINT","status":"DONE","content":"# Resuming from a compaction\nYou are …"}),
            json!({"step_index":4,"source":"SYSTEM","type":"ERROR_MESSAGE","status":"DONE","error":"503 overloaded"}),
            json!({"step_index":5,"source":"USER_IMPLICIT","type":"USER_INPUT","status":"DONE","content":"<USER_REQUEST>\nopened a.rs\n</USER_REQUEST>"}),
            json!({"step_index":6,"source":"MODEL","type":"PLANNER_RESPONSE","status":"ERROR","thinking":"cut off"}),
            json!({"step_index":7,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"no request tag <ADDITIONAL_METADATA>x</ADDITIONAL_METADATA>"}),
        ];
        let m = repair(parse(&steps));
        assert_eq!(roles(&m), ["user", "assistant", "user"]);
        assert_eq!(m[0].content, "fix the parser\n[image: shot 1.png]\n[file: a%b.pdf]");
        assert_eq!(m[1].content, "Looking at it.");
        assert_eq!(m[2].content, "no request tag");
    }

    #[test]
    fn calls_get_ids_and_their_results_in_order() {
        let steps = vec![
            user(0, "look at a.rs"),
            json!({"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":"Reading.","tool_calls":[
                {"name":"read_file","args":{"Path":"C:\\p\\a.rs"}},
                {"name":"run_command","args":{"CommandLine":"cargo check"}}]}),
            result(2, "fn a() {}"),
            json!({"step_index":3,"source":"MODEL","type":"GENERIC","status":"ERROR","error":"exit status 101",
                   "content":"Created At: x\nCompleted At: y\nEncountered error in step execution: exit status 101"}),
            json!({"step_index":4,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"run_command","args":{"CommandLine":"npm i"}}]}),
            json!({"step_index":5,"source":"MODEL","type":"GENERIC","status":"RUNNING","content":"Created At: x\nTool is running as a background task with id 7\npartial"}),
            // A result nobody asked for is dropped.
            result(6, "stray"),
            json!({"step_index":7,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"write_file","args":{"Path":"b.rs"}}]}),
        ];
        let m = repair(parse(&steps));
        assert_eq!(roles(&m), ["user", "assistant", "tool", "tool", "assistant", "tool", "assistant", "tool"]);
        assert_eq!(m[1].calls[0], ("agy_1_0".to_string(), "read_file".to_string(), r#"{"Path":"C:\\p\\a.rs"}"#.to_string()));
        assert_eq!(m[1].calls[1].0, "agy_1_1");
        assert_eq!((m[2].call_id.as_deref(), m[2].name.as_deref(), m[2].content.as_str()), (Some("agy_1_0"), Some("read_file"), "fn a() {}"));
        assert_eq!((m[3].call_id.as_deref(), m[3].content.as_str()), (Some("agy_1_1"), "Error: exit status 101"));
        assert_eq!(m[5].content, "Tool is running as a background task with id 7\npartial");
        // The last call has no result: `repair` gives it a placeholder.
        assert_eq!((m[7].call_id.as_deref(), m[7].content.as_str()), (Some("agy_7_0"), super::super::NO_RESULT));
    }

    #[test]
    fn a_step_written_again_drops_the_branch_it_replaced() {
        let steps = vec![
            user(0, "first"),
            answer(1, "one"),
            user(2, "old question"),
            answer(3, "old answer"),
            // Went back to step 2: the question was edited and sent again.
            user(2, "new question"),
            answer(3, "new answer"),
            answer(4, "more"),
        ];
        let m = repair(parse(&steps));
        let texts: Vec<&str> = m.iter().map(|x| x.content.as_str()).collect();
        assert_eq!(texts, ["first", "one", "new question", "new answer", "more"]);
    }

    /// A folder of its own under %TEMP%, removed when dropped.
    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_transcript(gemini: &Path, id: &str, steps: &[Value]) -> PathBuf {
        let path = transcript(gemini, APP_DIR, id);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text: String = steps.iter().map(|s| s.to_string() + "\n").collect();
        fs::write(&path, text).unwrap();
        path
    }

    #[test]
    fn lists_top_level_conversations_from_the_index() {
        let dir = Scratch(std::env::temp_dir().join(format!("punibot-agy-{}", uuid::Uuid::new_v4().simple())));
        let gemini = dir.0.join(".gemini");
        fs::create_dir_all(gemini.join(APP_DIR)).unwrap();
        {
            let db = rusqlite::Connection::open(gemini.join(APP_DIR).join("conversation_summaries.db")).unwrap();
            db.execute_batch(
                "CREATE TABLE conversation_summaries (conversation_id text, title text NOT NULL DEFAULT '', preview text NOT NULL DEFAULT '', step_count integer NOT NULL DEFAULT 0,
                   last_modified_time datetime NOT NULL, workspace_uris text NOT NULL, parent_conversation_id text NOT NULL DEFAULT '', nesting_depth integer NOT NULL DEFAULT 0,
                   winning_conversation_id text NOT NULL DEFAULT '', app_data_dir text NOT NULL DEFAULT '', PRIMARY KEY (conversation_id));
                 INSERT INTO conversation_summaries VALUES ('main', 'Convert To Rust', '', 6, '2040-01-02 03:04:05.0852088+00:00', '[\"file:///c%3A/Users/x/My%20proj\"]', '', 0, '', 'antigravity');
                 INSERT INTO conversation_summaries VALUES ('untitled', '', '', 2, '2020-01-01 00:00:00+00:00', '[]', '', 0, '', 'antigravity');
                 INSERT INTO conversation_summaries VALUES ('helper', '', '', 4, '2040-01-01 00:00:00+00:00', '[\"file:///c%3A/p\"]', 'main', 1, '', 'antigravity');
                 INSERT INTO conversation_summaries VALUES ('old-build', 'No transcript', '', 9, '2040-01-01 00:00:00+00:00', '[]', '', 0, '', 'antigravity');",
            )
            .unwrap();
        }
        write_transcript(
            &gemini,
            "main",
            &[
                user(0, "convert it"),
                json!({"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"read_file","args":{"Path":"a"}}]}),
                result(2, "text"),
                json!({"step_index":3,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","content":"The following is a <SYSTEM_MESSAGE> …"}),
                answer(4, "Done."),
                user(5, "thanks"),
            ],
        );
        let untitled = write_transcript(&gemini, "untitled", &[user(0, "  \nwhat does this repo do?\nmore"), answer(1, "It builds PUNI.")]);
        write_transcript(&gemini, "helper", &[user(0, "subtask"), answer(1, "ok")]);

        let list = list(&dir.0);
        let ids: Vec<&str> = list.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["main", "untitled"]);
        let main = &list[0];
        assert_eq!((main.cwd.as_deref(), main.title.as_deref(), main.turns), (Some(r"C:\Users\x\My proj"), Some("Convert To Rust"), Some(3)));
        assert_eq!(main.modified_ms, chrono::DateTime::parse_from_rfc3339("2040-01-02T03:04:05.085Z").unwrap().timestamp_millis());
        assert!(main.path.ends_with("brain/main/.system_generated/logs/transcript_full.jsonl"));
        let other = &list[1];
        // No title in the index: the first prompt; an old time there: the file's.
        assert_eq!((other.cwd.as_deref(), other.title.as_deref(), other.turns), (Some(""), Some("what does this repo do?"), Some(2)));
        assert_eq!(other.modified_ms, modified_ms(&untitled));
        // The listing counts what reading the whole transcript gives.
        assert_eq!(count_turns(&repair(messages(&main.path, &main.id))), 3);
    }

    #[test]
    fn workspace_uris_become_paths() {
        assert_eq!(path_of_uri("file:///c%3A/Users/PC/Downloads/agent"), r"C:\Users\PC\Downloads\agent");
        assert_eq!(path_of_uri("file:///d:/"), r"D:\");
        assert_eq!(path_of_uri("file:///home/x/p%C3%A9"), "/home/x/pé");
        assert_eq!(path_of_uri("file://server/share/x"), r"\\server\share\x");
        assert_eq!(path_of_uri("vscode-remote://wsl+u/home/x"), "");
        assert_eq!(cwd_of(r#"["vscode-remote://ssh/x", "file:///c%3A/p"]"#), r"C:\p");
        assert_eq!(cwd_of("not json"), "");
        assert_eq!(head_num(br#"{"step_index":42,"source":"MODEL","type":"GENERIC""#, "step_index"), Some(42));
        assert_eq!(head_str(br#"{"step_index":42,"source":"MODEL","type":"GENERIC""#, "type"), Some("GENERIC"));
    }
}
