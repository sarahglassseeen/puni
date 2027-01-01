//! Qoder: the desktop app keeps every chat in one SQLite database,
//! `%APPDATA%\com.qoder.app.<channel>\main.sqlite` (tables `chat_sessions` and
//! `chat_session_messages`), and the `qodercli` agent inside it, run on its
//! own, writes Claude Code's transcript format to
//! `~/.qoder/projects/<folder>/<session>.jsonl` (`QODER_CONFIG_DIR`, else
//! `<QODER_CLI_HOME>/.qoder`). A chat of the app has the same id as its CLI
//! transcript, so a transcript whose id the database knows is left out.
//!
//! In the database a user prompt is a row whose `message_id` is its
//! `turn_id`; the whole answer of a turn is one row `assistant:<turn>`, its
//! `parts` in time order (`text`, `thinking`, `tool` with call and result in
//! one part, `hook`, `contextCompression`); a background task's report comes
//! as `assistant:task-notification:<call>`; hook and permission rows have the
//! role `system`. Three payload versions mix, even in one chat: the legacy one
//! and v1 carry `role` and `text` in the payload, v2 has the role in its column
//! and the text only in `parts`. A sub-agent's steps are parts whose
//! `parentToolUseId` names the `Agent` call they belong to (its result is the
//! report). A prompt edited and sent again leaves the old turn in
//! `chat_session_input_replacements`.

use rusqlite::types::ValueRef;
use rusqlite::Connection;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use super::{clip, open_db, read_lines, strip_envelopes, Candidate, Msg};

const SOURCE: &str = "qoder";

/// Conversations of Qoder, newest first.
pub(super) fn list(base: &Path) -> Vec<Candidate> {
    list_in(&app_roots(base), &cli_dirs(base))
}

/// The messages of one conversation, as written (before `repair`): `id` is
/// the session id in the database at `path`, empty for a CLI transcript.
pub(super) fn messages(path: &Path, id: &str) -> Vec<Msg> {
    if id.is_empty() || path.extension().is_some_and(|e| e.eq_ignore_ascii_case("jsonl")) {
        return jsonl_messages(path);
    }
    db_messages(path, id)
}

/// What changes when the conversation changes: for a chat of the database,
/// (when it or its newest row last changed, its number of rows with the
/// database's revision counter of that chat in the upper half).
pub(super) fn stamp(path: &Path, id: &str) -> (i64, u64) {
    if id.is_empty() || path.extension().is_some_and(|e| e.eq_ignore_ascii_case("jsonl")) {
        return super::stamp(path);
    }
    db_stamp(path, id).unwrap_or((0, 0))
}

// ---------------------------------------------------------------------------
// Where things are

/// Electron's roaming folder (`%APPDATA%`); `<home>/AppData/Roaming` while
/// tests point the home folder somewhere else.
fn roaming(base: &Path) -> PathBuf {
    let fallback = base.join("AppData").join("Roaming");
    if std::env::var_os("PUNIBOT_FOREIGN_HOME").is_some() {
        return fallback;
    }
    std::env::var_os("APPDATA").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or(fallback)
}

/// The folders that may hold `com.qoder.app.*`.
fn app_roots(base: &Path) -> Vec<PathBuf> {
    let mut roots = vec![roaming(base)];
    if !cfg!(windows) {
        roots.push(base.join("Library").join("Application Support"));
        roots.push(base.join(".config"));
    }
    roots
}

/// qodercli's folders: `QODER_CONFIG_DIR`, else `<QODER_CLI_HOME>/.qoder`,
/// else `~/.qoder`; the Chinese build's `.qoder-cn` beside it.
fn cli_dirs(base: &Path) -> Vec<PathBuf> {
    let home = super::env_dir("QODER_CLI_HOME").unwrap_or_else(|| base.to_path_buf());
    let mut dirs = vec![super::env_dir("QODER_CONFIG_DIR").unwrap_or_else(|| home.join(".qoder")), super::env_dir("QODERCN_CONFIG_DIR").unwrap_or_else(|| home.join(".qoder-cn"))];
    dirs.dedup();
    dirs
}

/// The app's databases: `<root>/com.qoder.app.<channel>/main.sqlite` (never
/// its `.pre-migration-backup`, which repeats chats of the database).
fn databases(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for root in roots {
        for dir in super::subdirs(root) {
            let name = dir.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
            let db = dir.join("main.sqlite");
            if name.starts_with("com.qoder") && db.is_file() {
                out.push(db);
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

fn list_in(roots: &[PathBuf], cli: &[PathBuf]) -> Vec<Candidate> {
    let mut out = Vec::new();
    // Every id the app knows, deleted chats too: their CLI copy stays out.
    let mut known: HashSet<String> = HashSet::new();
    for db in databases(roots) {
        out.extend(list_db(&db, &mut known));
    }
    for dir in cli {
        for folder in super::subdirs(&dir.join("projects")) {
            for path in super::files_in(&folder, "jsonl") {
                let stem = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
                let valid = stem.chars().next().is_some_and(|c| c.is_ascii_alphanumeric()) && stem.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
                if !valid || stem.starts_with("agent-") || known.contains(&stem) {
                    continue;
                }
                let mut c = Candidate::file(SOURCE, path);
                c.cwd = jsonl_cwd(&c.path);
                out.push(c);
            }
        }
    }
    out.sort_by_key(|c| std::cmp::Reverse(c.modified_ms));
    out
}

// ---------------------------------------------------------------------------
// The desktop app's database

/// The columns of a table (none when it does not exist).
fn columns(conn: &Connection, table: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    if let Ok(mut st) = conn.prepare(&format!("PRAGMA table_info({table})")) {
        if let Ok(rows) = st.query_map([], |r| r.get::<_, String>(1)) {
            out.extend(rows.flatten());
        }
    }
    out
}

fn has_table(conn: &Connection, name: &str) -> bool {
    conn.query_row("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1", [name], |_| Ok(())).is_ok()
}

/// Milliseconds since 1970 out of a time column (integer milliseconds in
/// every version seen, though declared `TIMESTAMP`; ISO text is read too).
fn millis(v: ValueRef) -> i64 {
    match v {
        ValueRef::Integer(i) => i,
        ValueRef::Real(f) => f as i64,
        ValueRef::Text(t) => {
            let s = String::from_utf8_lossy(t);
            s.trim().parse::<i64>().ok().or_else(|| iso_ms(&s)).unwrap_or(0)
        }
        _ => 0,
    }
}

fn iso_ms(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s.trim()).ok().map(|d| d.timestamp_millis())
}

/// The chats of one database (not deleted, not side chats or automation
/// runs), with what the listing needs, read from indexes and small columns.
fn list_db(db: &Path, known: &mut HashSet<String>) -> Vec<Candidate> {
    let Some(conn) = open_db(db) else { return Vec::new() };
    let s_cols = columns(&conn, "chat_sessions");
    if !s_cols.contains("session_id") || columns(&conn, "chat_session_messages").is_empty() {
        return Vec::new();
    }
    if let Ok(mut st) = conn.prepare("SELECT session_id FROM chat_sessions") {
        if let Ok(rows) = st.query_map([], |r| r.get::<_, String>(0)) {
            known.extend(rows.flatten());
        }
    }
    let col = |c: &str, absent: &str| if s_cols.contains(c) { format!("s.{c}") } else { absent.to_string() };
    let mut filter = String::new();
    if s_cols.contains("deleted_at") {
        filter.push_str(" AND s.deleted_at IS NULL");
    }
    if s_cols.contains("session_kind") {
        filter.push_str(" AND IFNULL(s.session_kind, 'standard') = 'standard'");
    }
    let replaced = if has_table(&conn, "chat_session_input_replacements") {
        " AND IFNULL(m.turn_id, '') NOT IN (SELECT r.replaced_turn_id FROM chat_session_input_replacements r WHERE r.session_id = s.session_id)"
    } else {
        ""
    };
    // The newest row by `sequence` stands for the newest change: reading
    // `updated_at` of every row would walk through every payload (one turn
    // can be megabytes), and on this PC the two never differed.
    let sql = format!(
        "SELECT s.session_id, {title}, {cwd}, {extra}, {updated}, \
         (SELECT m.updated_at FROM chat_session_messages m WHERE m.session_id = s.session_id ORDER BY m.sequence DESC LIMIT 1), \
         (SELECT COUNT(*) FROM chat_session_messages m WHERE m.session_id = s.session_id AND m.message_id = m.turn_id{replaced}), \
         (SELECT COUNT(*) FROM chat_session_messages m WHERE m.session_id = s.session_id AND m.message_id LIKE 'assistant:%'{replaced}) \
         FROM chat_sessions s WHERE 1 = 1{filter}",
        title = col("title", "''"),
        cwd = col("cwd", "''"),
        extra = col("extra_json", "'{}'"),
        updated = col("updated_at", "0"),
    );
    let Ok(mut st) = conn.prepare(&sql) else { return Vec::new() };
    let rows = st.query_map([], |r| {
        let text = |i: usize| -> String {
            match r.get_ref(i) {
                Ok(ValueRef::Text(t)) => String::from_utf8_lossy(t).to_string(),
                _ => String::new(),
            }
        };
        let id = text(0);
        let title = text(1);
        let cwd = text(2);
        let extra = text(3);
        let updated = r.get_ref(4).map(millis).unwrap_or(0);
        let last = r.get_ref(5).map(millis).unwrap_or(0);
        let users: i64 = r.get(6).unwrap_or(0);
        let answers: i64 = r.get(7).unwrap_or(0);
        Ok((id, title, cwd, extra, updated.max(last), users, answers))
    });
    let Ok(rows) = rows else { return Vec::new() };
    let mut out = Vec::new();
    for (id, title, cwd, extra, modified, users, answers) in rows.flatten() {
        if id.is_empty() {
            continue;
        }
        let provisional = serde_json::from_str::<Value>(&extra).ok().and_then(|e| e.get("provisionalTitle").and_then(Value::as_str).map(str::to_string)).unwrap_or_default();
        let title = [title, provisional].into_iter().map(|t| t.trim().to_string()).find(|t| !t.is_empty()).map(|t| t.chars().take(80).collect::<String>());
        let turns = if users > 0 { (users + answers).max(0) as usize } else { 0 };
        out.push(Candidate { source: SOURCE, path: db.to_path_buf(), id, modified_ms: modified, cwd: Some(cwd.trim_start_matches(r"\\?\").to_string()), title, turns: Some(turns) });
    }
    out
}

/// See [`stamp`]. Without the revision table (older databases) the newest
/// `updated_at` of all the chat's rows is read instead of the last row's.
fn db_stamp(db: &Path, id: &str) -> Option<(i64, u64)> {
    let conn = open_db(db)?;
    let session = conn.query_row("SELECT updated_at FROM chat_sessions WHERE session_id = ?1", [id], |r| Ok(millis(r.get_ref(0)?))).unwrap_or(0);
    let rows: i64 = conn.query_row("SELECT COUNT(*) FROM chat_session_messages WHERE session_id = ?1", [id], |r| r.get(0)).ok()?;
    let revision: Option<i64> = has_table(&conn, "chat_session_history_revisions").then(|| conn.query_row("SELECT revision FROM chat_session_history_revisions WHERE session_id = ?1", [id], |r| r.get(0)).unwrap_or(0));
    let newest = if revision.is_some() {
        "SELECT updated_at FROM chat_session_messages WHERE session_id = ?1 ORDER BY sequence DESC LIMIT 1"
    } else {
        "SELECT MAX(updated_at) FROM chat_session_messages WHERE session_id = ?1"
    };
    let last = conn.query_row(newest, [id], |r| Ok(millis(r.get_ref(0)?))).unwrap_or(0);
    let size = ((rows.max(0) as u64) & 0xFFFF_FFFF) | ((revision.unwrap_or(0).max(0) as u64) << 32);
    Some((session.max(last), size))
}

/// One row of `chat_session_messages`.
struct Row {
    message_id: String,
    turn_id: String,
    /// The `role` column (newer databases); else the payload's.
    role: Option<String>,
    payload: Value,
}

fn parse_payload(text: &str) -> Value {
    serde_json::from_str(text).or_else(|e| if text.contains("\\ud") || text.contains("\\uD") { serde_json::from_str(&super::lone_surrogates_replaced(text)) } else { Err(e) }).unwrap_or(Value::Null)
}

fn db_messages(db: &Path, session: &str) -> Vec<Msg> {
    let Some(conn) = open_db(db) else { return Vec::new() };
    let m_cols = columns(&conn, "chat_session_messages");
    if m_cols.is_empty() {
        return Vec::new();
    }
    let mut replaced_turns: HashSet<String> = HashSet::new();
    let mut replaced_messages: HashSet<String> = HashSet::new();
    if has_table(&conn, "chat_session_input_replacements") {
        if let Ok(mut st) = conn.prepare("SELECT replaced_message_id, replaced_turn_id FROM chat_session_input_replacements WHERE session_id = ?1") {
            if let Ok(rows) = st.query_map([session], |r| Ok((r.get::<_, String>(0).unwrap_or_default(), r.get::<_, String>(1).unwrap_or_default()))) {
                for (m, t) in rows.flatten() {
                    replaced_messages.insert(m);
                    replaced_turns.insert(t);
                }
            }
        }
    }
    let images = generated_images(&conn, db, session);
    let role = if m_cols.contains("role") { "role" } else { "NULL" };
    let time = if m_cols.contains("updated_at") { "updated_at" } else { "NULL" };
    let sql = format!("SELECT message_id, IFNULL(turn_id, ''), {role}, payload_json, {time} FROM chat_session_messages WHERE session_id = ?1 ORDER BY sequence");
    let Ok(mut st) = conn.prepare(&sql) else { return Vec::new() };
    let Ok(mut rows) = st.query([session]) else { return Vec::new() };
    let mut b = Builder { images, ..Builder::default() };
    let mut clock = super::Clock::default();
    // One row at a time: a turn's payload can be megabytes.
    while let Ok(Some(r)) = rows.next() {
        let text = |i: usize| -> Option<String> {
            match r.get_ref(i) {
                Ok(ValueRef::Text(t)) => Some(String::from_utf8_lossy(t).to_string()),
                _ => None,
            }
        };
        let row = Row { message_id: text(0).unwrap_or_default(), turn_id: text(1).unwrap_or_default(), role: text(2), payload: parse_payload(&text(3).unwrap_or_default()) };
        if replaced_messages.contains(&row.message_id) || (!row.turn_id.is_empty() && replaced_turns.contains(&row.turn_id)) {
            continue;
        }
        clock.tick_at(&mut b.out, r.get_ref(4).ok().map(millis).filter(|t| *t > 0));
        b.row(&row);
    }
    clock.done(&mut b.out);
    b.out
}

/// The pictures Qoder's `ImageGen` made in a chat, by tool call id: files in
/// `chat-generated-images/v1/` beside the database.
fn generated_images(conn: &Connection, db: &Path, session: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    if !has_table(conn, "chat_session_generated_images") {
        return out;
    }
    let sql = if has_table(conn, "chat_generated_image_assets") {
        "SELECT g.tool_id, g.asset_id, IFNULL(a.mime_type, '') FROM chat_session_generated_images g LEFT JOIN chat_generated_image_assets a ON a.asset_id = g.asset_id WHERE g.session_id = ?1"
    } else {
        "SELECT tool_id, asset_id, '' FROM chat_session_generated_images WHERE session_id = ?1"
    };
    let folder = db.parent().unwrap_or(Path::new("")).join("chat-generated-images").join("v1");
    let Ok(mut st) = conn.prepare(sql) else { return out };
    let Ok(rows) = st.query_map([session], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2).unwrap_or_default()))) else { return out };
    for (tool, asset, mime) in rows.flatten() {
        if asset.is_empty() || !asset.chars().all(|c| c.is_ascii_alphanumeric()) {
            continue;
        }
        let ext = match mime.as_str() {
            "image/jpeg" => "jpg",
            "image/gif" => "gif",
            "image/webp" => "webp",
            _ => "png",
        };
        let file = folder.join(format!("{asset}.{ext}"));
        if file.is_file() {
            out.insert(tool, file.to_string_lossy().to_string());
        }
    }
    out
}

/// `[@PPT](plugin://Presentations@qoder-marketplace)`, a mention picked in
/// Qoder's composer, as it reads there: `@PPT`.
fn mentions(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find("[@") {
        let after = &rest[i + 2..];
        let parsed = after.find("](").and_then(|j| {
            let label = &after[..j];
            if label.is_empty() || label.contains(['[', ']', '\n']) {
                return None;
            }
            let tail = &after[j + 2..];
            let k = tail.find(')')?;
            let url = &tail[..k];
            (url.contains("://") && !url.contains(char::is_whitespace)).then_some((label, j + 2 + k + 1))
        });
        match parsed {
            Some((label, used)) => {
                out.push_str(&rest[..i]);
                out.push('@');
                out.push_str(label);
                rest = &after[used..];
            }
            None => {
                out.push_str(&rest[..i + 2]);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Whether a part belongs to a sub-agent's run.
fn in_subagent(part: &Value) -> bool {
    let named = |v: Option<&Value>| v.and_then(Value::as_str).is_some_and(|s| !s.is_empty());
    named(part.get("parentToolUseId")) || named(part.pointer("/tool/parentToolUseId"))
}

fn when(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::String(s) => iso_ms(s),
        Value::Number(n) => n.as_i64(),
        _ => None,
    }
}

/// The result of a tool part as the model saw it; `None` for a call that
/// never finished (`repair` gives it a placeholder).
fn tool_result(tool: &Value, image: Option<&String>) -> Option<String> {
    let status = tool.get("status").and_then(Value::as_str).unwrap_or("");
    let mut body = match tool.get("response") {
        Some(Value::String(s)) => s.clone(),
        None | Some(Value::Null) => String::new(),
        Some(v) => v.to_string(),
    };
    if body.trim().is_empty() {
        body = tool.pointer("/shellOutput/text").and_then(Value::as_str).unwrap_or("").to_string();
    }
    let mut notes = Vec::new();
    match tool.get("resultImages").and_then(Value::as_array).map_or(0, Vec::len) {
        0 => {}
        1 => notes.push("[image]".to_string()),
        n => notes.push(format!("[{n} images]")),
    }
    if let Some(p) = image {
        notes.push(format!("[Generated image: {p}]"));
    }
    if body.trim().is_empty() && notes.is_empty() {
        let unfinished = matches!(status, "running" | "pending" | "queued") || tool.pointer("/resultMeta/nonExecutionKind").and_then(Value::as_str) == Some("interrupted");
        if unfinished {
            return None;
        }
        body = if status == "failed" { "(failed without output)" } else { "(no output)" }.to_string();
    }
    let mut text = clip(&body);
    for n in notes {
        if !text.trim().is_empty() {
            text.push('\n');
        }
        text.push_str(&n);
    }
    if status == "failed" && !text.starts_with("Error") {
        text = format!("Error: {text}");
    }
    Some(text)
}

/// Turns rows, in order, into messages.
#[derive(Default)]
struct Builder {
    out: Vec<Msg>,
    images: HashMap<String, String>,
    /// The model step being built: its words and calls, then the results.
    step: Option<Msg>,
    results: Vec<Msg>,
    /// When the first of the step's calls finished: a call started after
    /// that belongs to the next step.
    first_done: Option<i64>,
}

impl Builder {
    fn flush(&mut self) {
        if let Some(m) = self.step.take() {
            if !m.content.trim().is_empty() || !m.calls.is_empty() {
                self.out.push(m);
            }
        }
        self.out.append(&mut self.results);
        self.first_done = None;
    }

    fn current(&mut self) -> &mut Msg {
        self.step.get_or_insert_with(|| Msg::text("assistant", String::new()))
    }

    fn has_calls(&self) -> bool {
        self.step.as_ref().is_some_and(|m| !m.calls.is_empty())
    }

    fn row(&mut self, row: &Row) {
        let p = &row.payload;
        let role = row
            .role
            .clone()
            .filter(|r| !r.is_empty())
            .or_else(|| p.get("role").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_else(|| {
                if row.message_id == row.turn_id {
                    "user".into()
                } else if row.message_id.starts_with("assistant:") {
                    "assistant".into()
                } else {
                    "system".into()
                }
            });
        if row.message_id.starts_with("hook-activity:") {
            return;
        }
        match role.as_str() {
            "user" => self.user(p),
            "assistant" => self.assistant(p),
            // Hooks, permission notes.
            _ => {}
        }
    }

    fn user(&mut self, p: &Value) {
        self.flush();
        let text = match p.get("text") {
            Some(Value::String(s)) => s.clone(),
            _ => p.get("parts").and_then(Value::as_array).into_iter().flatten().filter(|x| x.get("type").and_then(Value::as_str) == Some("text")).filter_map(|x| x.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n"),
        };
        let mut text = strip_envelopes(&mentions(&text));
        for a in p.get("attachments").and_then(Value::as_array).into_iter().flatten() {
            let name = a.get("name").and_then(Value::as_str).filter(|n| !n.trim().is_empty()).or_else(|| a.get("kind").and_then(Value::as_str)).unwrap_or("file");
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&format!("[Attachment: {name}]"));
        }
        if text.trim().is_empty() {
            return;
        }
        // A prompt sent again after one that got no answer is one prompt.
        if self.out.last().is_some_and(|m| m.role == "user" && m.content == text) {
            return;
        }
        self.out.push(Msg::text("user", text));
    }

    fn assistant(&mut self, p: &Value) {
        self.flush();
        let fallback: Vec<Value>;
        let parts: &[Value] = match p.get("parts").and_then(Value::as_array) {
            Some(parts) => parts,
            // A row without parts (not seen): its `tools` and `text`.
            None => {
                let mut v: Vec<Value> = p.get("tools").and_then(Value::as_array).into_iter().flatten().map(|t| serde_json::json!({ "type": "tool", "tool": t })).collect();
                if let Some(t) = p.get("text").and_then(Value::as_str) {
                    v.push(serde_json::json!({ "type": "text", "text": t }));
                }
                fallback = v;
                &fallback
            }
        };
        for part in parts {
            if in_subagent(part) {
                continue;
            }
            match part.get("type").and_then(Value::as_str) {
                Some("text") => {
                    let t = part.get("text").and_then(Value::as_str).unwrap_or("");
                    if t.trim().is_empty() {
                        continue;
                    }
                    if self.has_calls() {
                        self.flush();
                    }
                    let m = self.current();
                    if !m.content.is_empty() {
                        m.content.push_str("\n\n");
                    }
                    m.content.push_str(t.trim_end());
                }
                // The model thinks again: the next step begins.
                Some("thinking") if self.has_calls() => self.flush(),
                Some("tool") => {
                    let Some(tool) = part.get("tool") else { continue };
                    let started = when(tool.get("startedAt"));
                    if self.has_calls() && started.zip(self.first_done).is_some_and(|(s, d)| s >= d) {
                        self.flush();
                    }
                    let id = tool.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                    let name = tool.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()).unwrap_or("tool").to_string();
                    let args = match tool.get("input") {
                        Some(Value::String(s)) => s.clone(),
                        None | Some(Value::Null) => "{}".to_string(),
                        Some(v) => v.to_string(),
                    };
                    self.current().calls.push((id.clone(), name.clone(), args));
                    if let Some(done) = when(tool.get("completedAt")) {
                        self.first_done = Some(self.first_done.map_or(done, |d| d.min(done)));
                    }
                    if let Some(body) = tool_result(tool, self.images.get(&id)) {
                        self.results.push(Msg::tool(id, Some(name), body));
                    }
                }
                // Hooks, context compression markers.
                _ => {}
            }
        }
        self.flush();
    }
}

// ---------------------------------------------------------------------------
// qodercli transcripts (Claude Code's format)

/// The working folder of a transcript, from its first lines.
fn jsonl_cwd(path: &Path) -> Option<String> {
    let head = read_lines(path, Some(64 * 1024));
    head.iter()
        .find_map(|v| v.get("cwd").and_then(Value::as_str).or_else(|| v.get("relocatedCwd").and_then(Value::as_str)).filter(|c| !c.trim().is_empty()).map(str::to_string))
}

fn jsonl_messages(path: &Path) -> Vec<Msg> {
    let lines: Vec<Value> = read_lines(path, None)
        .into_iter()
        .filter(|v| {
            let yes = |k: &str| v.get(k).and_then(Value::as_bool) == Some(true);
            // Compaction summaries, lines meant only for the transcript view.
            !yes("isCompactSummary") && !yes("isVisibleInTranscriptOnly")
        })
        .collect();
    let mut msgs = super::parse_claude(&on_branch(&lines));
    msgs.retain(|m| !(m.role == "user" && m.content.starts_with("[Request interrupted by user")));
    msgs
}

fn uuid_of(v: &Value) -> Option<&str> {
    v.get("uuid").and_then(Value::as_str).filter(|u| !u.is_empty())
}

/// The record a record follows: `parentUuid`, else (after a compaction)
/// `logicalParentUuid`.
fn parent_of(v: &Value) -> Option<&str> {
    v.get("parentUuid").and_then(Value::as_str).or_else(|| v.get("logicalParentUuid").and_then(Value::as_str)).filter(|u| !u.is_empty())
}

/// Whether the parents of `start` (not on the chain itself) meet the chain:
/// then it lies on a branch the conversation left.
fn meets_chain<'a>(start: &'a str, by_id: &HashMap<&'a str, &'a Value>, chain: &HashSet<&'a str>, memo: &mut HashMap<&'a str, bool>) -> bool {
    let mut path: Vec<&'a str> = Vec::new();
    let mut cur = Some(start);
    let mut result = false;
    while let Some(u) = cur {
        if chain.contains(u) {
            result = true;
            break;
        }
        if let Some(&known) = memo.get(u) {
            result = known;
            break;
        }
        if path.contains(&u) || path.len() > by_id.len() {
            break;
        }
        path.push(u);
        cur = by_id.get(u).copied().and_then(parent_of);
    }
    for u in path {
        memo.insert(u, result);
    }
    result
}

/// The records of the branch the conversation ended on. The leaf is the
/// newest `active-leaf` record's, else the newest message; what branches off
/// its line of parents (an edited prompt's old answer, a regenerated reply)
/// is left out. Kept anyway: parts of one API message written as siblings
/// (parallel tool calls) and the results of calls that are kept; records
/// that never meet the line (before a compaction without a link) stay.
fn on_branch(lines: &[Value]) -> Vec<Value> {
    let ty = |v: &Value| v.get("type").and_then(Value::as_str).unwrap_or("").to_string();
    let by_id: HashMap<&str, &Value> = lines.iter().filter_map(|v| uuid_of(v).map(|u| (u, v))).collect();
    if by_id.is_empty() {
        return lines.to_vec();
    }
    let message = |v: &Value| {
        let yes = |k: &str| v.get(k).and_then(Value::as_bool) == Some(true);
        matches!(ty(v).as_str(), "user" | "assistant") && !yes("isSidechain") && !yes("isMeta") && v.get("teamName").is_none()
    };
    let explicit = lines.iter().rev().find(|v| ty(v) == "active-leaf").and_then(|v| v.get("leafUuid").and_then(Value::as_str)).filter(|u| by_id.contains_key(u));
    let Some(leaf) = explicit.or_else(|| lines.iter().rev().filter(|v| message(v)).find_map(uuid_of)) else {
        return lines.to_vec();
    };
    let mut chain: HashSet<&str> = HashSet::new();
    let mut cur = Some(leaf);
    while let Some(u) = cur {
        if !chain.insert(u) {
            break;
        }
        cur = by_id.get(u).copied().and_then(parent_of);
    }
    let message_id = |v: &Value| v.pointer("/message/id").and_then(Value::as_str).map(str::to_string);
    let chain_messages: HashSet<String> = chain.iter().filter_map(|u| by_id.get(u).copied()).filter(|v| ty(v) == "assistant").filter_map(message_id).collect();
    let mut memo: HashMap<&str, bool> = HashMap::new();
    let mut calls: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for v in lines {
        let Some(u) = uuid_of(v) else {
            out.push(v.clone());
            continue;
        };
        let parts = v.pointer("/message/content").and_then(Value::as_array);
        let keep = chain.contains(u)
            || !meets_chain(u, &by_id, &chain, &mut memo)
            || (ty(v) == "assistant" && message_id(v).is_some_and(|m| chain_messages.contains(&m)))
            || (ty(v) == "user"
                && parts.is_some_and(|ps| {
                    !ps.is_empty() && ps.iter().all(|p| p.get("type").and_then(Value::as_str) == Some("tool_result") && p.get("tool_use_id").and_then(Value::as_str).is_some_and(|id| calls.contains(id)))
                }));
        if !keep {
            continue;
        }
        if ty(v) == "assistant" {
            for p in parts.into_iter().flatten().filter(|p| p.get("type").and_then(Value::as_str) == Some("tool_use")) {
                if let Some(id) = p.get("id").and_then(Value::as_str) {
                    calls.insert(id.to_string());
                }
            }
        }
        out.push(v.clone());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("puni-qoder-{tag}-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A database with the columns of Qoder's schema 85 that are read here.
    fn make_db(path: &Path) -> Connection {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE chat_sessions (session_id TEXT PRIMARY KEY, session_kind TEXT NOT NULL DEFAULT 'standard', title TEXT NOT NULL, cwd TEXT NOT NULL,
                extra_json TEXT NOT NULL DEFAULT '{}', created_at TIMESTAMP NOT NULL, updated_at TIMESTAMP NOT NULL, archived INTEGER NOT NULL DEFAULT 0, deleted_at TIMESTAMP);
             CREATE TABLE chat_session_messages (session_id TEXT NOT NULL, message_id TEXT NOT NULL, turn_id TEXT, sequence INTEGER NOT NULL, payload_json TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'completed', source TEXT NOT NULL, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, role TEXT, subtype TEXT,
                runtime_input_state TEXT, payload_schema_version INTEGER, PRIMARY KEY (session_id, message_id));
             CREATE UNIQUE INDEX chat_session_messages_sequence ON chat_session_messages(session_id, sequence);
             CREATE TABLE chat_session_input_replacements (session_id TEXT NOT NULL, input_id TEXT NOT NULL, replaced_message_id TEXT NOT NULL, replaced_turn_id TEXT NOT NULL,
                root_turn_id TEXT NOT NULL, PRIMARY KEY(session_id, input_id));
             CREATE TABLE chat_session_history_revisions (session_id TEXT PRIMARY KEY, revision INTEGER NOT NULL DEFAULT 0);",
        )
        .unwrap();
        conn
    }

    #[allow(clippy::too_many_arguments)]
    fn add_row(conn: &Connection, session: &str, seq: i64, message_id: &str, turn_id: &str, role: Option<&str>, version: Option<i64>, payload: Value, at: i64) {
        conn.execute(
            "INSERT INTO chat_session_messages (session_id, message_id, turn_id, sequence, payload_json, source, created_at, updated_at, role, payload_schema_version) VALUES (?1, ?2, ?3, ?4, ?5, 'sdk-projection', ?6, ?6, ?7, ?8)",
            rusqlite::params![session, message_id, turn_id, seq, payload.to_string(), at, role, version],
        )
        .unwrap();
        conn.execute("INSERT INTO chat_session_history_revisions (session_id, revision) VALUES (?1, 1) ON CONFLICT(session_id) DO UPDATE SET revision = revision + 1", [session]).unwrap();
    }

    fn tool(id: &str, name: &str, status: &str, started: &str, done: Option<&str>, response: Option<&str>) -> Value {
        let mut t = json!({"id": id, "name": name, "input": {"arg": id}, "status": status, "parentToolUseId": null, "startedAt": started});
        if let Some(d) = done {
            t["completedAt"] = json!(d);
        }
        if let Some(r) = response {
            t["response"] = json!(r);
        }
        json!({"id": format!("tool:{id}"), "type": "tool", "tool": t})
    }

    /// One chat in all three payload versions, with hooks, thinking, a
    /// sub-agent, an edited prompt, a retried prompt, an unfinished call, a
    /// picture and a background report; and the chats the listing leaves out.
    fn fill(conn: &Connection) {
        let s = |id: &str, kind: &str, title: &str, extra: Value, updated: i64, deleted: Option<i64>| {
            conn.execute(
                "INSERT INTO chat_sessions (session_id, session_kind, title, cwd, extra_json, created_at, updated_at, deleted_at) VALUES (?1, ?2, ?3, 'C:\\p', ?4, 1, ?5, ?6)",
                rusqlite::params![id, kind, title, extra.to_string(), updated, deleted],
            )
            .unwrap();
        };
        s("s1", "standard", "", json!({"provisionalTitle": "fix the bug…"}), 1_000, None);
        s("s2", "standard", "Gone", json!({}), 5_000, Some(6_000));
        s("s3", "sideChat", "Side", json!({}), 5_000, None);
        s("s4", "standard", "Empty", json!({}), 500, None);
        for (other, t) in [("s2", "x2"), ("s3", "x3")] {
            add_row(conn, other, 1, t, t, Some("user"), Some(2), json!({"parts": [{"id": "a", "type": "text", "text": "hidden"}]}), 5_000);
        }
        // Legacy user prompt: text in the payload, a mention, a picture, a harness tag.
        add_row(conn, "s1", 1, "t1", "t1", None, None, json!({"id": "t1", "role": "user", "turnId": "t1", "text": "fix the bug in [@PPT](plugin://Presentations@qoder-marketplace)<system-reminder>be brief</system-reminder>", "tools": [],
            "attachments": [{"id": "i", "kind": "image", "name": "shot.png", "size": "10", "mimeType": "image/png", "data": "AAAA", "source": "paste"}]}), 1_100);
        add_row(conn, "s1", 2, "hook-activity:h1", "t1", None, None, json!({"id": "h1", "role": "system", "subtype": "hook_activity", "text": "", "tools": [], "parts": [{"id": "hook:1", "type": "hook", "hook": {"event": "SessionStart"}}]}), 1_101);
        let read = tool("c1", "Read", "completed", "2026-11-18T07:00:00.000Z", Some("2026-11-18T07:00:01.000Z"), Some("fn a"));
        let bash = tool("c2", "Bash", "failed", "2026-11-18T07:00:00.500Z", Some("2026-11-18T07:00:02.000Z"), Some("Exit code 1"));
        let mut sub = tool("c9", "Read", "completed", "2026-11-18T07:00:04.000Z", Some("2026-11-18T07:00:05.000Z"), Some("inside"));
        sub["tool"]["parentToolUseId"] = json!("c3");
        let agent = tool("c3", "Agent", "completed", "2026-11-18T07:00:03.000Z", Some("2026-11-18T07:00:09.000Z"), Some("the helper's report"));
        let parts = json!([
            {"id": "hook:2", "type": "hook", "hook": {"event": "UserPromptSubmit"}},
            {"id": "x:thinking:0", "type": "thinking", "text": "hmm", "parentToolUseId": null},
            {"id": "x:text:0", "type": "text", "text": "Looking.", "parentToolUseId": null},
            read, bash,
            {"id": "x:thinking:1", "type": "thinking", "text": "next", "parentToolUseId": null},
            agent, sub,
            {"id": "y:text:0", "type": "text", "text": "helper words", "parentToolUseId": "c3"},
            {"id": "z:compress", "type": "contextCompression", "status": "completed"},
            {"id": "x:text:1", "type": "text", "text": "Fixed.", "parentToolUseId": null}
        ]);
        // Legacy rows repeat the parts in `text` and `tools`: read once.
        add_row(conn, "s1", 3, "assistant:t1", "t1", None, None, json!({"id": "assistant:t1", "role": "assistant", "turnId": "t1", "text": "Looking.\n\nFixed.", "tools": [read["tool"], bash["tool"]], "parts": parts}), 1_200);
        // An edited prompt: the old turn is left out.
        add_row(conn, "s1", 4, "t2", "t2", Some("user"), Some(2), json!({"attachments": [], "parts": [{"id": "t2:text", "type": "text", "text": "old wording"}]}), 1_300);
        add_row(conn, "s1", 5, "assistant:t2", "t2", Some("assistant"), Some(2), json!({"parts": [{"id": "t2:text:0", "type": "text", "text": "old answer"}]}), 1_301);
        conn.execute("INSERT INTO chat_session_input_replacements VALUES ('s1', 'in1', 't2', 't2', 't2')", []).unwrap();
        // v1 prompt whose turn got no answer, then the same words again (v2).
        add_row(conn, "s1", 6, "t3", "t3", Some("user"), Some(1), json!({"id": "t3", "role": "user", "turnId": "t3", "text": "run it", "tools": [], "attachments": []}), 1_400);
        add_row(conn, "s1", 7, "assistant:t3", "t3", Some("assistant"), Some(1), json!({"id": "assistant:t3", "role": "assistant", "text": "", "tools": [], "parts": [{"id": "t3:thinking:0", "type": "thinking", "text": "…"}]}), 1_401);
        add_row(conn, "s1", 8, "t4", "t4", Some("user"), Some(2), json!({"attachments": [], "parts": [{"id": "t4:text", "type": "text", "text": "run it"}]}), 1_500);
        let mut picture = tool("c5", "Read", "completed", "2026-11-18T07:01:00.000Z", Some("2026-11-18T07:01:01.000Z"), None);
        picture["tool"]["resultImages"] = json!([{"src": "https://oss.example/x.png?sig=1"}]);
        add_row(conn, "s1", 9, "assistant:t4", "t4", Some("assistant"), Some(2), json!({"parts": [tool("c4", "Bash", "running", "2026-11-18T07:01:00.000Z", None, None), picture, {"id": "t4:text:0", "type": "text", "text": "Done."}]}), 1_600);
        add_row(conn, "s1", 10, "assistant:task-notification:c3", "task-notification:c3", Some("assistant"), Some(2), json!({"responseKind": "background-summary", "backgroundTaskId": "b1", "parts": [{"id": "n:text:0", "type": "text", "text": "Background task finished."}]}), 1_700);
        add_row(conn, "s1", 11, "0f8b0f3c-0000-4000-8000-000000000000", "t4", Some("system"), Some(1), json!({"id": "p", "role": "system", "subtype": "permission_denied", "text": "denied", "tools": [], "parts": []}), 1_701);
    }

    #[test]
    fn rows_become_the_chat_that_was_seen() {
        let dir = temp_dir("rows");
        let db = dir.join("main.sqlite");
        let conn = make_db(&db);
        fill(&conn);
        let m = super::super::repair(messages(&db, "s1"));
        let roles: Vec<&str> = m.iter().map(|x| x.role.as_str()).collect();
        assert_eq!(roles, ["user", "assistant", "tool", "tool", "assistant", "tool", "assistant", "user", "assistant", "tool", "tool", "assistant", "assistant"]);
        // Typed words kept, the harness tag dropped, the mention as it reads, the picture named.
        assert_eq!(m[0].content, "fix the bug in @PPT\n[Attachment: shot.png]");
        // Calls started together are one step; their results follow it.
        assert_eq!(m[1].content, "Looking.");
        assert_eq!(m[1].calls.iter().map(|c| c.1.as_str()).collect::<Vec<_>>(), ["Read", "Bash"]);
        assert_eq!(m[1].calls[0], ("c1".to_string(), "Read".to_string(), r#"{"arg":"c1"}"#.to_string()));
        assert_eq!((m[2].call_id.as_deref(), m[2].content.as_str()), (Some("c1"), "fn a"));
        assert_eq!((m[3].name.as_deref(), m[3].content.as_str()), (Some("Bash"), "Error: Exit code 1"));
        // The sub-agent's own steps and words are not there; its report is the Agent call's result.
        assert_eq!(m[4].calls.iter().map(|c| c.0.as_str()).collect::<Vec<_>>(), ["c3"]);
        assert_eq!(m[5].content, "the helper's report");
        assert!(m.iter().all(|x| !x.content.contains("helper words") && !x.content.contains("inside") && !x.content.contains("hmm")));
        assert_eq!(m[6].content, "Fixed.");
        // The edited prompt's old turn is gone; the retried prompt is there once.
        assert!(m.iter().all(|x| !x.content.contains("old wording") && !x.content.contains("old answer")));
        assert_eq!(m.iter().filter(|x| x.content == "run it").count(), 1);
        // The unfinished call gets the placeholder, the picture a note.
        assert_eq!(m[8].calls.iter().map(|c| c.0.as_str()).collect::<Vec<_>>(), ["c4", "c5"]);
        assert_eq!((m[9].call_id.as_deref(), m[9].content.as_str()), (Some("c5"), "[image]"));
        assert_eq!((m[10].call_id.as_deref(), m[10].content.as_str()), (Some("c4"), super::super::NO_RESULT));
        assert_eq!(m[11].content, "Done.");
        assert_eq!(m[12].content, "Background task finished.");
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The chat went on here, and there the last prompt was edited and sent again. Its
    /// answer is one row that is written anew while it grows: no second answer.
    #[tokio::test]
    async fn an_edited_prompt_comes_with_its_answer_once() {
        use super::super::{import, sync_chat, ForeignSession};
        let (state, _, root) = crate::ask_user::tests::state_with_chat();
        let texts = |key: &str| -> Vec<String> { state.db.lock().unwrap().get_messages(key).unwrap().into_iter().map(|m| m.content).collect() };
        let db = root.join("main.sqlite");
        let conn = make_db(&db);
        const BEGUN: i64 = 1_770_000_000_000;
        let says = |text: &str| json!({ "parts": [{ "id": "p", "type": "text", "text": text }] });
        let turn = |n: i64, q: &str| {
            let (at, id) = (BEGUN + n * 1_000, format!("t{n}"));
            add_row(&conn, "s1", n * 2, &id, &id, Some("user"), Some(2), says(q), at);
            add_row(&conn, "s1", n * 2 + 1, &format!("assistant:{id}"), &id, Some("assistant"), Some(2), says(&format!("answer {q}")), at + 1);
        };
        turn(1, "A");
        turn(2, "B");
        let found = ForeignSession { source: "qoder", path: db.clone(), id: "s1".into(), cwd: String::new(), title: "Edit".into(), turns: 4, modified_ms: 0 };
        let key = crate::events::local_session_key(&import(&state, &found).await.unwrap().chat_id);
        let here = crate::db::StoredMessage { role: "user".into(), content: "said here".into(), tool_calls: None, tool_call_id: None, name: None, media: None, created_at_ms: chrono::Utc::now().timestamp_millis(), unseen: None };
        state.db.lock().unwrap().append_message(&key, &here).unwrap();
        conn.execute("INSERT INTO chat_session_input_replacements VALUES ('s1', 'in1', 't2', 't2', 't2')", []).unwrap();
        turn(3, "C");
        assert_eq!(sync_chat(&state, &key).await, Ok(2));
        let want = ["A", "answer A", "B", "answer B", "said here", "C", "answer C"];
        assert_eq!(texts(&key), want);
        conn.execute("UPDATE chat_session_messages SET payload_json = ?1, updated_at = ?2 WHERE message_id = 'assistant:t3'", rusqlite::params![says("answer C and more").to_string(), BEGUN + 9_000]).unwrap();
        assert_eq!((sync_chat(&state, &key).await, texts(&key).len()), (Ok(0), want.len()));
        turn(4, "D");
        assert_eq!(sync_chat(&state, &key).await, Ok(2));
        assert_eq!(texts(&key)[want.len()..], ["D", "answer D"]);
        drop(conn);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn listing_reads_the_database_and_skips_cli_copies() {
        let dir = temp_dir("list");
        let app = dir.join("Roaming").join("com.qoder.app.stable");
        std::fs::create_dir_all(&app).unwrap();
        let db = app.join("main.sqlite");
        let conn = make_db(&db);
        fill(&conn);
        // The CLI: a copy of s1 and of the deleted s2, a sub-agent file, and a chat of its own.
        let cli = dir.join(".qoder");
        let folder = cli.join("projects").join("C--p");
        std::fs::create_dir_all(&folder).unwrap();
        let line = |l: Value| format!("{l}\n");
        for name in ["s1.jsonl", "s2.jsonl", "agent-a1.jsonl"] {
            std::fs::write(folder.join(name), line(json!({"type":"user","uuid":"u","cwd":"C:\\p","message":{"role":"user","content":"x"}}))).unwrap();
        }
        std::fs::write(folder.join("cli-only.jsonl"), line(json!({"type":"user","uuid":"u","cwd":"C:\\cli","message":{"role":"user","content":"hello"}}))).unwrap();
        let list = list_in(&[dir.join("Roaming")], &[cli]);
        let ids: Vec<String> = list.iter().map(|c| if c.id.is_empty() { c.path.file_name().unwrap().to_string_lossy().to_string() } else { c.id.clone() }).collect();
        assert_eq!(ids.len(), 3, "{ids:?}");
        let s1 = list.iter().find(|c| c.id == "s1").unwrap();
        assert_eq!(s1.path, db);
        assert_eq!(s1.cwd.as_deref(), Some("C:\\p"));
        assert_eq!(s1.title.as_deref(), Some("fix the bug…"));
        // Prompts t1, t3, t4 and answers t1, t3, t4 and the report; the edited turn not.
        assert_eq!(s1.turns, Some(7));
        assert_eq!(s1.modified_ms, 1_701);
        let s4 = list.iter().find(|c| c.id == "s4").unwrap();
        assert_eq!((s4.turns, s4.title.as_deref(), s4.modified_ms), (Some(0), Some("Empty"), 500));
        let own = list.iter().find(|c| c.id.is_empty()).unwrap();
        assert!(own.path.ends_with("cli-only.jsonl"));
        assert_eq!(own.cwd.as_deref(), Some("C:\\cli"));
        // The stamp moves with a new row and with a row that changes.
        let before = stamp(&db, "s1");
        add_row(&conn, "s1", 12, "t5", "t5", Some("user"), Some(2), json!({"parts": [{"id": "t5:text", "type": "text", "text": "more"}]}), 1_800);
        let added = stamp(&db, "s1");
        assert_ne!(before, added);
        assert_eq!(added.0, 1_800);
        assert_eq!(added.1 & 0xFFFF_FFFF, 12);
        conn.execute("UPDATE chat_session_messages SET payload_json = '{}' WHERE session_id = 's1' AND sequence = 3", []).unwrap();
        conn.execute("UPDATE chat_session_history_revisions SET revision = revision + 1 WHERE session_id = 's1'", []).unwrap();
        assert_ne!(stamp(&db, "s1"), added);
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cli_transcripts_follow_the_branch_they_ended_on() {
        let lines: Vec<Value> = [
            json!({"type":"user","uuid":"u1","parentUuid":null,"cwd":"C:\\p","message":{"role":"user","content":"<system-reminder>ctx</system-reminder>first question"}}),
            json!({"type":"assistant","uuid":"a1","parentUuid":"u1","message":{"id":"m1","role":"assistant","content":[{"type":"thinking","thinking":"…"},{"type":"text","text":"First answer."}]}}),
            // Edited away: this prompt and its answer are another branch.
            json!({"type":"user","uuid":"u2","parentUuid":"a1","message":{"role":"user","content":"old wording"}}),
            json!({"type":"assistant","uuid":"a2","parentUuid":"u2","message":{"id":"m2","role":"assistant","content":[{"type":"text","text":"old answer"}]}}),
            json!({"type":"user","uuid":"u3","parentUuid":"a1","message":{"role":"user","content":"new wording"}}),
            // Two parallel calls of one API message, written as two lines; the
            // first result hangs off the first line.
            json!({"type":"assistant","uuid":"a3","parentUuid":"u3","message":{"id":"m3","role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Read","input":{"file_path":"a.rs"}}]}}),
            json!({"type":"assistant","uuid":"a3b","parentUuid":"a3","message":{"id":"m3","role":"assistant","content":[{"type":"tool_use","id":"t2","name":"Bash","input":{"command":"x"}}]}}),
            json!({"type":"user","uuid":"r1","parentUuid":"a3","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"fn a"}]}}),
            json!({"type":"user","uuid":"r2","parentUuid":"a3b","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t2","content":"boom","is_error":true}]}}),
            json!({"type":"assistant","uuid":"s1","parentUuid":"r2","isSidechain":true,"message":{"id":"m9","role":"assistant","content":[{"type":"text","text":"sub-agent words"}]}}),
            json!({"type":"user","uuid":"i1","parentUuid":"r2","message":{"role":"user","content":[{"type":"text","text":"[Request interrupted by user]"}]}}),
            json!({"type":"user","uuid":"c1","parentUuid":"i1","isCompactSummary":true,"message":{"role":"user","content":"This session is being continued…"}}),
            json!({"type":"assistant","uuid":"a4","parentUuid":"i1","message":{"id":"m4","role":"assistant","content":[{"type":"text","text":"Done."}]}}),
            json!({"type":"ai-title","sessionId":"x","aiTitle":"A title"}),
        ]
        .into();
        let dir = temp_dir("jsonl");
        let path = dir.join("abc.jsonl");
        std::fs::write(&path, lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
        let m = super::super::repair(messages(&path, ""));
        let texts: Vec<(&str, &str)> = m.iter().map(|x| (x.role.as_str(), x.content.as_str())).collect();
        assert_eq!(
            texts,
            [("user", "first question"), ("assistant", "First answer."), ("user", "new wording"), ("assistant", ""), ("tool", "fn a"), ("tool", "Error: boom"), ("assistant", "Done.")]
        );
        assert_eq!(m[3].calls.iter().map(|c| c.1.as_str()).collect::<Vec<_>>(), ["Read", "Bash"]);
        assert_eq!(jsonl_cwd(&path).as_deref(), Some("C:\\p"));
        // An explicit leaf picks the old branch.
        let mut with_leaf = lines.clone();
        with_leaf.push(json!({"type":"active-leaf","sessionId":"x","leafUuid":"a2"}));
        let texts: Vec<String> = super::super::parse_claude(&on_branch(&with_leaf)).into_iter().map(|x| x.content).collect();
        assert_eq!(texts, ["first question", "First answer.", "old wording", "old answer"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Every Qoder chat on this computer, as counts only (no words of them):
    /// `cargo test -p punibot-core --lib real_qoder_chats -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn real_qoder_chats() {
        let list = super::super::list_from(None, Some(SOURCE), 1000);
        println!("{} chats", list.len());
        for s in &list {
            let m = super::super::messages(s);
            let count = |r: &str| m.iter().filter(|x| x.role == r).count();
            println!("   turns {:>4} | user {:>4} assistant {:>5} tool {:>5} | starts with user: {} | cwd set: {}", s.turns, count("user"), count("assistant"), count("tool"), m.first().is_some_and(|x| x.role == "user"), !s.cwd.is_empty());
            assert!(m.first().is_some_and(|x| x.role == "user"));
        }
    }

    #[test]
    fn mentions_read_as_typed() {
        assert_eq!(mentions("use [@PPT](plugin://Presentations@qoder-marketplace) and [@pptx](skill://Presentations:pptx)"), "use @PPT and @pptx");
        assert_eq!(mentions("a [@b](not a link) [@c]"), "a [@b](not a link) [@c]");
    }
}
