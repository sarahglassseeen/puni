//! OpenCode (`$XDG_DATA_HOME/opencode/opencode.db`, else
//! `~/.local/share/opencode/opencode.db`) and its fork Kilo
//! (`~/.local/share/kilo/kilo.db`): the same SQLite schema. Builds of
//! another release channel write `<name>-<channel>.db` beside it.
//!
//! Three tables matter (the huge `event` table of streaming snapshots is never
//! read): `session` (`parent_id` set for a helper's session, `title`
//! "New session - <ISO time>" until one is made up, `revert` after an undo),
//! `message` (`data`: `{role, mode, summary, …}`, one assistant message per
//! model call) and `part` (`data`: `text` with `synthetic` for what the harness
//! added, `reasoning`, `tool` holding the call and its result in `state`,
//! `file`, `compaction`, `step-start` …). Builds before the database kept the
//! same records as JSON files: `storage/session/<project>/<session>.json`,
//! `storage/message/<session>/<message>.json`, `storage/part/<message>/<part>.json`.
//!
//! A conversation's path is the database (or that session file), its id the
//! session id. Listed are the sessions a person had: not a helper's, not
//! archived, not empty, not PUNI's own live tests; their turns are counted from
//! the user messages' parts and the assistant messages' text parts, and kept
//! while the session does not change.

use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::{clip, files_in, modified_ms, open_db, read_json, strip_envelopes, subdirs, subject, Candidate, Msg};

/// One stored message: its id, its `data` and its parts (id, data) in order.
type Stored = (String, Value, Vec<(String, Value)>);

/// Where `which` keeps its data: `$XDG_DATA_HOME/<which>`, and
/// `~/.local/share/<which>` (the rule on Windows too).
fn data_dirs(base: &Path, which: &str) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(x) = super::env_dir("XDG_DATA_HOME") {
        dirs.push(x.join(which));
    }
    let home = base.join(".local").join("share").join(which);
    if !dirs.contains(&home) {
        dirs.push(home);
    }
    dirs
}

/// The databases of a data folder: `<which>.db` and `<which>-<channel>.db`.
fn databases(dir: &Path, which: &str) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = files_in(dir, "db")
        .into_iter()
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            name == format!("{which}.db") || name.starts_with(&format!("{which}-"))
        })
        .collect();
    // The main channel's file first: a session copied into another keeps its id.
    let main = format!("{which}.db");
    out.sort_by_key(|p| (p.file_name().and_then(|n| n.to_str()) != Some(main.as_str()), p.clone()));
    out
}

fn is_db(path: &Path) -> bool {
    path.extension().and_then(|x| x.to_str()).is_some_and(|x| x.eq_ignore_ascii_case("db"))
}

/// Conversations of `which` ("opencode" or "kilo"), newest first.
pub(super) fn list(base: &Path, which: &'static str) -> Vec<Candidate> {
    list_in(&data_dirs(base, which), which)
}

fn list_in(dirs: &[PathBuf], which: &'static str) -> Vec<Candidate> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for dir in dirs {
        let found = databases(dir, which).iter().flat_map(|db| list_db(db, which)).chain(list_json(&dir.join("storage"), which)).collect::<Vec<_>>();
        // A session moved into the database keeps its id: listed once.
        out.extend(found.into_iter().filter(|c| seen.insert(c.id.clone())));
    }
    out.sort_by(|a, b| b.modified_ms.cmp(&a.modified_ms).then_with(|| b.id.cmp(&a.id)));
    out
}

/// "New session - 2026-…" / "Child session - …": no title was made yet.
fn default_title(title: &str) -> bool {
    let rest = title.strip_prefix("New session - ").or_else(|| title.strip_prefix("Child session - "));
    rest.is_some_and(|r| r.chars().count() >= 10 && r.chars().take(4).all(|c| c.is_ascii_digit()))
}

/// A session of PUNI's own live tests (`%TEMP%\punibot-live-…`).
fn own_test(dir: &str) -> bool {
    let last = dir.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().unwrap_or("");
    last.starts_with("punibot-live-")
}

fn flag(v: &Value, key: &str) -> bool {
    v.get(key).and_then(Value::as_bool) == Some(true)
}

/// A column's text (a blob is read lossily).
fn text_at(r: &rusqlite::Row, i: usize) -> String {
    use rusqlite::types::ValueRef;
    match r.get_ref(i) {
        Ok(ValueRef::Text(b)) | Ok(ValueRef::Blob(b)) => String::from_utf8_lossy(b).into_owned(),
        Ok(ValueRef::Integer(n)) => n.to_string(),
        _ => String::new(),
    }
}

/// JSON as Bun wrote it: a lone surrogate escape does not lose the record.
fn json_value(text: &str) -> Value {
    serde_json::from_str(text).or_else(|_| serde_json::from_str(&super::lone_surrogates_replaced(text))).unwrap_or(Value::Null)
}

fn columns(conn: &Connection, table: &str) -> HashSet<String> {
    let Ok(mut stmt) = conn.prepare(&format!("SELECT name FROM pragma_table_info('{table}')")) else { return HashSet::new() };
    let names: HashSet<String> = stmt.query_map([], |r| r.get::<_, String>(0)).map(|rows| rows.flatten().collect()).unwrap_or_default();
    names
}

/// The summary an automatic or asked-for compaction wrote, not an answer.
fn is_summary(data: &Value) -> bool {
    flag(data, "summary") || [data.get("mode"), data.get("agent")].iter().any(|v| v.and_then(Value::as_str) == Some("compaction"))
}

/// What a person typed in a user message: its text parts the harness did not
/// add (`synthetic`: file contents of an @-mention, editor context, "Continue
/// if you have next steps"), and a note for each attached file. `None` for a
/// message that only asked for a compaction.
fn user_text<'a>(parts: impl IntoIterator<Item = &'a Value>) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    for p in parts {
        match p.get("type").and_then(Value::as_str) {
            Some("compaction") => return None,
            Some("text") if !flag(p, "synthetic") && !flag(p, "ignored") => {
                let t = strip_envelopes(p.get("text").and_then(Value::as_str).unwrap_or(""));
                if !t.is_empty() {
                    lines.push(t);
                }
            }
            Some("file") => {
                let url_name = p.get("url").and_then(Value::as_str).filter(|u| !u.starts_with("data:")).and_then(|u| u.rsplit(['/', '\\']).next()).filter(|n| !n.is_empty());
                let name = p.get("filename").and_then(Value::as_str).map(str::trim).filter(|n| !n.is_empty()).or(url_name).unwrap_or("file");
                let image = p.get("mime").and_then(Value::as_str).is_some_and(|m| m.starts_with("image/"));
                lines.push(format!("[{}: {name}]", if image { "image" } else { "file" }));
            }
            _ => {}
        }
    }
    Some(lines.join("\n"))
}

/// One assistant message: its words, its tool calls and their results (one
/// `tool` part holds both). A message that went on for several model calls
/// (`step-start`) becomes one assistant message per call.
fn assistant_into(parts: &[(String, Value)], out: &mut Vec<Msg>) {
    let mut msg = Msg::text("assistant", String::new());
    let mut results: Vec<Msg> = Vec::new();
    let flush = |msg: &mut Msg, results: &mut Vec<Msg>, out: &mut Vec<Msg>| {
        let m = std::mem::replace(msg, Msg::text("assistant", String::new()));
        if !m.content.trim().is_empty() || !m.calls.is_empty() {
            out.push(m);
            out.append(results);
        }
        results.clear();
    };
    for (_, p) in parts {
        match p.get("type").and_then(Value::as_str) {
            Some("step-start") if !msg.calls.is_empty() => flush(&mut msg, &mut results, &mut *out),
            Some("text") if !flag(p, "synthetic") && !flag(p, "ignored") => {
                let t = p.get("text").and_then(Value::as_str).unwrap_or("");
                if !t.trim().is_empty() {
                    if !msg.content.is_empty() {
                        msg.content.push_str("\n\n");
                    }
                    msg.content.push_str(t.trim_end());
                }
            }
            Some("tool") => {
                let id = p.get("callID").and_then(Value::as_str).unwrap_or("").to_string();
                let name = p.get("tool").and_then(Value::as_str).unwrap_or("tool").to_string();
                let state = p.get("state").unwrap_or(&Value::Null);
                let args = match state.get("input") {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Null) | None => "{}".into(),
                    Some(v) => v.to_string(),
                };
                msg.calls.push((id.clone(), name.clone(), args));
                let text = |v: Option<&Value>| match v {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Null) | None => String::new(),
                    Some(v) => v.to_string(),
                };
                // A call still pending or running when it stopped has no result.
                match state.get("status").and_then(Value::as_str) {
                    Some("completed") => results.push(Msg::tool(id, Some(name), clip(&text(state.get("output"))))),
                    Some("error") => {
                        let err = text(state.get("error"));
                        let body = if err.starts_with("Error") { err } else { format!("Error: {err}") };
                        results.push(Msg::tool(id, Some(name), clip(&body)));
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    flush(&mut msg, &mut results, &mut *out);
}

/// The messages of a session in order, up to where an undo (`revert`) took
/// the conversation back: that message and everything after it are gone.
fn parse(stored: &[Stored], revert: Option<&Value>) -> Vec<Msg> {
    let cut = match revert.and_then(|r| r.get("messageID")).and_then(Value::as_str) {
        Some(rid) => stored.iter().position(|(id, _, _)| id == rid).or_else(|| stored.iter().position(|(id, _, _)| id.as_str() >= rid)).unwrap_or(stored.len()),
        None => stored.len(),
    };
    let mut out = Vec::new();
    let mut clock = super::Clock::default();
    for (_, data, parts) in &stored[..cut] {
        clock.tick(&mut out, data);
        match data.get("role").and_then(Value::as_str) {
            Some("user") => {
                if let Some(text) = user_text(parts.iter().map(|(_, p)| p)).filter(|t| !t.is_empty()) {
                    out.push(Msg::text("user", text));
                }
            }
            Some("assistant") if !is_summary(data) => assistant_into(parts, &mut out),
            _ => {}
        }
    }
    clock.done(&mut out);
    out
}

// ---------------------------------------------------------------------------
// The database

/// The sessions of one database that are chats: not a helper's, not archived,
/// not empty, not PUNI's own test runs. Turns are counted from the user
/// messages' parts and the assistant messages' text parts (the database has no
/// count of its own); the transcripts themselves are not read.
fn list_db(path: &Path, which: &'static str) -> Vec<Candidate> {
    let Some(conn) = open_db(path) else { return Vec::new() };
    let cols = columns(&conn, "session");
    if !["id", "parent_id", "directory", "title", "time_updated"].iter().all(|c| cols.contains(*c)) {
        return Vec::new();
    }
    let opt = |c: &str| if cols.contains(c) { format!("s.{c}") } else { "NULL".to_string() };
    let sql = format!(
        "SELECT s.id, s.directory, s.title, s.time_updated, {}, {},
                (SELECT count(*) FROM message m WHERE m.session_id = s.id),
                (SELECT max(m.time_updated) FROM message m WHERE m.session_id = s.id)
         FROM session s WHERE s.parent_id IS NULL",
        opt("revert"),
        opt("time_archived")
    );
    struct Row {
        id: String,
        dir: String,
        title: String,
        updated: i64,
        count: i64,
        revert: bool,
    }
    let rows: Vec<Row> = match conn.prepare(&sql) {
        Ok(mut stmt) => stmt
            .query_map([], |r| {
                let archived = !matches!(r.get_ref(5)?, rusqlite::types::ValueRef::Null);
                let count: i64 = r.get::<_, Option<i64>>(6)?.unwrap_or(0);
                let updated = r.get::<_, Option<i64>>(3)?.unwrap_or(0).max(r.get::<_, Option<i64>>(7)?.unwrap_or(0));
                let revert = !text_at(r, 4).trim().is_empty();
                Ok((Row { id: text_at(r, 0), dir: text_at(r, 1), title: text_at(r, 2), updated, count, revert }, archived))
            })
            .map(|it| it.flatten().filter(|(row, archived)| !archived && row.count > 0 && !own_test(&row.dir)).map(|(row, _)| row).collect())
            .unwrap_or_default(),
        Err(_) => return Vec::new(),
    };
    let keys: Vec<(String, (i64, i64))> = rows.iter().map(|r| (r.id.clone(), (r.updated, r.count))).collect();
    let counts = counted(&conn, path, &keys);
    rows.into_iter()
        .map(|row| {
            let (asked, first, answered) = counts.get(&row.id).cloned().unwrap_or_default();
            let named = !row.title.trim().is_empty() && !default_title(&row.title);
            // After an undo the counts above are too high: the transcript is read.
            let title = if named { Some(row.title.chars().take(80).collect()) } else if row.revert { None } else { Some(first) };
            let turns = (!row.revert).then(|| if asked == 0 { 0 } else { asked + answered });
            Candidate { source: which, path: path.to_path_buf(), id: row.id, modified_ms: row.updated, cwd: Some(row.dir), title, turns }
        })
        .collect()
}

/// What the listing counts of a session: the user messages that hold
/// something typed, the subject of the first one, the answers with words.
type Counted = (usize, String, usize);

/// Counts of sessions, kept while a session's (newest change, number of
/// messages) stays the same, so listing again reads no parts.
type CountCache = HashMap<(PathBuf, String), ((i64, i64), Counted)>;
static COUNTED: Mutex<Option<CountCache>> = Mutex::new(None);

/// The counts of `sessions` (id, (newest change, number of messages)): from
/// the cache, the changed ones counted again.
fn counted(conn: &Connection, path: &Path, sessions: &[(String, (i64, i64))]) -> HashMap<String, Counted> {
    let mut guard = COUNTED.lock().unwrap_or_else(|p| p.into_inner());
    let cache = guard.get_or_insert_with(HashMap::new);
    let key = |id: &str| (path.to_path_buf(), id.to_string());
    let stale: Vec<String> = sessions.iter().filter(|(id, stamp)| cache.get(&key(id)).map(|(s, _)| s) != Some(stamp)).map(|(id, _)| id.clone()).collect();
    if !stale.is_empty() {
        // Most of them (the first listing): one pass over all sessions.
        let only = (stale.len() * 2 < sessions.len() && stale.len() <= 500).then_some(stale.as_slice());
        let mut fresh = count_sessions(conn, only);
        for (id, stamp) in sessions.iter().filter(|(id, _)| stale.contains(id)) {
            cache.insert(key(id), (*stamp, fresh.remove(id).unwrap_or_default()));
        }
    }
    sessions.iter().filter_map(|(id, _)| cache.get(&key(id)).map(|(_, c)| (id.clone(), c.clone()))).collect()
}

fn four_texts(r: &rusqlite::Row) -> rusqlite::Result<(String, String, String, String)> {
    Ok((text_at(r, 0), text_at(r, 1), text_at(r, 2), text_at(r, 3)))
}

/// Counts the prompts and answers of the top-level sessions (`only` these).
/// Only the user messages' parts and the assistant messages' text parts are
/// parsed; SQLite picks them out.
fn count_sessions(conn: &Connection, only: Option<&[String]>) -> HashMap<String, Counted> {
    let mut out: HashMap<String, Counted> = HashMap::new();
    let ids: &[String] = only.unwrap_or(&[]);
    let filter = if only.is_some() { format!(" AND m.session_id IN ({})", vec!["?"; ids.len()].join(",")) } else { String::new() };
    let select = |marker: &str, tail: &str| {
        format!(
            "SELECT m.session_id, m.id, m.data, p.data
             FROM session s JOIN message m ON m.session_id = s.id JOIN part p ON p.message_id = m.id
             WHERE s.parent_id IS NULL AND instr(m.data, '\"{marker}\"') > 0{filter}{tail}"
        )
    };

    // Prompts: the parts of each user message, in order.
    if let Ok(mut stmt) = conn.prepare(&select("user", " ORDER BY m.session_id, m.time_created, m.id, p.id")) {
        if let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(ids.iter()), four_texts) {
            // (session, message, its parts)
            let mut cur: Option<(String, String, Vec<Value>)> = None;
            let done = |c: (String, String, Vec<Value>), out: &mut HashMap<String, Counted>| {
                if let Some(text) = user_text(&c.2).filter(|t| !t.is_empty()) {
                    let e = out.entry(c.0).or_default();
                    e.0 += 1;
                    if e.1.is_empty() {
                        e.1 = subject(&text);
                    }
                }
            };
            for (sid, mid, mdata, pdata) in rows.flatten() {
                if cur.as_ref().is_some_and(|c| c.1 != mid) {
                    done(cur.take().unwrap(), &mut out);
                }
                if cur.is_none() {
                    if json_value(&mdata).get("role").and_then(Value::as_str) != Some("user") {
                        continue;
                    }
                    cur = Some((sid, mid, Vec::new()));
                }
                if let Some(c) = cur.as_mut() {
                    c.2.push(json_value(&pdata));
                }
            }
            if let Some(c) = cur.take() {
                done(c, &mut out);
            }
        }
    }

    // Answers: assistant messages (not compaction summaries) with a text part.
    if let Ok(mut stmt) = conn.prepare(&select("assistant", " AND instr(p.data, '\"text\"') > 0")) {
        if let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(ids.iter()), four_texts) {
            let mut seen: HashSet<String> = HashSet::new();
            for (sid, mid, mdata, pdata) in rows.flatten() {
                if seen.contains(&mid) {
                    continue;
                }
                let p = json_value(&pdata);
                let words = p.get("type").and_then(Value::as_str) == Some("text") && !flag(&p, "synthetic") && !flag(&p, "ignored") && p.get("text").and_then(Value::as_str).is_some_and(|t| !t.trim().is_empty());
                if !words {
                    continue;
                }
                let m = json_value(&mdata);
                if m.get("role").and_then(Value::as_str) == Some("assistant") && !is_summary(&m) {
                    seen.insert(mid);
                    out.entry(sid).or_default().2 += 1;
                }
            }
        }
    }
    out
}

fn load_db(path: &Path, id: &str) -> Option<(Option<Value>, Vec<Stored>)> {
    let conn = open_db(path)?;
    let revert = if columns(&conn, "session").contains("revert") {
        conn.query_row("SELECT revert FROM session WHERE id = ?1", [id], |r| Ok(text_at(r, 0))).optional().ok().flatten().map(|t| json_value(&t)).filter(|v| v.is_object())
    } else {
        None
    };
    let mut parts: HashMap<String, Vec<(String, Value)>> = HashMap::new();
    {
        let mut stmt = conn.prepare("SELECT p.message_id, p.id, p.data FROM message m JOIN part p ON p.message_id = m.id WHERE m.session_id = ?1 ORDER BY p.message_id, p.id").ok()?;
        let rows = stmt.query_map([id], |r| Ok((text_at(r, 0), text_at(r, 1), text_at(r, 2)))).ok()?;
        for (mid, pid, data) in rows.flatten() {
            parts.entry(mid).or_default().push((pid, json_value(&data)));
        }
    }
    let mut stmt = conn.prepare("SELECT id, data FROM message WHERE session_id = ?1 ORDER BY time_created, id").ok()?;
    let rows = stmt.query_map([id], |r| Ok((text_at(r, 0), text_at(r, 1)))).ok()?;
    let msgs = rows.flatten().map(|(mid, data)| {
        let p = parts.remove(&mid).unwrap_or_default();
        (mid, json_value(&data), p)
    });
    Some((revert, msgs.collect()))
}

// ---------------------------------------------------------------------------
// The JSON files of builds before the database

fn list_json(storage: &Path, which: &'static str) -> Vec<Candidate> {
    let mut out = Vec::new();
    for project in subdirs(&storage.join("session")) {
        for file in files_in(&project, "json") {
            let Some(doc) = read_json(&file) else { continue };
            let Some(id) = doc.get("id").and_then(Value::as_str).filter(|i| !i.is_empty()).map(str::to_string) else { continue };
            let dir = doc.get("directory").and_then(Value::as_str).unwrap_or("").to_string();
            if doc.get("parentID").and_then(Value::as_str).is_some_and(|p| !p.is_empty()) || doc.pointer("/time/archived").is_some_and(|a| !a.is_null()) || own_test(&dir) {
                continue;
            }
            let (newest, count) = message_files(storage, &id);
            if count == 0 {
                continue;
            }
            let updated = doc.pointer("/time/updated").and_then(Value::as_i64).unwrap_or(0).max(newest);
            let title = doc.get("title").and_then(Value::as_str).unwrap_or("");
            let title = (!title.trim().is_empty() && !default_title(title)).then(|| title.chars().take(80).collect());
            out.push(Candidate { source: which, path: file, id, modified_ms: updated, cwd: Some(dir), title, turns: None });
        }
    }
    out
}

/// (newest change, count) of a session's message files.
fn message_files(storage: &Path, id: &str) -> (i64, u64) {
    let files = files_in(&storage.join("message").join(id), "json");
    (files.iter().map(|f| modified_ms(f)).max().unwrap_or(0), files.len() as u64)
}

/// `storage/session/<project>/<id>.json` → `storage`.
fn storage_of(session_file: &Path) -> Option<&Path> {
    session_file.parent()?.parent()?.parent()
}

fn load_json(path: &Path, id: &str) -> Option<(Option<Value>, Vec<Stored>)> {
    let doc = read_json(path)?;
    let storage = storage_of(path)?;
    let revert = doc.get("revert").filter(|v| v.is_object()).cloned();
    let stem = |p: &Path| p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let mut msgs: Vec<(i64, Stored)> = files_in(&storage.join("message").join(id), "json")
        .into_iter()
        .filter_map(|f| {
            let data = read_json(&f)?;
            let mid = data.get("id").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| stem(&f));
            let created = data.pointer("/time/created").and_then(Value::as_i64).unwrap_or(0);
            let mut parts: Vec<(String, Value)> = files_in(&storage.join("part").join(&mid), "json")
                .into_iter()
                .filter_map(|pf| {
                    let p = read_json(&pf)?;
                    Some((p.get("id").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| stem(&pf)), p))
                })
                .collect();
            parts.sort_by(|a, b| a.0.cmp(&b.0));
            Some((created, (mid, data, parts)))
        })
        .collect();
    msgs.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1 .0.cmp(&b.1 .0)));
    Some((revert, msgs.into_iter().map(|(_, m)| m).collect()))
}

// ---------------------------------------------------------------------------

/// The messages of one session, as written (before `repair`).
pub(super) fn messages(path: &Path, id: &str) -> Vec<Msg> {
    let loaded = if is_db(path) { load_db(path, id) } else { load_json(path, id) };
    loaded.map(|(revert, stored)| parse(&stored, revert.as_ref())).unwrap_or_default()
}

/// What changes when the session changes: (its newest change, its number of
/// messages). The newest change is the latest of the session's own, its
/// messages' and its parts' `time_updated`, so a part finished in place counts.
pub(super) fn stamp(path: &Path, id: &str) -> (i64, u64) {
    if !is_db(path) {
        let storage = storage_of(path);
        let (newest, count) = storage.map(|s| message_files(s, id)).unwrap_or((0, 0));
        return (newest.max(modified_ms(path)), count);
    }
    let Some(conn) = open_db(path) else { return (0, 0) };
    let sql = "SELECT s.time_updated,
                      (SELECT count(*) FROM message m WHERE m.session_id = s.id),
                      (SELECT max(m.time_updated) FROM message m WHERE m.session_id = s.id),
                      (SELECT max(p.time_updated) FROM message m JOIN part p ON p.message_id = m.id WHERE m.session_id = s.id)
               FROM session s WHERE s.id = ?1";
    let found = conn.query_row(sql, [id], |r| {
        let t = |i: usize| r.get::<_, Option<i64>>(i).ok().flatten().unwrap_or(0);
        Ok((t(0).max(t(2)).max(t(3)), t(1).max(0) as u64))
    });
    found.unwrap_or((0, 0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    /// A scratch folder that is removed afterwards.
    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!("puni-opencode-test-{}", uuid::Uuid::new_v4().simple()));
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// A database with OpenCode's tables (the columns that matter).
    fn make_db(path: &Path) -> Connection {
        let c = Connection::open(path).unwrap();
        c.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE session (id text PRIMARY KEY, project_id text NOT NULL, parent_id text, slug text NOT NULL, directory text NOT NULL,
                 title text NOT NULL, version text NOT NULL, revert text, time_created integer NOT NULL, time_updated integer NOT NULL, time_archived integer);
             CREATE TABLE message (id text PRIMARY KEY, session_id text NOT NULL, time_created integer NOT NULL, time_updated integer NOT NULL, data text NOT NULL);
             CREATE TABLE part (id text PRIMARY KEY, message_id text NOT NULL, session_id text NOT NULL, time_created integer NOT NULL, time_updated integer NOT NULL, data text NOT NULL);
             CREATE TABLE event (id text PRIMARY KEY, aggregate_id text NOT NULL, seq integer NOT NULL, type text NOT NULL, data text NOT NULL);",
        )
        .unwrap();
        c
    }

    fn add_session(c: &Connection, id: &str, parent: Option<&str>, dir: &str, title: &str, updated: i64, revert: Option<Value>) {
        c.execute(
            "INSERT INTO session (id, project_id, parent_id, slug, directory, title, version, revert, time_created, time_updated) VALUES (?1, 'p', ?2, 's', ?3, ?4, '1.18', ?5, 1, ?6)",
            rusqlite::params![id, parent, dir, title, revert.map(|r| r.to_string()), updated],
        )
        .unwrap();
    }

    /// A message with its parts; ids and times follow the order of the calls.
    fn add_message(c: &Connection, sid: &str, mid: &str, t: i64, data: Value, parts: &[Value]) {
        c.execute("INSERT INTO message VALUES (?1, ?2, ?3, ?3, ?4)", rusqlite::params![mid, sid, t, data.to_string()]).unwrap();
        for (i, p) in parts.iter().enumerate() {
            c.execute("INSERT INTO part VALUES (?1, ?2, ?3, ?4, ?4, ?5)", rusqlite::params![format!("prt_{mid}_{i:02}"), mid, sid, t, p.to_string()]).unwrap();
        }
    }

    fn user(t: i64) -> Value {
        json!({"role":"user","time":{"created":t},"agent":"build","model":{"providerID":"x","modelID":"y"},"summary":{"diffs":[]}})
    }

    fn assistant(parent: &str) -> Value {
        json!({"role":"assistant","parentID":parent,"mode":"build","agent":"build","path":{"cwd":"C:/p","root":"/"},"finish":"tool-calls","tokens":{},"cost":0})
    }

    fn text(t: &str) -> Value {
        json!({"type":"text","text":t,"time":{"start":1,"end":2}})
    }

    /// One conversation with what OpenCode writes: harness text, reasoning,
    /// a call with its result, a failed one, one that never finished, a
    /// compaction and its summary, a second model call in one message.
    fn fill(c: &Connection) {
        add_session(c, "ses_main", None, "C:/work/app", "Sửa parser", 500, None);
        add_message(c, "ses_main", "msg_01", 10, user(10), &[
            json!({"type":"text","text":"<system-reminder>Note: The user opened the file a.rs</system-reminder>","synthetic":true,"metadata":{"kind":"editor_context"}}),
            text("fix the parser"),
            json!({"type":"file","mime":"image/png","filename":"shot.png","url":"data:image/png;base64,AAAA"}),
        ]);
        add_message(c, "ses_main", "msg_02", 20, assistant("msg_01"), &[
            json!({"type":"step-start"}),
            json!({"type":"reasoning","text":"thinking hard","time":{}}),
            text("Looking."),
            json!({"type":"tool","tool":"read","callID":"c1","state":{"status":"completed","input":{"filePath":"a.rs"},"output":"fn a() {}","title":"a.rs","metadata":{},"time":{}}}),
            json!({"type":"tool","tool":"edit","callID":"c2","state":{"status":"error","input":{"filePath":"a.rs","oldString":"x","newString":"y"},"error":"Could not find oldString","time":{}}}),
            json!({"type":"step-finish","reason":"tool-calls","tokens":{},"cost":0}),
            json!({"type":"step-start"}),
            json!({"type":"tool","tool":"bash","callID":"c3","state":{"status":"running","input":{"command":"cargo test"},"time":{}}}),
            json!({"type":"patch","hash":"h","files":[]}),
        ]);
        add_message(c, "ses_main", "msg_03", 30, user(30), &[json!({"type":"compaction","auto":true,"overflow":true})]);
        let mut summary = assistant("msg_03");
        summary["mode"] = json!("compaction");
        summary["summary"] = json!(true);
        add_message(c, "ses_main", "msg_04", 40, summary, &[text("Summary of the conversation so far")]);
        add_message(c, "ses_main", "msg_05", 50, user(50), &[json!({"type":"text","text":"Continue if you have next steps","synthetic":true,"metadata":{"compaction_continue":true}})]);
        let mut done = assistant("msg_05");
        done["finish"] = json!("stop");
        add_message(c, "ses_main", "msg_06", 60, done, &[json!({"type":"step-start"}), text("Fixed."), json!({"type":"step-finish","reason":"stop"})]);
        // A helper's session.
        add_session(c, "ses_child", Some("ses_main"), "C:/work/app", "Explore the code (@explore subagent)", 900, None);
        add_message(c, "ses_child", "msg_10", 70, user(70), &[text("explore")]);
        add_message(c, "ses_child", "msg_11", 80, assistant("msg_10"), &[text("Found it.")]);
    }

    #[test]
    fn typed_text_calls_results_and_compaction() {
        let dir = Scratch::new();
        let db = dir.0.join("opencode.db");
        fill(&make_db(&db));
        let raw = messages(&db, "ses_main");
        let m = crate::coding::foreign::repair(raw);
        let roles: Vec<&str> = m.iter().map(|x| x.role.as_str()).collect();
        assert_eq!(roles, ["user", "assistant", "tool", "tool", "assistant", "tool", "assistant"]);
        // Typed text kept, the harness's note dropped, the picture noted.
        assert_eq!(m[0].content, "fix the parser\n[image: shot.png]");
        // Reasoning dropped; the call keeps its id, name and arguments.
        assert_eq!(m[1].content, "Looking.");
        assert_eq!(m[1].calls[0], ("c1".to_string(), "read".to_string(), r#"{"filePath":"a.rs"}"#.to_string()));
        assert_eq!((m[2].call_id.as_deref(), m[2].name.as_deref(), m[2].content.as_str()), (Some("c1"), Some("read"), "fn a() {}"));
        assert_eq!(m[3].content, "Error: Could not find oldString");
        // The second model call of the same message, its call never finished.
        assert_eq!((m[4].content.as_str(), m[4].calls[0].0.as_str()), ("", "c3"));
        assert_eq!(m[5].call_id.as_deref(), Some("c3"));
        assert!(m[5].content.starts_with("(no result recorded"));
        // The compaction request, its summary and "Continue …" are gone.
        assert_eq!(m[6].content, "Fixed.");
        // A helper's session reads like any other when asked for by id.
        assert_eq!(messages(&db, "ses_child").len(), 2);
        assert!(messages(&db, "ses_missing").is_empty());
    }

    #[test]
    fn an_undo_drops_the_messages_from_its_point_on() {
        let dir = Scratch::new();
        let db = dir.0.join("kilo.db");
        let c = make_db(&db);
        add_session(&c, "ses_r", None, "C:/work", "Undo test", 100, Some(json!({"messageID":"msg_3","snapshot":"abc"})));
        add_message(&c, "ses_r", "msg_1", 1, user(1), &[text("first ask")]);
        add_message(&c, "ses_r", "msg_2", 2, assistant("msg_1"), &[text("first answer")]);
        add_message(&c, "ses_r", "msg_3", 3, user(3), &[text("undone ask")]);
        add_message(&c, "ses_r", "msg_4", 4, assistant("msg_3"), &[text("undone answer")]);
        drop(c);
        let texts: Vec<String> = messages(&db, "ses_r").into_iter().map(|m| m.content).collect();
        assert_eq!(texts, ["first ask", "first answer"]);
        // The listing does not count from the tables after an undo: the
        // transcript is read for turns (and for the title when unnamed).
        let found = list_in(&[dir.0.clone()], "kilo");
        assert_eq!((found.len(), found[0].turns, found[0].title.as_deref()), (1, None, Some("Undo test")));
        // An undo whose message is gone by id still cuts by the order of ids.
        let stored: Vec<Stored> = vec![("msg_1".into(), user(1), vec![("p1".into(), text("kept"))]), ("msg_5".into(), user(5), vec![("p5".into(), text("dropped"))])];
        assert_eq!(parse(&stored, Some(&json!({"messageID":"msg_4"}))).len(), 1);
    }

    /// The chat went on here, and there B was undone, done again, undone once more, and
    /// C asked instead.
    #[tokio::test]
    async fn what_is_undone_and_done_again_comes_in_once() {
        use super::super::{import, sync_chat, ForeignSession};
        let (state, _, root) = crate::ask_user::tests::state_with_chat();
        let texts = |key: &str| -> Vec<String> { state.db.lock().unwrap().get_messages(key).unwrap().into_iter().map(|m| m.content).collect() };
        let db = root.join("opencode.db");
        let c = make_db(&db);
        const BEGUN: i64 = 1_770_000_000_000;
        let turn = |n: i64, q: &str| {
            let (at, asked, answered) = (BEGUN + n * 1_000, format!("msg_{n}a"), format!("msg_{n}b"));
            add_message(&c, "ses_r", &asked, at, user(at), &[text(q)]);
            let mut a = assistant(&asked);
            a["time"] = json!({ "created": at + 1 });
            add_message(&c, "ses_r", &answered, at + 1, a, &[text(&format!("answer {q}"))]);
        };
        let revert = |to: Option<&str>, n: i64| {
            let to = to.map(|id| json!({ "messageID": id }).to_string());
            c.execute("UPDATE session SET revert = ?1, time_updated = ?2 WHERE id = 'ses_r'", rusqlite::params![to, BEGUN + n * 1_000]).unwrap();
        };
        add_session(&c, "ses_r", None, "C:/work", "Undo", BEGUN, None);
        turn(1, "A");
        turn(2, "B");
        let found = ForeignSession { source: "opencode", path: db.clone(), id: "ses_r".into(), cwd: String::new(), title: "Undo".into(), turns: 4, modified_ms: 0 };
        let key = crate::events::local_session_key(&import(&state, &found).await.unwrap().chat_id);
        let here = crate::db::StoredMessage { role: "user".into(), content: "said here".into(), tool_calls: None, tool_call_id: None, name: None, media: None, created_at_ms: chrono::Utc::now().timestamp_millis(), unseen: None };
        state.db.lock().unwrap().append_message(&key, &here).unwrap();
        let mut want = ["A", "answer A", "B", "answer B", "said here"].map(String::from).to_vec();
        for (to, n) in [(Some("msg_2a"), 3), (None, 4), (Some("msg_2a"), 5)] {
            revert(to, n);
            assert_eq!((sync_chat(&state, &key).await, texts(&key)), (Ok(0), want.clone()), "{to:?} {n}");
        }
        // The next question clears away what was undone.
        c.execute_batch("DELETE FROM part WHERE message_id >= 'msg_2'; DELETE FROM message WHERE id >= 'msg_2'").unwrap();
        revert(None, 6);
        turn(6, "C");
        assert_eq!(sync_chat(&state, &key).await, Ok(2));
        want.extend(["C", "answer C"].map(String::from));
        assert_eq!(texts(&key), want);
        drop(c);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn listing_reads_the_tables_not_the_transcripts() {
        let dir = Scratch::new();
        let db = dir.0.join("opencode.db");
        let c = make_db(&db);
        fill(&c);
        // Unnamed: the first prompt is the title.
        add_session(&c, "ses_new", None, "C:/work/other", "New session - 2026-08-01T10:00:00.000Z", 300, None);
        add_message(&c, "ses_new", "msg_20", 290, user(290), &[json!({"type":"text","text":"<system-reminder>x</system-reminder>","synthetic":true}), text("rename the module\nplease")]);
        add_message(&c, "ses_new", "msg_21", 1000, assistant("msg_20"), &[text("Renamed.")]);
        // Empty, archived and PUNI's own test sessions are not chats.
        add_session(&c, "ses_empty", None, "C:/work", "Empty", 700, None);
        add_session(&c, "ses_test", None, "C:/Users/x/AppData/Local/Temp/punibot-live-oc-1234", "Live test", 800, None);
        add_message(&c, "ses_test", "msg_30", 800, user(800), &[text("say hi")]);
        add_session(&c, "ses_arch", None, "C:/work", "Archived", 600, None);
        c.execute("UPDATE session SET time_archived = 5 WHERE id = 'ses_arch'", []).unwrap();
        add_message(&c, "ses_arch", "msg_40", 600, user(600), &[text("old")]);
        drop(c);
        // Another release channel's database is read too; a stray one is not.
        fill(&make_db(&dir.0.join("opencode-beta.db")));
        make_db(&dir.0.join("session-export.db"));

        let found = list_in(&[dir.0.clone()], "opencode");
        let ids: Vec<&str> = found.iter().map(|c| c.id.as_str()).collect();
        // Newest first: ses_new's last message (1000) is newer than its row.
        assert_eq!(ids, ["ses_new", "ses_main"]);
        let new = &found[0];
        assert_eq!((new.modified_ms, new.cwd.as_deref(), new.title.as_deref(), new.turns), (1000, Some("C:/work/other"), Some("rename the module"), Some(2)));
        assert_eq!(new.source, "opencode");
        assert_eq!(new.path, db);
        // ses_main: one typed prompt (the compaction request and "Continue"
        // are not), two answers with words (the summary is not), as the
        // transcript says; the copy in the beta channel's file is not listed.
        let main = &found[1];
        assert_eq!((main.title.as_deref(), main.turns, main.modified_ms, &main.path), (Some("Sửa parser"), Some(3), 500, &db));
        assert_eq!(crate::coding::foreign::count_turns(&messages(&db, "ses_main")), 3);

        // Listing again counts only the session that changed.
        let c = Connection::open(&db).unwrap();
        add_message(&c, "ses_new", "msg_22", 1100, user(1100), &[text("and the tests")]);
        drop(c);
        let again = list_in(&[dir.0.clone()], "opencode");
        assert_eq!((again[0].id.as_str(), again[0].turns, again[0].modified_ms, again[0].title.as_deref()), ("ses_new", Some(3), 1100, Some("rename the module")));
        assert_eq!(again[1].turns, Some(3));

        // The stamp moves when a part is finished in place, and counts messages.
        let before = stamp(&db, "ses_main");
        assert_eq!(before, (500, 6));
        let c = Connection::open(&db).unwrap();
        c.execute("UPDATE part SET time_updated = 9999, data = ?1 WHERE id = 'prt_msg_02_07'", [json!({"type":"tool","tool":"bash","callID":"c3","state":{"status":"completed","input":{"command":"cargo test"},"output":"ok"}}).to_string()]).unwrap();
        drop(c);
        assert_eq!(stamp(&db, "ses_main"), (9999, 6));
        assert_eq!(stamp(&db, "ses_missing"), (0, 0));
    }

    #[test]
    fn the_json_files_of_older_builds() {
        let dir = Scratch::new();
        let storage = dir.0.join("storage");
        let write = |rel: &str, v: Value| {
            let p = storage.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, v.to_string()).unwrap();
        };
        write("session/prj/ses_a.json", json!({"id":"ses_a","projectID":"prj","directory":"C:\\old","title":"New session - 2025-05-01T00:00:00.000Z","version":"0.3","time":{"created":1,"updated":50}}));
        write("session/prj/ses_b.json", json!({"id":"ses_b","projectID":"prj","parentID":"ses_a","directory":"C:\\old","title":"helper","time":{"created":1,"updated":60}}));
        write("message/ses_a/msg_1.json", json!({"id":"msg_1","sessionID":"ses_a","role":"user","time":{"created":10}}));
        write("message/ses_a/msg_2.json", json!({"id":"msg_2","sessionID":"ses_a","role":"assistant","mode":"build","time":{"created":20}}));
        write("message/ses_b/msg_9.json", json!({"id":"msg_9","sessionID":"ses_b","role":"user","time":{"created":30}}));
        write("part/msg_1/prt_1.json", json!({"id":"prt_1","sessionID":"ses_a","messageID":"msg_1","type":"text","text":"port it"}));
        write("part/msg_2/prt_2.json", json!({"id":"prt_2","sessionID":"ses_a","messageID":"msg_2","type":"tool","tool":"glob","callID":"g1","state":{"status":"completed","input":{"pattern":"*.rs"},"output":"a.rs"}}));
        write("part/msg_2/prt_3.json", json!({"id":"prt_3","sessionID":"ses_a","messageID":"msg_2","type":"text","text":"Ported."}));

        let found = list_in(&[dir.0.clone()], "opencode");
        assert_eq!(found.len(), 1);
        let c = &found[0];
        assert_eq!((c.id.as_str(), c.cwd.as_deref(), c.title.as_deref(), c.turns), ("ses_a", Some("C:\\old"), None, None));
        assert!(c.path.ends_with("ses_a.json"));
        let m = crate::coding::foreign::repair(messages(&c.path, &c.id));
        let roles: Vec<&str> = m.iter().map(|x| x.role.as_str()).collect();
        assert_eq!(roles, ["user", "assistant", "tool"]);
        assert_eq!((m[0].content.as_str(), m[1].content.as_str(), m[1].calls[0].1.as_str(), m[2].content.as_str()), ("port it", "Ported.", "glob", "a.rs"));
        assert_eq!(stamp(&c.path, &c.id).1, 2);
    }

    #[test]
    fn titles_and_test_folders() {
        assert!(default_title("New session - 2026-08-01T10:00:00.000Z") && default_title("Child session - 2026-08-01T10:00:00.000Z"));
        assert!(!default_title("New session - ideas") && !default_title("Fix the parser"));
        assert!(own_test("C:\\Users\\x\\AppData\\Local\\Temp\\punibot-live-oc-ab12") && !own_test("C:/work/punibot"));
    }
}
