use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use crate::state::WorkspaceScope;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredMessage {
    pub role: String,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media: Option<Vec<String>>,
    pub created_at_ms: i64,
    /// What only the model gets of it.
    #[serde(skip)]
    pub unseen: Option<Unseen>,
}

/// What went to the model with a message and is not part of the chat: a later
/// turn sends it again, so that it begins as this one did and the provider
/// finds all of it in its cache.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Unseen {
    /// What the app put behind the user's words, in the same message.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub added: String,
    /// Notes of the app that followed the message.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// Pictures attached to it, each with a mark of what it showed: the file may
    /// be another one later.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pictures: Vec<(String, String)>,
    /// The model that wrote the message, and its thoughts before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thoughts: Option<(String, String)>,
}

impl Unseen {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionListRow {
    pub key: String,
    pub created_at: String,
    pub updated_at: String,
    pub conversation_activity_ms: Option<i64>,
    pub title: String,
    pub preview: String,
    pub archived: bool,
    pub model_preset: Option<String>,
    pub model_options: Value,
    pub workspace_scope: Option<Value>,
    pub project_locked: bool,
    pub pinned: bool,
}

/// Aggregated `rs_usage` rows for one date, provider, model and source.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageRow {
    pub date: String,
    pub provider: String,
    pub model: String,
    pub source: String,
    pub requests: i64,
    pub failed: i64,
    /// Prompt tokens, cache reads and writes included.
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub duration_ms: i64,
}

/// One thing said in a chat.
#[derive(Debug, Clone, PartialEq)]
pub struct Said {
    pub at_ms: i64,
    /// By the user; else the assistant's final answer.
    pub user: bool,
    pub text: String,
}

pub struct DbStore {
    pub(crate) conn: Connection,
    /// The messages can be searched through the index (`session_search`).
    pub(crate) indexed: std::cell::Cell<bool>,
}

/// A chat as it stands, to go back to after a background run that had nothing to tell.
pub struct Mark {
    message: i64,
    event: i64,
    /// Preview, last change and last activity.
    row: Option<(String, String, i64)>,
    /// When it was made, if something of the chat waited to be written by then:
    /// that gets its number later, and only its time says that it is older. Else 0,
    /// and the numbers alone tell (the clock may be set back during a run).
    at_ms: i64,
}

/// What is written down of a chat.
enum Write {
    /// Its row, with the metadata it begins with.
    Session(Map<String, Value>),
    Meta(Map<String, Value>),
    Message(StoredMessage),
    /// A note behind the newest message, and when it was told.
    Note(String, i64),
    Event { turn_id: Option<String>, seq: i64, event: Value, at_ms: i64 },
    Title { title: Option<String>, preview: Option<String>, at_ms: i64 },
}

impl Write {
    /// When it happened; what is not said at a time is older than anything.
    fn at_ms(&self) -> i64 {
        match self {
            Write::Message(m) => m.created_at_ms,
            Write::Note(_, at_ms) | Write::Event { at_ms, .. } | Write::Title { at_ms, .. } => *at_ms,
            Write::Session(_) | Write::Meta(_) => i64::MIN,
        }
    }

    /// Part of what was said, not of what is known about the chat.
    fn is_said(&self) -> bool {
        matches!(self, Write::Message(_) | Write::Note(..) | Write::Event { .. })
    }
}

/// What the file did not take, for the drive is full or another program holds
/// it. It waits here in its order, and all that comes after it waits behind it.
/// Chats are read with what waits for them, so they go on as if it were written;
/// it is written as soon as that works again ([`DbStore::save_again`]).
#[derive(Default)]
struct Waiting {
    /// Each with the key of its chat.
    writes: Vec<(String, Write)>,
    /// What SQLite said, whether it was tried again since, and the chats whose
    /// user has heard of it.
    why: String,
    tried: bool,
    told: BTreeSet<String>,
}

/// By the path of the database.
static WAITING: Mutex<BTreeMap<String, Waiting>> = Mutex::new(BTreeMap::new());

/// How long a write waits for another program to let go of the file.
const PATIENCE: Duration = Duration::from_secs(5);

/// Whether a write that failed may work later. Not one for a chat that has been
/// deleted meanwhile, nor one that is too large for any database.
fn may_work_later(e: &rusqlite::Error) -> bool {
    matches!(e, rusqlite::Error::SqliteFailure(f, _) if f.extended_code != rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY && f.code != rusqlite::ErrorCode::TooBig)
}

/// Whether an event is the message `text` the user sent at `at_ms`.
fn is_message(ev: &Value, stored_at: i64, at_ms: i64, text: &str) -> bool {
    let sent = ev.get("created_at_ms").and_then(Value::as_i64).unwrap_or(stored_at);
    ev["event"] == "user_message" && sent == at_ms && ev["text"].as_str().unwrap_or("") == text
}

impl DbStore {
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             CREATE TABLE IF NOT EXISTS rs_sessions (
                 key TEXT PRIMARY KEY,
                 created_at TEXT NOT NULL,
                 updated_at TEXT NOT NULL,
                 metadata TEXT NOT NULL DEFAULT '{}',
                 archived INTEGER NOT NULL DEFAULT 0,
                 title TEXT NOT NULL DEFAULT '',
                 preview TEXT NOT NULL DEFAULT '',
                 history_updated_at_ms INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS rs_messages (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 session_key TEXT NOT NULL REFERENCES rs_sessions(key) ON DELETE CASCADE,
                 role TEXT NOT NULL,
                 content TEXT NOT NULL,
                 tool_calls TEXT,
                 tool_call_id TEXT,
                 name TEXT,
                 media TEXT,
                 created_at_ms INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_rs_messages_session ON rs_messages(session_key, id);
             CREATE TABLE IF NOT EXISTS rs_thread_events (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 session_key TEXT NOT NULL REFERENCES rs_sessions(key) ON DELETE CASCADE,
                 turn_id TEXT,
                 turn_seq INTEGER NOT NULL DEFAULT 0,
                 event_json TEXT NOT NULL,
                 created_at_ms INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_rs_thread_events_session ON rs_thread_events(session_key, id);
             CREATE TABLE IF NOT EXISTS rs_usage (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 date TEXT NOT NULL,
                 provider TEXT NOT NULL,
                 model TEXT NOT NULL,
                 source TEXT NOT NULL,
                 input_tokens INTEGER NOT NULL,
                 output_tokens INTEGER NOT NULL,
                 cache_read_tokens INTEGER NOT NULL,
                 duration_ms INTEGER NOT NULL
             );",
        )?;
        // Added in December 2026; there already in a newer database.
        let _ = conn.execute("ALTER TABLE rs_messages ADD COLUMN unseen TEXT", []);
        // Columns added later (cache writes, failed requests).
        for col in ["cache_write_tokens", "failed"] {
            let _ = conn.execute(&format!("ALTER TABLE rs_usage ADD COLUMN {col} INTEGER NOT NULL DEFAULT 0"), []);
        }
        let indexed = std::cell::Cell::new(crate::session_search::prepare(&conn));
        Ok(Self { conn, indexed })
    }

    /// A change to the messages. A search index that is broken must not stand
    /// in its way: it is given up and the change made without it.
    fn change(&self, f: impl Fn(&Connection) -> rusqlite::Result<usize>) -> rusqlite::Result<usize> {
        f(&self.conn).or_else(|e| if self.drop_broken_index(&e) { f(&self.conn) } else { Err(e) })
    }

    fn waiting<R>(&self, f: impl FnOnce(&mut Waiting) -> R) -> R {
        let mut all = WAITING.lock().unwrap_or_else(|p| p.into_inner());
        f(all.entry(self.conn.path().unwrap_or_default().to_string()).or_default())
    }

    /// Writes something down with `now`. What the file does not take waits in
    /// memory, as `later` has it: that is no error, [`DbStore::trouble_of`] tells.
    fn keep(&self, key: &str, later: impl FnOnce() -> Write, now: impl FnOnce() -> rusqlite::Result<()>) -> rusqlite::Result<()> {
        // (A transaction is all or nothing: whoever began it hears of the error.)
        if !self.conn.is_autocommit() {
            return now();
        }
        if self.save_again() {
            match now() {
                Err(e) if may_work_later(&e) => self.waiting(|w| w.why = e.to_string()),
                done => return done,
            }
        }
        let write = later();
        self.waiting(|w| {
            // The newest metadata have all that the older ones had.
            if matches!(write, Write::Meta(_)) {
                w.writes.retain(|(k, w)| k != key || !matches!(w, Write::Meta(_)));
            }
            w.writes.push((key.to_string(), write));
        });
        Ok(())
    }

    /// Writes what waits, all of it or nothing. `true`: nothing waits any more.
    pub fn save_again(&self) -> bool {
        if self.waiting(|w| w.writes.is_empty()) {
            return true;
        }
        // (In somebody's transaction it would be taken back with the rest.)
        if !self.conn.is_autocommit() {
            return false;
        }
        let all = self.waiting(std::mem::take);
        // This is tried often, and the whole app waits for the database meanwhile.
        let _ = self.conn.busy_timeout(Duration::ZERO);
        let done = self.atomically(|| {
            for (key, write) in &all.writes {
                match self.write(key, write) {
                    Err(e) if may_work_later(&e) => return Err(e.to_string()),
                    // (Of a chat that is gone nothing is kept.)
                    _ => {}
                }
            }
            Ok(())
        });
        let _ = self.conn.busy_timeout(PATIENCE);
        if let Err(why) = done {
            self.waiting(|w| *w = Waiting { why, tried: true, ..all });
            return false;
        }
        true
    }

    /// Only inside a transaction: there every one of these writes at once.
    fn write(&self, key: &str, write: &Write) -> rusqlite::Result<()> {
        match write {
            Write::Session(_) if self.session_exists(key) => Ok(()),
            Write::Session(meta) => self.insert_session(key, meta),
            Write::Meta(meta) => self.put_metadata(key, meta),
            Write::Message(m) => self.append_message(key, m),
            Write::Note(text, _) => self.note_behind(key, text),
            Write::Event { turn_id, seq, event, at_ms } => self.append_thread_event(key, turn_id.as_deref(), *seq, event, *at_ms),
            Write::Title { title, preview, at_ms } => self.set_title_and_preview(key, title.as_deref(), preview.as_deref(), *at_ms),
        }
    }

    /// Why what is said in a chat waits in memory, for whoever tells the user:
    /// once for each chat until all is written, with whether it is the first chat
    /// that hears of it. (Not at the first failure: another program may have held
    /// the file for a moment.) The chats of channels count as one: the owner hears of
    /// them in the same place, and there may be a hundred customers.
    pub fn trouble_of(&self, key: &str) -> Option<(String, bool)> {
        let hears = if crate::rules::in_app(key) { key } else { "" };
        self.waiting(|w| {
            let news = w.tried && w.writes.iter().any(|(k, _)| k == key) && w.told.insert(hears.to_string());
            news.then(|| (w.why.clone(), w.told.len() == 1))
        })
    }

    /// Takes out of what waits for a chat all that was said from the first write
    /// on that `first` finds. Whether there was one.
    fn cut_waiting(&self, key: &str, first: impl Fn(&Write) -> bool) -> bool {
        self.waiting(|w| {
            let Some(from) = w.writes.iter().position(|(k, w)| k == key && first(w)) else { return false };
            let mut at = 0;
            w.writes.retain(|(k, w)| {
                at += 1;
                at <= from || k != key || !w.is_said()
            });
            true
        })
    }

    /// Runs `f` as one transaction (inside another one, too): a write that
    /// fails half-way leaves everything as it was, and thousands of rows are
    /// written in one go. One by one each is a flush of the disk.
    pub(crate) fn atomically<T>(&self, f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        // What was said before this comes first.
        self.save_again();
        let indexed = self.indexed.get();
        self.conn.execute_batch("SAVEPOINT all_of_it").map_err(|e| e.to_string())?;
        let done = f().and_then(|v| self.conn.execute_batch("RELEASE all_of_it").map(|()| v).map_err(|e| e.to_string()));
        if done.is_err() {
            let _ = self.conn.execute_batch("ROLLBACK TO all_of_it; RELEASE all_of_it");
            // A search index that was given up in between is there again, and
            // as broken as before.
            if indexed && !self.indexed.replace(true) {
                self.drop_index();
            }
        }
        done
    }

    pub fn ensure_session(
        &self,
        key: &str,
        scope: Option<&WorkspaceScope>,
        model_preset: Option<&str>,
    ) -> rusqlite::Result<()> {
        if self.session_exists(key) {
            return Ok(());
        }
        let mut meta = Map::new();
        if let Some(sc) = scope {
            meta.insert("workspace_scope".to_string(), sc.to_payload());
        }
        if let Some(p) = model_preset {
            meta.insert("model_preset".to_string(), json!(p));
        }
        self.keep(key, || Write::Session(meta.clone()), || self.insert_session(key, &meta))
    }

    fn insert_session(&self, key: &str, meta: &Map<String, Value>) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT INTO rs_sessions (key, created_at, updated_at, metadata, archived, title, preview, history_updated_at_ms)
             VALUES (?1, ?2, ?2, ?3, 0, '', '', 0)",
            params![key, Utc::now().to_rfc3339(), json!(meta).to_string()],
        )?;
        Ok(())
    }

    /// Also one whose row still waits to be written.
    pub fn session_exists(&self, key: &str) -> bool {
        let waits = self.waiting(|w| w.writes.iter().any(|(k, w)| k == key && matches!(w, Write::Session(_))));
        let there = || self.conn.query_row("SELECT 1 FROM rs_sessions WHERE key = ?1", params![key], |r| r.get::<_, i32>(0)).optional().ok().flatten();
        waits || there().is_some()
    }

    pub fn get_metadata(&self, key: &str) -> Value {
        let waits = self.waiting(|w| w.writes.iter().rev().find_map(|(k, w)| match w {
            Write::Meta(meta) | Write::Session(meta) if k == key => Some(Value::Object(meta.clone())),
            _ => None,
        }));
        if let Some(meta) = waits {
            return meta;
        }
        let raw: Option<String> = self
            .conn
            .query_row("SELECT metadata FROM rs_sessions WHERE key = ?1", params![key], |r| r.get(0))
            .optional()
            .ok()
            .flatten();
        raw.and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| json!({}))
    }

    pub fn update_metadata(&self, key: &str, mut updater: impl FnMut(&mut serde_json::Map<String, Value>)) -> rusqlite::Result<()> {
        let mut meta = match self.get_metadata(key) {
            Value::Object(m) => m,
            _ => serde_json::Map::new(),
        };
        updater(&mut meta);
        self.keep(key, || Write::Meta(meta.clone()), || self.put_metadata(key, &meta))
    }

    fn put_metadata(&self, key: &str, meta: &Map<String, Value>) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE rs_sessions SET metadata = ?1, updated_at = ?2 WHERE key = ?3",
            params![json!(meta).to_string(), Utc::now().to_rfc3339(), key],
        )?;
        Ok(())
    }

    pub fn set_title_and_preview(&self, key: &str, title: Option<&str>, preview: Option<&str>, activity_ms: i64) -> rusqlite::Result<()> {
        let later = || Write::Title { title: title.map(str::to_string), preview: preview.map(str::to_string), at_ms: activity_ms };
        self.keep(key, later, || {
            let now = Utc::now().to_rfc3339();
            if let Some(t) = title {
                self.conn.execute(
                    "UPDATE rs_sessions SET title = CASE WHEN title = '' THEN ?1 ELSE title END, updated_at = ?2, history_updated_at_ms = MAX(history_updated_at_ms, ?3) WHERE key = ?4",
                    params![t, now, activity_ms, key],
                )?;
            }
            if let Some(p) = preview {
                self.conn.execute(
                    "UPDATE rs_sessions SET preview = ?1, updated_at = ?2, history_updated_at_ms = MAX(history_updated_at_ms, ?3) WHERE key = ?4",
                    params![p, now, activity_ms, key],
                )?;
            }
            Ok(())
        })
    }

    /// The title of a session; `None` when there is no such session.
    pub fn title_of(&self, key: &str) -> Option<String> {
        self.conn.query_row("SELECT title FROM rs_sessions WHERE key = ?1", params![key], |r| r.get(0)).optional().ok().flatten()
    }

    pub fn rename_session(&self, key: &str, title: &str) -> rusqlite::Result<()> {
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "UPDATE rs_sessions SET title = ?1, updated_at = ?2 WHERE key = ?3",
            params![title, now, key],
        )?;
        Ok(())
    }

    pub fn list_sessions(&self, archived_filter: Option<bool>) -> rusqlite::Result<Vec<SessionListRow>> {
        let sql = match archived_filter {
            Some(true) => "SELECT key, created_at, updated_at, metadata, archived, title, preview, history_updated_at_ms FROM rs_sessions WHERE archived = 1 ORDER BY updated_at DESC",
            Some(false) => "SELECT key, created_at, updated_at, metadata, archived, title, preview, history_updated_at_ms FROM rs_sessions WHERE archived = 0 ORDER BY updated_at DESC",
            None => "SELECT key, created_at, updated_at, metadata, archived, title, preview, history_updated_at_ms FROM rs_sessions ORDER BY updated_at DESC",
        };
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map([], |r| {
            let key: String = r.get(0)?;
            let created_at: String = r.get(1)?;
            let updated_at: String = r.get(2)?;
            let meta_str: String = r.get(3)?;
            let archived: i64 = r.get(4)?;
            let title: String = r.get(5)?;
            let preview: String = r.get(6)?;
            let activity_ms: i64 = r.get(7)?;
            let meta: Value = serde_json::from_str(&meta_str).unwrap_or_else(|_| json!({}));
            let model_preset = meta.get("model_preset").and_then(|v| v.as_str()).map(ToString::to_string);
            let model_options = meta
                .get("model_options")
                .cloned()
                .unwrap_or_else(|| json!({ "reasoning_effort": null, "codex_fast_mode": null }));
            let workspace_scope = meta.get("workspace_scope").cloned();
            let pinned = meta.get("pinned").and_then(Value::as_bool).unwrap_or(false);
            Ok(SessionListRow {
                pinned,
                key,
                created_at,
                updated_at,
                conversation_activity_ms: if activity_ms > 0 { Some(activity_ms) } else { None },
                title,
                preview,
                archived: archived != 0,
                model_preset,
                model_options,
                workspace_scope,
                project_locked: true,
            })
        })?;
        rows.collect()
    }

    pub fn list_keys(&self) -> rusqlite::Result<Vec<String>> {
        let mut stmt = self.conn.prepare("SELECT key FROM rs_sessions ORDER BY key ASC")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        rows.collect()
    }

    pub fn set_archived(&self, keys: &[String], archived: bool) -> rusqlite::Result<()> {
        let flag = if archived { 1 } else { 0 };
        for key in keys {
            self.conn.execute(
                "UPDATE rs_sessions SET archived = ?1 WHERE key = ?2",
                params![flag, key],
            )?;
        }
        Ok(())
    }

    pub fn delete_session(&self, key: &str) -> rusqlite::Result<bool> {
        let changed = self.change(|c| c.execute("DELETE FROM rs_sessions WHERE key = ?1", params![key]))?;
        self.waiting(|w| w.writes.retain(|(k, _)| k != key));
        Ok(changed > 0)
    }

    pub fn append_message(&self, key: &str, msg: &StoredMessage) -> rusqlite::Result<()> {
        self.keep(key, || Write::Message(msg.clone()), || {
            let tc = msg.tool_calls.as_ref().map(|v| v.to_string());
            let media = msg.media.as_ref().and_then(|v| serde_json::to_string(v).ok());
            let unseen = msg.unseen.as_ref().filter(|u| !u.is_empty()).and_then(|u| serde_json::to_string(u).ok());
            self.change(|c| {
                c.execute(
                    "INSERT INTO rs_messages (session_key, role, content, tool_calls, tool_call_id, name, media, created_at_ms, unseen)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    params![key, msg.role, msg.content, tc, msg.tool_call_id, msg.name, media, msg.created_at_ms, unseen],
                )
            })?;
            Ok(())
        })
    }

    /// The oldest `upto` messages of a chat are never sent as they are again
    /// (a checkpoint stands for them): what only the model got of them goes.
    pub fn forget_unseen(&self, key: &str, upto: usize) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE rs_messages SET unseen = NULL WHERE unseen IS NOT NULL AND id IN (SELECT id FROM rs_messages WHERE session_key = ?1 ORDER BY id LIMIT ?2)",
            params![key, upto as i64],
        )?;
        Ok(())
    }

    pub fn count_messages(&self, key: &str) -> rusqlite::Result<usize> {
        let waits = self.waiting(|w| w.writes.iter().filter(|(k, w)| k == key && matches!(w, Write::Message(_))).count());
        self.conn.query_row("SELECT COUNT(*) FROM rs_messages WHERE session_key = ?1", params![key], |r| r.get::<_, i64>(0)).map(|n| n as usize + waits)
    }

    /// Keeps a note of the app for the model behind the newest message.
    pub fn note_behind(&self, key: &str, text: &str) -> rusqlite::Result<()> {
        self.keep(key, || Write::Note(text.to_string(), Utc::now().timestamp_millis()), || {
            let row = self.conn.query_row("SELECT id, unseen FROM rs_messages WHERE session_key = ?1 ORDER BY id DESC LIMIT 1", params![key], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?)));
            let Ok((id, old)) = row else { return Ok(()) };
            let mut u: Unseen = old.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
            u.notes.push(text.to_string());
            self.conn.execute("UPDATE rs_messages SET unseen = ?2 WHERE id = ?1", params![id, serde_json::to_string(&u).unwrap_or_default()])?;
            Ok(())
        })
    }

    pub fn get_messages(&self, key: &str) -> rusqlite::Result<Vec<StoredMessage>> {
        let mut stmt = self.conn.prepare(
            "SELECT role, content, tool_calls, tool_call_id, name, media, created_at_ms, unseen
             FROM rs_messages WHERE session_key = ?1 ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![key], |r| {
            let tc: Option<String> = r.get(2)?;
            let media_s: Option<String> = r.get(5)?;
            let unseen: Option<String> = r.get(7)?;
            Ok(StoredMessage {
                role: r.get(0)?,
                content: r.get(1)?,
                tool_calls: tc.and_then(|s| serde_json::from_str(&s).ok()),
                tool_call_id: r.get(3)?,
                name: r.get(4)?,
                media: media_s.and_then(|s| serde_json::from_str(&s).ok()),
                created_at_ms: r.get(6)?,
                unseen: unseen.and_then(|s| serde_json::from_str(&s).ok()),
            })
        })?;
        let mut all = rows.collect::<rusqlite::Result<Vec<StoredMessage>>>()?;
        self.waiting(|w| {
            for (_, w) in w.writes.iter().filter(|(k, _)| k == key) {
                match w {
                    Write::Message(m) => all.push(m.clone()),
                    Write::Note(text, _) => {
                        if let Some(m) = all.last_mut() {
                            m.unseen.get_or_insert_with(Default::default).notes.push(text.clone());
                        }
                    }
                    _ => {}
                }
            }
        });
        Ok(all)
    }

    pub fn clear_messages_and_events(&self, key: &str) -> rusqlite::Result<()> {
        self.change(|c| c.execute("DELETE FROM rs_messages WHERE session_key = ?1", params![key]))?;
        self.conn.execute("DELETE FROM rs_thread_events WHERE session_key = ?1", params![key])?;
        self.cut_waiting(key, |_| true);
        Ok(())
    }

    /// `/new`: what was said in a chat goes, with what `forget` takes out of its
    /// metadata, all of it or nothing. (What waits to be written is part of no
    /// transaction and would come back later: while there is any the file takes
    /// nothing anyway.)
    pub fn start_over(&self, key: &str, forget: impl FnMut(&mut Map<String, Value>)) -> Result<(), String> {
        if !self.save_again() {
            return Err(self.waiting(|w| w.why.clone()));
        }
        self.atomically(|| {
            crate::titles::outlived(self, key);
            // (That one says nothing of an error, and with some of them SQLite ends the
            // whole transaction: what comes now would then be written by itself.)
            if self.conn.is_autocommit() {
                return Err("database or disk is full".into());
            }
            self.clear_messages_and_events(key).and_then(|()| self.update_metadata(key, forget)).map_err(|e| e.to_string())
        })
    }

    pub fn append_thread_event(&self, key: &str, turn_id: Option<&str>, turn_seq: i64, event: &Value, created_at_ms: i64) -> rusqlite::Result<()> {
        let later = || Write::Event { turn_id: turn_id.map(str::to_string), seq: turn_seq, event: event.clone(), at_ms: created_at_ms };
        self.keep(key, later, || {
            self.conn.execute(
                "INSERT INTO rs_thread_events (session_key, turn_id, turn_seq, event_json, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![key, turn_id, turn_seq, event.to_string(), created_at_ms],
            )?;
            Ok(())
        })
    }

    pub fn get_thread_events(&self, key: &str, limit: usize) -> rusqlite::Result<(Vec<Value>, Vec<String>, String)> {
        let mut stmt = self.conn.prepare(
            "SELECT id, event_json, turn_id, created_at_ms FROM rs_thread_events WHERE session_key = ?1 ORDER BY id ASC",
        )?;
        let mut events = Vec::new();
        let mut completed_turns = Vec::new();
        let mut last_id = 0i64;
        let rows = stmt.query_map(params![key], |r| {
            let id: i64 = r.get(0)?;
            let ev_s: String = r.get(1)?;
            let tid: Option<String> = r.get(2)?;
            let at: i64 = r.get(3)?;
            Ok((id, ev_s, tid, at))
        })?;
        let mut show = |mut ev: Value, id: String, tid: Option<String>, at: i64| {
            if let Some(obj) = ev.as_object_mut() {
                obj.entry("projection_id").or_insert_with(|| json!(id));
                // When it happened, so the chat can say how long steps took.
                obj.entry("created_at_ms").or_insert_with(|| json!(at));
                if obj.get("event").and_then(|v| v.as_str()) == Some("turn_end") {
                    if let Some(t) = tid {
                        completed_turns.push(t);
                    }
                }
            }
            events.push(ev);
        };
        for row in rows {
            let (id, ev_s, tid, at) = row?;
            last_id = id;
            if let Ok(ev) = serde_json::from_str::<Value>(&ev_s) {
                show(ev, format!("ev:{id}"), tid, at);
            }
        }
        self.waiting(|w| {
            for (_, w) in w.writes.iter().filter(|(k, _)| k == key) {
                if let Write::Event { turn_id, seq, event, at_ms } = w {
                    show(event.clone(), format!("ev:w{at_ms}-{seq}"), turn_id.clone(), *at_ms);
                }
            }
        });
        if events.len() > limit && limit > 0 {
            let start = events.len() - limit;
            events = events.split_off(start);
        }
        Ok((events, completed_turns, format!("rev-{last_id}")))
    }

    /// The task list as the chat has it on screen: the one its events show last.
    pub fn last_todos(&self, key: &str) -> Option<Value> {
        let sql = "SELECT event_json FROM rs_thread_events WHERE session_key = ?1 AND event_json LIKE '%\"event\":\"todos\"%' ORDER BY id DESC LIMIT 1";
        let raw: String = self.conn.query_row(sql, params![key], |r| r.get(0)).optional().ok().flatten()?;
        let mut ev: Value = serde_json::from_str(&raw).ok()?;
        Some(ev.get_mut("todos")?.take()).filter(|list| list.as_array().is_some_and(|l| !l.is_empty()))
    }

    /// What the user typed and the assistant's final answers after `after_ms`,
    /// oldest first, the newest `limit`. Read from the thread events: they have
    /// the user's own words without the notes added for the model, and tell a
    /// message of the user from one of cron or a subagent.
    /// When the last event of a chat was stored (ms); 0 when it has none.
    pub fn last_event_ms(&self, key: &str) -> i64 {
        self.conn.query_row("SELECT IFNULL(MAX(created_at_ms), 0) FROM rs_thread_events WHERE session_key = ?1", [key], |r| r.get(0)).unwrap_or(0)
    }

    pub fn talk_since(&self, key: &str, after_ms: i64, limit: usize) -> rusqlite::Result<Vec<Said>> {
        let mut stmt = self.conn.prepare(
            "SELECT event_json, created_at_ms FROM rs_thread_events
             WHERE session_key = ?1 AND created_at_ms > ?2
               AND (event_json LIKE '%\"event\":\"user_message\"%'
                    OR (event_json LIKE '%\"event\":\"stream_end\"%' AND event_json NOT LIKE '%\"resuming\":true%'))
             ORDER BY id DESC LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![key, after_ms, limit as i64], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        let mut out: Vec<Said> = Vec::new();
        for (json, at_ms) in rows.flatten() {
            let Ok(ev) = serde_json::from_str::<Value>(&json) else { continue };
            let user = match ev.get("event").and_then(Value::as_str) {
                Some("user_message") if ev.get("origin").and_then(Value::as_str).is_none_or(|o| o == "user") => true,
                Some("stream_end") => false,
                _ => continue,
            };
            let text = ev.get("text").and_then(Value::as_str).unwrap_or("").trim().to_string();
            if !text.is_empty() {
                out.push(Said { at_ms, user, text });
            }
        }
        out.reverse();
        Ok(out)
    }

    pub fn get_prompts(&self, key: &str) -> rusqlite::Result<(Vec<Value>, String)> {
        let mut stmt = self.conn.prepare(
            "SELECT id, event_json, created_at_ms FROM rs_thread_events WHERE session_key = ?1 ORDER BY id ASC",
        )?;
        let mut prompts = Vec::new();
        let mut last_id = 0i64;
        let rows = stmt.query_map(params![key], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?))
        })?;
        for row in rows {
            let (id, ev_s, ts) = row?;
            last_id = id;
            if let Ok(ev) = serde_json::from_str::<Value>(&ev_s) {
                if ev.get("event").and_then(|v| v.as_str()) == Some("user_message") {
                    let text = ev.get("text").and_then(|v| v.as_str()).unwrap_or("");
                    let preview: String = text.chars().take(120).collect();
                    let turn_id = ev.get("turn_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let input_id = ev.get("input_id").and_then(|v| v.as_str()).map(ToString::to_string);
                    prompts.push(json!({
                        "id": format!("prompt:{id}"),
                        "inputId": input_id,
                        "preview": preview,
                        "answerPreview": "",
                        "createdAt": ts,
                        "cursor": id.to_string(),
                        "turnId": turn_id,
                    }));
                }
            }
        }
        Ok((prompts, format!("rev-{last_id}")))
    }

    /// Copies a chat into a new one, with its metadata: all of it, or only what
    /// was created before `until_ms`.
    pub fn fork_session(
        &self,
        source_key: &str,
        target_key: &str,
        until_ms: Option<i64>,
        title: Option<&str>,
    ) -> rusqlite::Result<bool> {
        /// Events a copy gets, the newest.
        const EVENTS: usize = 10_000;
        let stays = |at_ms: i64| until_ms.is_none_or(|t| at_ms < t);
        if !self.session_exists(source_key) {
            return Ok(false);
        }
        let meta = self.get_metadata(source_key);
        let now = Utc::now().to_rfc3339();
        let fork_title = title.unwrap_or("Forked chat");
        self.conn.execute(
            "INSERT OR REPLACE INTO rs_sessions (key, created_at, updated_at, metadata, archived, title, preview, history_updated_at_ms)
             VALUES (?1, ?2, ?2, ?3, 0, ?4, '', 0)",
            params![target_key, now, meta.to_string(), fork_title],
        )?;

        for m in self.get_messages(source_key)?.iter().filter(|m| stays(m.created_at_ms)) {
            self.append_message(target_key, m)?;
        }

        let created = |ev: &Value| ev.get("created_at_ms").and_then(|v| v.as_i64()).unwrap_or(0);
        let (mut events, _, _) = self.get_thread_events(source_key, 0)?;
        events.retain(|ev| stays(created(ev)));
        let older = events.len().saturating_sub(EVENTS);
        for ev in &events[older..] {
            let tid = ev.get("turn_id").and_then(|v| v.as_str());
            let seq = ev.get("turn_seq").and_then(|v| v.as_i64()).unwrap_or(0);
            let mut copy = ev.clone();
            if let Some(obj) = copy.as_object_mut() {
                let chat_id = target_key.strip_prefix("websocket:").unwrap_or(target_key);
                obj.insert("chat_id".to_string(), json!(chat_id));
            }
            self.append_thread_event(target_key, tid, seq, &copy, created(ev))?;
        }
        Ok(true)
    }

    pub fn truncate_from_turn(&self, key: &str, turn_id: &str) -> rusqlite::Result<()> {
        let first_ev_ts: Option<i64> = self
            .conn
            .query_row(
                "SELECT MIN(created_at_ms) FROM rs_thread_events WHERE session_key = ?1 AND turn_id = ?2",
                params![key, turn_id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();

        if let Some(ts) = first_ev_ts {
            self.conn.execute(
                "DELETE FROM rs_thread_events WHERE session_key = ?1 AND created_at_ms >= ?2",
                params![key, ts],
            )?;
            self.change(|c| c.execute("DELETE FROM rs_messages WHERE session_key = ?1 AND created_at_ms >= ?2", params![key, ts]))?;
        }
        Ok(())
    }

    /// Deletes messages and thread events created at or after `ts_ms`.
    pub fn truncate_from_time(&self, key: &str, ts_ms: i64) -> rusqlite::Result<()> {
        self.conn.execute("DELETE FROM rs_thread_events WHERE session_key = ?1 AND created_at_ms >= ?2", params![key, ts_ms])?;
        self.change(|c| c.execute("DELETE FROM rs_messages WHERE session_key = ?1 AND created_at_ms >= ?2", params![key, ts_ms]))?;
        self.cut_waiting(key, |w| w.at_ms() >= ts_ms);
        Ok(())
    }

    /// The stored event of a message in the chat, by when it was sent and what
    /// it says. The time alone does not tell: a chat that is kept in sync with
    /// another app may have something else at that moment by now.
    fn message_event(&self, key: &str, at_ms: i64, text: &str) -> rusqlite::Result<Option<i64>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, event_json, created_at_ms FROM rs_thread_events
             WHERE session_key = ?1 AND event_json LIKE '%\"user_message\"%' ORDER BY id DESC",
        )?;
        let rows = stmt.query_map(params![key], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)))?;
        for row in rows {
            let (id, json, stored_at) = row?;
            let Ok(ev) = serde_json::from_str::<Value>(&json) else { continue };
            if is_message(&ev, stored_at, at_ms, text) {
                return Ok(Some(id));
            }
        }
        Ok(None)
    }

    /// Whether the message `text` sent at `at_ms` is still in the chat. One that
    /// cannot be looked for now has not gone.
    pub fn has_message(&self, key: &str, at_ms: i64, text: &str) -> bool {
        let waits = |w: &Write| matches!(w, Write::Event { event, at_ms: stored_at, .. } if is_message(event, *stored_at, at_ms, text));
        self.waiting(|w| w.writes.iter().any(|(k, w)| k == key && waits(w))) || !matches!(self.message_event(key, at_ms, text), Ok(None))
    }

    /// Deletes the message `text` sent at `at_ms` and everything after it.
    /// False, and nothing is touched, when it is not in the chat (any more).
    /// Nothing is touched by an error either: the model would not know what the
    /// chat still shows.
    pub fn truncate_from_message(&self, key: &str, at_ms: i64, text: &str) -> rusqlite::Result<bool> {
        let Some(event) = self.message_event(key, at_ms, text)? else {
            // It may still wait to be written.
            return Ok(self.cut_waiting(key, |w| matches!(w, Write::Event { event, at_ms: stored_at, .. } if is_message(event, *stored_at, at_ms, text))));
        };
        // Not by the time alone: in an imported chat the turn before ends in the
        // same millisecond, and two messages may have been read in the same one.
        // (Older versions stored what the model gets a moment after the event.)
        self.change(|c| {
            let both = c.unchecked_transaction()?;
            both.execute(
                "DELETE FROM rs_messages WHERE session_key = ?1
                 AND id >= (SELECT id FROM rs_messages WHERE session_key = ?1 AND role = 'user' AND created_at_ms >= ?2 ORDER BY created_at_ms, content <> ?3, id LIMIT 1)",
                params![key, at_ms, text],
            )?;
            let events = both.execute("DELETE FROM rs_thread_events WHERE session_key = ?1 AND id >= ?2", params![key, event])?;
            both.commit()?;
            Ok(events)
        })?;
        // Whatever waits was said later.
        self.cut_waiting(key, |_| true);
        Ok(true)
    }

    /// For a chat with several people in it: the chats of that same group (its
    /// threads). `None`: it is a direct chat or a local one.
    pub fn group_chats(&self, key: &str) -> Option<Vec<String>> {
        let meta = self.get_metadata(key);
        // (A copy of such a chat that the user made for themselves has its metadata too.)
        let group = |c: &&str| meta["channel_group"] == true || crate::channels::read_by_others(c);
        let channel = meta["channel"].as_str().filter(group).map(|c| format!("{c}:")).filter(|c| key.starts_with(c))?;
        let sql = "SELECT key FROM rs_sessions WHERE substr(key, 1, length(?1)) = ?1 AND json_valid(metadata) AND json_extract(metadata, '$.channel_target.chat_id') = ?2";
        let keys = self.conn.prepare_cached(sql).and_then(|mut stmt| {
            let rows = stmt.query_map(params![channel, meta["channel_target"]["chat_id"].as_str()], |r| r.get(0))?;
            rows.collect()
        });
        Some(keys.unwrap_or_default())
    }

    /// The session of a chat the platform knows by this id, where the key says
    /// more than that and ends with it: `discord:<channel>:thread:<id>`.
    pub fn session_of_chat(&self, channel: &str, chat_id: &str) -> Option<String> {
        let sql = "SELECT key FROM rs_sessions WHERE substr(key, 1, length(?1)) = ?1 AND substr(key, -length(?2)) = ?2 AND json_valid(metadata) AND json_extract(metadata, '$.channel_target.chat_id') = ?3";
        self.conn.query_row(sql, params![format!("{channel}:"), format!(":{chat_id}"), chat_id], |r| r.get(0)).ok()
    }

    /// Where a chat stands now, for [`DbStore::rewind`].
    pub fn mark(&self, key: &str) -> Mark {
        // There may be room again since the last try.
        self.save_again();
        let last = |table: &str| self.conn.query_row(&format!("SELECT COALESCE(MAX(id), 0) FROM {table}"), [], |r| r.get(0)).unwrap_or(i64::MAX);
        let row = self.conn.query_row("SELECT preview, updated_at, history_updated_at_ms FROM rs_sessions WHERE key = ?1", params![key], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)));
        let mut row: Option<(String, String, i64)> = row.ok();
        let mut at_ms = 0;
        self.waiting(|w| {
            for (_, w) in w.writes.iter().filter(|(k, _)| k == key) {
                at_ms = Utc::now().timestamp_millis();
                if let (Some((shown, _, active)), Write::Title { preview, at_ms, .. }) = (&mut row, w) {
                    if let Some(p) = preview {
                        *shown = p.clone();
                    }
                    *active = (*active).max(*at_ms);
                }
            }
        });
        Mark { message: last("rs_messages"), event: last("rs_thread_events"), row, at_ms }
    }

    /// Takes back what a background run wrote into a chat since `mark`: the
    /// task, its steps and its answer. What the `message` tool sent stays. When
    /// the user wrote something meanwhile, or (`keep_work`) tools have done work
    /// the next attempt should know of, only the answers `empty` picks out go.
    /// Nothing goes that is older than the mark, also when it was written later.
    pub fn rewind(&self, key: &str, mark: &Mark, keep_work: bool, empty: impl Fn(&str) -> bool) -> rusqlite::Result<bool> {
        // (Of what waits to be written, or did by then, the time tells.)
        let waits = |role: &str| self.waiting(|w| w.writes.iter().filter(|(k, w)| k == key && matches!(w, Write::Message(m) if m.role == role && m.created_at_ms >= mark.at_ms)).count() as i64);
        let count = |role: &str| self.conn.query_row("SELECT COUNT(*) FROM rs_messages WHERE session_key = ?1 AND id > ?2 AND created_at_ms >= ?3 AND role = ?4", params![key, mark.message, mark.at_ms, role], |r| r.get::<_, i64>(0)).map(|n| n + waits(role));
        let whole = count("user")? <= 1 && !(keep_work && count("tool")? > 0);
        let goes = |w: &Write| match w {
            Write::Event { turn_id: None, .. } => false,
            _ if whole => true,
            Write::Message(m) => m.role == "assistant" && m.tool_calls.is_none() && empty(&m.content),
            Write::Event { event, .. } => event["event"] == "stream_end" && event["text"].as_str().is_some_and(&empty),
            _ => false,
        };
        self.waiting(|w| w.writes.retain(|(k, w)| k != key || w.at_ms() < mark.at_ms || !goes(w)));
        if whole {
            self.change(|c| c.execute("DELETE FROM rs_messages WHERE session_key = ?1 AND id > ?2 AND created_at_ms >= ?3", params![key, mark.message, mark.at_ms]))?;
            self.conn.execute("DELETE FROM rs_thread_events WHERE session_key = ?1 AND id > ?2 AND created_at_ms >= ?3 AND turn_id IS NOT NULL", params![key, mark.event, mark.at_ms])?;
        } else {
            let pick = |sql: &str, after: i64| -> rusqlite::Result<Vec<i64>> {
                let mut stmt = self.conn.prepare(sql)?;
                let rows = stmt.query_map(params![key, after, mark.at_ms], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?)))?;
                Ok(rows.flatten().filter(|(_, t)| t.as_deref().is_some_and(&empty)).map(|(id, _)| id).collect())
            };
            for id in pick("SELECT id, content FROM rs_messages WHERE session_key = ?1 AND id > ?2 AND created_at_ms >= ?3 AND role = 'assistant' AND tool_calls IS NULL", mark.message)? {
                self.change(|c| c.execute("DELETE FROM rs_messages WHERE id = ?1", params![id]))?;
            }
            for id in pick("SELECT id, json_extract(event_json, '$.text') FROM rs_thread_events WHERE session_key = ?1 AND id > ?2 AND created_at_ms >= ?3 AND json_extract(event_json, '$.event') = 'stream_end'", mark.event)? {
                self.conn.execute("DELETE FROM rs_thread_events WHERE id = ?1", params![id])?;
            }
        }
        // A summary made meanwhile must not cover messages that are still to come.
        let left: i64 = self.conn.query_row("SELECT COUNT(*) FROM rs_messages WHERE session_key = ?1", params![key], |r| r.get(0))?;
        if self.get_metadata(key).get("archived_upto").and_then(Value::as_i64).is_some_and(|n| n > left) {
            self.update_metadata(key, |m| {
                m.insert("archived_upto".into(), json!(left));
            })?;
        }
        if let (true, Some((preview, updated, active))) = (whole, &mark.row) {
            self.conn.execute("UPDATE rs_sessions SET preview = ?1, updated_at = ?2, history_updated_at_ms = ?3 WHERE key = ?4", params![preview, updated, active, key])?;
        }
        Ok(whole)
    }

    pub fn record_usage(
        &self,
        provider: &str,
        model: &str,
        source: &str,
        input_tokens: i64,
        output_tokens: i64,
        cache_read_tokens: i64,
        cache_write_tokens: i64,
        failed: bool,
        duration_ms: i64,
    ) -> rusqlite::Result<()> {
        let date = Utc::now().format("%Y-%m-%d").to_string();
        self.conn.execute(
            "INSERT INTO rs_usage (date, provider, model, source, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, failed, duration_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![date, provider, model, source, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, failed as i64, duration_ms],
        )?;
        Ok(())
    }

    /// Usage since `since_date` (`YYYY-MM-DD`, UTC like `record_usage`), one
    /// row per date, provider, model and source, oldest first.
    pub fn usage_rows_since(&self, since_date: &str) -> rusqlite::Result<Vec<UsageRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT date, provider, model, source, COUNT(*), SUM(failed), SUM(input_tokens), SUM(output_tokens),
                    SUM(cache_read_tokens), SUM(cache_write_tokens), SUM(duration_ms)
             FROM rs_usage WHERE date >= ?1
             GROUP BY date, provider, model, source ORDER BY date ASC",
        )?;
        let rows = stmt.query_map(params![since_date], |r| {
            Ok(UsageRow {
                date: r.get(0)?,
                provider: r.get(1)?,
                model: r.get(2)?,
                source: r.get(3)?,
                requests: r.get(4)?,
                failed: r.get(5)?,
                input_tokens: r.get(6)?,
                output_tokens: r.get(7)?,
                cache_read_tokens: r.get(8)?,
                cache_write_tokens: r.get(9)?,
                duration_ms: r.get(10)?,
            })
        })?;
        rows.collect()
    }

    /// The last completed `model_request` event of a session (its
    /// `request_usage` is the real usage of the latest model call).
    pub fn last_model_request_event(&self, key: &str) -> Option<Value> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT event_json FROM rs_thread_events
                 WHERE session_key = ?1 AND event_json LIKE '%\"model_request\"%' AND event_json LIKE '%\"completed\"%'
                 ORDER BY id DESC LIMIT 5",
            )
            .ok()?;
        let rows = stmt.query_map(params![key], |r| r.get::<_, String>(0)).ok()?;
        let found = rows.flatten().filter_map(|s| serde_json::from_str::<Value>(&s).ok()).find(|v| {
            v.get("event").and_then(Value::as_str) == Some("model_request")
                && v.get("phase").and_then(Value::as_str) == Some("completed")
        });
        found
    }

    /// Usage of the last 30 days, today included (UTC, as the Usage page counts
    /// them), newest first; days without any are left out.
    pub fn usage_payload(&self) -> Value {
        let today = Utc::now().date_naive();
        let since = today - chrono::Duration::days(29);
        let mut stmt = match self.conn.prepare(
            "SELECT date, SUM(input_tokens), SUM(output_tokens), SUM(cache_read_tokens), COUNT(*), SUM(duration_ms), SUM(cache_write_tokens), SUM(failed)
             FROM rs_usage WHERE date BETWEEN ?1 AND ?2 GROUP BY date ORDER BY date DESC",
        ) {
            Ok(s) => s,
            Err(_) => return json!({ "days": [], "total_tokens_30d": 0, "requests_30d": 0 }),
        };
        let mut days = Vec::new();
        let mut total_30d = 0i64;
        let mut req_30d = 0i64;
        let mut failed_30d = 0i64;
        if let Ok(rows) = stmt.query_map(params![since.to_string(), today.to_string()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, i64>(7)?,
            ))
        }) {
            for row in rows.flatten() {
                let (date, inp, out, cache, reqs, dur, cache_w, failed) = row;
                let tot = inp + out;
                total_30d += tot;
                req_30d += reqs;
                failed_30d += failed;
                days.push(json!({
                    "date": date,
                    "input_tokens": inp,
                    "output_tokens": out,
                    "cache_read_tokens": cache,
                    "cache_write_tokens": cache_w,
                    "cache_read_observed_input_tokens": inp,
                    "cache_write_observed_input_tokens": inp,
                    "total_tokens": tot,
                    "requests": reqs,
                    "successful_requests": reqs - failed,
                    "failed_requests": failed,
                    "duration_ms": dur,
                }));
            }
        }
        json!({
            "days": days,
            "total_tokens": total_30d,
            "total_tokens_30d": total_30d,
            "requests_30d": req_30d,
            "failed_requests_30d": failed_30d,
            "revision": format!("u-{req_30d}-{total_30d}"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Thirty days, not thirty days with some use in them: whoever uses PUNI once
    /// a week reads of five weeks at most.
    #[test]
    fn thirty_days_are_thirty_days() {
        let path = std::env::temp_dir().join(format!("punibot-usage-{}.sqlite3", uuid::Uuid::new_v4().simple()));
        let db = DbStore::open(&path).unwrap();
        // (Newest first, as they come back; the first one is of a clock that ran ahead.)
        for back in [-3, 0, 7, 14, 21, 28, 29, 30, 35, 200] {
            let day = (Utc::now() - chrono::Duration::days(back)).format("%Y-%m-%d").to_string();
            db.conn
                .execute(
                    "INSERT INTO rs_usage (date, provider, model, source, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, failed, duration_ms)
                     VALUES (?1, 'p', 'm', 'user', 90, 10, 0, 0, ?2, 1)",
                    params![day, (back == 7) as i64],
                )
                .unwrap();
        }
        let u = db.usage_payload();
        assert_eq!((&u["total_tokens_30d"], &u["requests_30d"], &u["failed_requests_30d"]), (&json!(600), &json!(6), &json!(1)));
        let days: Vec<&str> = u["days"].as_array().unwrap().iter().filter_map(|d| d["date"].as_str()).collect();
        assert!(days.len() == 6 && days[0] == Utc::now().format("%Y-%m-%d").to_string() && days.windows(2).all(|d| d[0] > d[1]), "{days:?}");
        drop(db);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn usage_rows_group_by_day_model_and_source() {
        let path = std::env::temp_dir().join(format!("punibot-usage-{}.sqlite3", uuid::Uuid::new_v4().simple()));
        let db = DbStore::open(&path).unwrap();
        db.record_usage("openai", "gpt", "user", 100, 10, 40, 0, false, 1_000).unwrap();
        db.record_usage("openai", "gpt", "user", 200, 20, 0, 5, false, 3_000).unwrap();
        db.record_usage("openai", "gpt", "user", 0, 0, 0, 0, true, 500).unwrap();
        db.record_usage("anthropic", "claude", "background", 50, 5, 0, 0, false, 700).unwrap();
        db.conn
            .execute(
                "INSERT INTO rs_usage (date, provider, model, source, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, failed, duration_ms)
                 VALUES ('2000-01-01', 'openai', 'gpt', 'user', 9, 9, 0, 0, 0, 1)",
                [],
            )
            .unwrap();
        let today = Utc::now().format("%Y-%m-%d").to_string();
        let rows = db.usage_rows_since(&today).unwrap();
        assert_eq!(rows.len(), 2);
        let gpt = rows.iter().find(|r| r.model == "gpt").unwrap();
        assert_eq!((gpt.requests, gpt.failed, gpt.input_tokens, gpt.output_tokens), (3, 1, 300, 30));
        assert_eq!((gpt.cache_read_tokens, gpt.cache_write_tokens, gpt.duration_ms), (40, 5, 4_500));
        assert_eq!(rows.iter().find(|r| r.model == "claude").unwrap().source, "background");
        assert_eq!(db.usage_rows_since("1999-12-31").unwrap().len(), 3);
        drop(db);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn talk_is_what_the_user_typed_and_the_final_answers() {
        let path = std::env::temp_dir().join(format!("punibot-talk-{}.sqlite3", uuid::Uuid::new_v4().simple()));
        let db = DbStore::open(&path).unwrap();
        db.ensure_session("websocket:a", None, None).unwrap();
        let evs = [
            json!({ "event": "user_message", "text": "old" }),
            json!({ "event": "stream_end", "text": "old answer", "resuming": false }),
            json!({ "event": "user_message", "text": "nhớ là mình thích trà", "origin": "user" }),
            json!({ "event": "user_message", "text": "check the mail", "origin": "cron" }),
            json!({ "event": "stream_end", "text": "let me look", "resuming": true }),
            json!({ "event": "message", "kind": "tool_hint", "text": "says \"event\":\"user_message\" in it" }),
            json!({ "event": "stream_end", "text": "Đã nhớ \"resuming\":true", "resuming": false }),
        ];
        for (i, ev) in evs.iter().enumerate() {
            db.append_thread_event("websocket:a", None, 1, ev, 10 + i as i64).unwrap();
        }
        let said = |after, limit| db.talk_since("websocket:a", after, limit).unwrap().into_iter().map(|s| (s.at_ms, s.user, s.text)).collect::<Vec<_>>();
        assert_eq!(said(11, 20), [(12, true, "nhớ là mình thích trà".to_string()), (16, false, "Đã nhớ \"resuming\":true".to_string())]);
        assert_eq!(said(0, 20).len(), 4);
        assert_eq!(said(0, 1)[0].0, 16);
        assert!(db.talk_since("websocket:none", 0, 5).unwrap().is_empty());
        drop(db);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_background_run_is_taken_back() {
        let path = std::env::temp_dir().join(format!("punibot-rewind-{}.sqlite3", uuid::Uuid::new_v4().simple()));
        let db = DbStore::open(&path).unwrap();
        let key = "websocket:a";
        db.ensure_session(key, None, None).unwrap();
        let say = |role: &str, text: &str| db.append_message(key, &StoredMessage { role: role.into(), content: text.into(), tool_calls: None, tool_call_id: None, name: None, media: None, created_at_ms: 5, unseen: None }).unwrap();
        let event = |turn: Option<&str>, kind: &str, text: &str| db.append_thread_event(key, turn, 1, &json!({ "event": kind, "text": text }), 5).unwrap();
        let texts = || db.get_messages(key).unwrap().into_iter().map(|m| m.content).collect::<Vec<_>>();
        let silent = |t: &str| t == "NO_REPLY";
        say("user", "hi");
        db.set_title_and_preview(key, None, Some("hi"), 3).unwrap();
        // The run wrote a task, a step and an answer, sent a file, and the chat was summarized meanwhile.
        let run = |db: &DbStore| {
            let mark = db.mark(key);
            for (role, text) in [("user", "task"), ("tool", "step"), ("assistant", "NO_REPLY")] {
                say(role, text);
            }
            event(Some("t"), "user_message", "task");
            event(Some("t"), "stream_end", "NO_REPLY");
            mark
        };
        let mark = run(&db);
        event(None, "message", "[Attached file: a.pdf]");
        db.set_title_and_preview(key, None, Some("NO_REPLY"), 9).unwrap();
        db.update_metadata(key, |m| {
            m.insert("archived_upto".into(), json!(3));
        })
        .unwrap();
        assert!(db.rewind(key, &mark, false, silent).unwrap());
        assert_eq!(texts(), ["hi"]);
        assert_eq!(db.get_thread_events(key, 9).unwrap().0.len(), 1, "what was sent stays");
        let row = db.list_sessions(None).unwrap().remove(0);
        assert_eq!((row.preview.as_str(), row.conversation_activity_ms), ("hi", Some(3)));
        assert_eq!(db.get_metadata(key)["archived_upto"], 1);
        // Work that the next attempt has to know of stays.
        let mark = run(&db);
        assert!(!db.rewind(key, &mark, true, silent).unwrap());
        assert_eq!(texts(), ["hi", "task", "step"]);
        // The user wrote meanwhile: only the empty answer goes.
        let mark = run(&db);
        say("user", "and the weather?");
        say("assistant", "sunny");
        assert!(!db.rewind(key, &mark, false, silent).unwrap());
        assert_eq!(texts()[3..], ["task", "step", "and the weather?", "sunny"]);
        assert!(db.get_thread_events(key, 99).unwrap().0.iter().all(|e| e["text"] != "NO_REPLY"));
        drop(db);
        let _ = std::fs::remove_file(path);
    }

    /// A full drive: the file may not grow any more.
    fn full(db: &DbStore, full: bool) {
        let pages = if full { db.conn.query_row("PRAGMA page_count", [], |r| r.get(0)).unwrap() } else { 1_000_000i64 };
        db.conn.execute_batch(&format!("PRAGMA max_page_count = {pages}")).unwrap();
    }

    fn say(db: &DbStore, key: &str, role: &str, text: &str, at_ms: i64) {
        let kind = if role == "user" { "user_message" } else { "stream_end" };
        db.append_thread_event(key, Some("t"), 1, &json!({ "event": kind, "text": text, "created_at_ms": at_ms }), at_ms).unwrap();
        db.append_message(key, &StoredMessage { role: role.into(), content: text.into(), tool_calls: None, tool_call_id: None, name: None, media: None, created_at_ms: at_ms, unseen: None }).unwrap();
    }

    fn texts(db: &DbStore, key: &str) -> Vec<String> {
        db.get_messages(key).unwrap().into_iter().map(|m| m.content).collect()
    }

    /// Messages and events that are in the file.
    fn rows(db: &DbStore) -> i64 {
        db.conn.query_row("SELECT (SELECT COUNT(*) FROM rs_messages) + (SELECT COUNT(*) FROM rs_thread_events)", [], |r| r.get(0)).unwrap()
    }

    /// What the file does not take waits in its order, and the chats are read
    /// with it, also one that begins meanwhile. With room again it is written once.
    #[test]
    fn what_a_full_drive_does_not_take_is_kept() {
        let path = std::env::temp_dir().join(format!("punibot-full-{}.sqlite3", uuid::Uuid::new_v4().simple()));
        let db = DbStore::open(&path).unwrap();
        let (a, b) = ("websocket:a", "websocket:b");
        db.ensure_session(a, None, None).unwrap();
        say(&db, a, "user", "một", 1);
        full(&db, true);
        // The short ones would still fit: they wait behind the long one.
        let long = "hai ".repeat(100_000);
        say(&db, a, "assistant", &long, 2);
        say(&db, a, "user", "ba", 3);
        db.note_behind(a, "[PUNI] ghi chú").unwrap();
        db.update_metadata(a, |m| {
            m.insert("goal".into(), json!("g"));
        })
        .unwrap();
        db.ensure_session(b, Some(&WorkspaceScope::new("C:\\x", true)), None).unwrap();
        say(&db, b, "user", "mới", 4);
        db.set_title_and_preview(b, Some("Mới"), Some("mới"), 4).unwrap();
        db.update_metadata(b, |m| {
            m.insert("todos".into(), json!([1]));
        })
        .unwrap();

        let whole = |when: &str| {
            assert!(texts(&db, a) == ["một", long.as_str(), "ba"] && db.count_messages(a).unwrap() == 3, "{when}");
            assert_eq!(db.get_messages(a).unwrap()[2].unseen.as_ref().unwrap().notes, ["[PUNI] ghi chú"], "{when}");
            let events = db.get_thread_events(a, 0).unwrap().0;
            assert!(events.len() == 3 && events[2]["text"] == "ba" && events[2]["projection_id"].is_string(), "{when}");
            assert_eq!(db.get_metadata(a)["goal"], "g", "{when}");
            assert_eq!((texts(&db, b), db.get_thread_events(b, 0).unwrap().0.len(), db.session_exists(b)), (vec!["mới".to_string()], 1, true), "{when}");
            let meta = db.get_metadata(b);
            assert!(meta["workspace_scope"]["project_path"] == "C:\\x" && meta["todos"] == json!([1]), "{when}: {meta}");
        };
        whole("while it waits");
        assert_eq!((rows(&db), db.save_again()), (2, false));
        // Each chat hears of it once.
        assert_eq!(db.trouble_of(a), Some(("database or disk is full".to_string(), true)));
        assert_eq!((db.trouble_of(a), db.trouble_of(b).map(|t| t.1)), (None, Some(false)));

        full(&db, false);
        assert!(db.save_again());
        assert_eq!((rows(&db), db.trouble_of(a)), (8, None));
        whole("once it is written");
        assert_eq!(db.title_of(b).as_deref(), Some("Mới"));
        drop(db);
        let _ = std::fs::remove_file(path);
    }

    /// What is edited, taken back or deleted while it waits is not written later,
    /// and nothing waits for a chat that is not there.
    #[test]
    fn what_waits_can_be_taken_back() {
        let path = std::env::temp_dir().join(format!("punibot-waits-{}.sqlite3", uuid::Uuid::new_v4().simple()));
        let db = DbStore::open(&path).unwrap();
        let (a, b) = ("websocket:a", "websocket:b");
        db.ensure_session(a, None, None).unwrap();
        say(&db, a, "user", "một", 1);
        full(&db, true);
        let long = "hai ".repeat(100_000);
        say(&db, a, "assistant", &long, 2);
        say(&db, a, "user", "ba", 3);
        say(&db, a, "assistant", "bốn", 4);
        assert!(db.has_message(a, 3, "ba") && !db.has_message(a, 3, "năm"));
        assert!(db.truncate_from_message(a, 3, "ba").unwrap() && !db.truncate_from_message(a, 3, "ba").unwrap());
        assert!(texts(&db, a) == ["một", long.as_str()]);
        // A run that had nothing to tell.
        let mark = db.mark(a);
        say(&db, a, "user", "việc theo lịch", mark.at_ms);
        say(&db, a, "assistant", "NO_REPLY", mark.at_ms);
        assert!(db.rewind(a, &mark, false, |t| t == "NO_REPLY").unwrap());
        assert_eq!(texts(&db, a).len(), 2);
        db.ensure_session(b, None, None).unwrap();
        say(&db, b, "user", "mới", 5);
        db.delete_session(b).unwrap();
        assert!(!db.session_exists(b) && texts(&db, b).is_empty());

        full(&db, false);
        assert!(db.save_again());
        assert!(texts(&db, a) == ["một", long.as_str()] && !db.session_exists(b));
        assert_eq!(rows(&db), 4);
        assert!(db.append_thread_event(b, None, 1, &json!({}), 6).is_err());
        assert!(db.waiting(|w| w.writes.is_empty()));
        drop(db);
        let _ = std::fs::remove_file(path);
    }

    /// An answer that waited for room is written down while a scheduled run goes on,
    /// or right before it. The run had nothing to tell and takes itself back: the
    /// answer stays, also in the list of chats.
    #[test]
    fn a_run_takes_back_nothing_that_waited() {
        for (room_before, keep_work) in [(true, false), (true, true), (false, false), (false, true)] {
            let path = std::env::temp_dir().join(format!("punibot-waited-{}.sqlite3", uuid::Uuid::new_v4().simple()));
            let db = DbStore::open(&path).unwrap();
            let a = "websocket:a";
            db.ensure_session(a, None, None).unwrap();
            say(&db, a, "user", "một", 1);
            full(&db, true);
            let long = "hai ".repeat(100_000);
            say(&db, a, "assistant", &long, 2);
            db.set_title_and_preview(a, None, Some("hai"), 2).unwrap();
            full(&db, !room_before);
            let mark = db.mark(a);
            full(&db, false);
            let now = Utc::now().timestamp_millis();
            for (role, text) in [("user", "việc theo lịch"), ("tool", "đã xem"), ("assistant", "NO_REPLY")] {
                say(&db, a, role, text, now);
            }
            db.set_title_and_preview(a, None, Some("NO_REPLY"), now).unwrap();
            assert_eq!(rows(&db), 10, "all of it is in the file");
            // (Work the next attempt has to know of stays as well: then only the answer goes.)
            assert_eq!(db.rewind(a, &mark, keep_work, |t| t == "NO_REPLY").unwrap(), !keep_work);
            let all = ["một", long.as_str(), "việc theo lịch", "đã xem"];
            let left = if keep_work { 4 } else { 2 };
            assert!(texts(&db, a) == all[..left], "room before the run: {room_before}, {keep_work}");
            assert_eq!(db.get_thread_events(a, 0).unwrap().0.len(), left);
            let row = db.list_sessions(None).unwrap().remove(0);
            assert!(keep_work || (row.preview.as_str(), row.conversation_activity_ms) == ("hai", Some(2)), "{}", row.preview);
            drop(db);
            let _ = std::fs::remove_file(path);
        }
    }

    #[test]
    fn last_model_request_event_skips_other_events() {
        let path = std::env::temp_dir().join(format!("punibot-lastreq-{}.sqlite3", uuid::Uuid::new_v4().simple()));
        let db = DbStore::open(&path).unwrap();
        db.ensure_session("websocket:a", None, None).unwrap();
        assert!(db.last_model_request_event("websocket:a").is_none());
        let done = json!({ "event": "model_request", "phase": "completed", "request_usage": { "prompt_tokens": 7 } });
        db.append_thread_event("websocket:a", None, 1, &done, 1).unwrap();
        db.append_thread_event("websocket:a", None, 2, &json!({ "event": "turn_end", "outcome": "completed" }), 2).unwrap();
        let ev = db.last_model_request_event("websocket:a").unwrap();
        assert_eq!(ev["request_usage"]["prompt_tokens"], 7);
        drop(db);
        let _ = std::fs::remove_file(path);
    }
}
