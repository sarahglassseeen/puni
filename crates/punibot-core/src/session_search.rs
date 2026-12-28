//! Finding past conversations by what was said in them: an FTS5 index over the
//! messages of the user and the assistant. Triggers keep it up to date, so it
//! does not matter who writes or deletes a message (a fork, an import, an older
//! build of PUNI); what was there before the index is added in small steps after
//! the start, newest first. A database that cannot have the index is read
//! message by message instead.
//!
//! Accents do not count: "hop dong" finds "Hợp đồng". The tokenizer drops them
//! (`remove_diacritics 2`; the default misses letters with two marks, such as
//! ế), and đ, a letter of its own for Unicode, is written and asked for as d.

use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::db::{DbStore, SessionListRow};
use crate::state::AppState;

/// Messages that are ranked, and how many are shown of one chat.
const MAX_ROWS: usize = 400;
const PASSAGES: usize = 2;
const PASSAGE_CHARS: usize = 320;
/// The newest messages with a word are looked at; a word that is in more of
/// them than this says little anyway.
const MAX_MATCHES: usize = 5_000;
const DAY_MS: f64 = 86_400_000.0;

const OBJECTS: [(&str, &str); 6] = [
    ("TRIGGER", "rs_search_add"),
    ("TRIGGER", "rs_search_drop"),
    ("TRIGGER", "rs_search_change"),
    ("TABLE", "rs_search"),
    ("VIEW", "rs_search_text"),
    ("TABLE", "rs_search_state"),
];

/// Which messages are indexed, and their text as it is indexed (`row`: "new.", "old." or nothing).
fn indexed_sql(row: &str) -> (String, String) {
    (format!("{row}role IN ('user', 'assistant') AND {row}content <> ''"), format!("replace(replace({row}content, 'đ', 'd'), 'Đ', 'D')"))
}

fn drop_sql() -> String {
    OBJECTS.iter().map(|(kind, name)| format!("DROP {kind} IF EXISTS {name};")).collect()
}

/// Creates the index when it is missing or not whole. `false`: this database
/// cannot have one.
pub(crate) fn prepare(conn: &Connection) -> bool {
    let names = OBJECTS.map(|(_, n)| format!("'{n}'")).join(", ");
    let have: i64 = conn.query_row(&format!("SELECT COUNT(*) FROM sqlite_master WHERE name IN ({names})"), [], |r| r.get(0)).unwrap_or(0);
    if have == OBJECTS.len() as i64 {
        return true;
    }
    let ((any, text), (new_is, new), (old_is, old)) = (indexed_sql(""), indexed_sql("new."), indexed_sql("old."));
    // Messages from `indexed_from` on are in the index. Taking one out that is
    // not in it would damage it, so every trigger looks there first.
    let add = format!("INSERT INTO rs_search(rowid, text) SELECT new.id, {new} FROM rs_search_state WHERE new.id >= indexed_from AND {new_is};");
    let drop = format!("INSERT INTO rs_search(rs_search, rowid, text) SELECT 'delete', old.id, {old} FROM rs_search_state WHERE old.id >= indexed_from AND {old_is};");
    let made = conn.execute_batch(&format!(
        "BEGIN IMMEDIATE; {}
         CREATE TABLE rs_search_state (indexed_from INTEGER NOT NULL);
         INSERT INTO rs_search_state SELECT COALESCE(MAX(id), 0) + 1 FROM rs_messages;
         CREATE VIEW rs_search_text AS SELECT id, {text} AS text FROM rs_messages WHERE {any};
         CREATE VIRTUAL TABLE rs_search USING fts5(text, content = 'rs_search_text', content_rowid = 'id', tokenize = 'unicode61 remove_diacritics 2');
         CREATE TRIGGER rs_search_add AFTER INSERT ON rs_messages BEGIN {add} END;
         CREATE TRIGGER rs_search_drop AFTER DELETE ON rs_messages BEGIN {drop} END;
         CREATE TRIGGER rs_search_change AFTER UPDATE OF role, content ON rs_messages BEGIN {drop} {add} END;
         COMMIT;",
        drop_sql(),
    ));
    if made.is_err() {
        let _ = conn.execute_batch("ROLLBACK;");
    }
    made.is_ok()
}

/// What is looked for.
#[derive(Default, Clone)]
pub struct Query {
    pub text: String,
    /// Only messages from this time on, and before that one (milliseconds).
    pub after: Option<i64>,
    pub before: Option<i64>,
    /// "user" or "assistant"; empty: both.
    pub role: String,
    /// Key of the chat that is left out: the one that asks.
    pub skip: String,
    /// The only chats that may be looked into. `None`: all.
    pub only: Option<Vec<String>>,
    /// Chats to return.
    pub limit: usize,
}

/// A chat that was found.
#[derive(Debug, Clone, Default)]
pub struct Hit {
    pub key: String,
    pub title: String,
    pub archived: bool,
    /// When the best passage was written; for a hit in the title, the last activity.
    pub at_ms: i64,
    pub in_title: bool,
    /// The best places in its messages (none when only the title fits).
    pub passages: Vec<Passage>,
}

#[derive(Debug, Clone)]
pub struct Passage {
    /// Position in the chat's messages, as `read_session` counts them.
    pub index: usize,
    pub role: String,
    pub at_ms: i64,
    pub text: String,
    /// Byte ranges of the words that were found.
    pub marks: Vec<Range<usize>>,
}

impl Query {
    fn only(&self) -> Option<String> {
        self.only.as_ref().map(|keys| serde_json::json!(keys).to_string())
    }
}

impl Passage {
    /// The text with the found words between asterisks.
    pub fn marked(&self) -> String {
        let mut out = self.text.clone();
        for m in self.marks.iter().rev() {
            out.insert_str(m.end, "**");
            out.insert_str(m.start, "**");
        }
        out
    }
}

#[derive(Debug, Default)]
pub struct Found {
    pub hits: Vec<Hit>,
    /// No message had all the words: these have some of them.
    pub some_words: bool,
    /// Older messages are not all in the index yet.
    pub filling: bool,
}

// --------------------------------------------------------------------- words

fn fold_char(c: char) -> char {
    const LETTERS: [(char, &str); 9] = [
        ('a', "àáảãạăằắẳẵặâầấẩẫậäåā"), ('e', "èéẻẽẹêềếểễệëē"), ('i', "ìíỉĩịïîī"), ('o', "òóỏõọôồốổỗộơờớởỡợöō"), ('u', "ùúủũụưừứửữựüûū"),
        ('y', "ỳýỷỹỵÿ"), ('d', "đ"), ('c', "çčć"), ('n', "ñń"),
    ];
    if c.is_ascii() { c } else { LETTERS.iter().find(|(_, all)| all.contains(c)).map_or(c, |(l, _)| *l) }
}

fn is_mark(c: char) -> bool {
    ('\u{300}'..='\u{36f}').contains(&c)
}

/// Lower case without accents.
pub fn fold(text: &str) -> String {
    text.chars().flat_map(char::to_lowercase).filter(|c| !is_mark(*c)).map(fold_char).collect()
}

/// Byte ranges of the words of a text.
fn words_in(text: &str) -> Vec<Range<usize>> {
    let mut out: Vec<Range<usize>> = Vec::new();
    for (i, c) in text.char_indices() {
        if c.is_alphanumeric() || is_mark(c) {
            match out.last_mut() {
                Some(w) if w.end == i => w.end += c.len_utf8(),
                _ => out.push(i..i + c.len_utf8()),
            }
        }
    }
    out
}

/// The words of a query. Everything else in it (quotes, operators, signs) is
/// dropped, so nothing that is typed can be an error.
fn query_words(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for w in words_in(text) {
        let w = fold(&text[w]);
        if !w.is_empty() && !out.contains(&w) {
            out.push(w);
        }
    }
    out.truncate(16);
    out
}

/// Whether the folded `word` is one of the query's: the last may be unfinished.
fn wanted(word: &str, words: &[String]) -> Option<usize> {
    let last = words.last()?;
    words.iter().position(|w| w == word).or_else(|| (last.chars().count() > 1 && word.starts_with(last.as_str())).then_some(words.len() - 1))
}

fn expression(words: &[String], between: &str) -> String {
    let star = if words.last().is_some_and(|w| w.chars().count() > 1) { "*" } else { "" };
    words.iter().map(|w| format!("\"{w}\"")).collect::<Vec<_>>().join(between) + star
}

/// Places of the query's words in a text, each with the word it is.
fn places(text: &str, words: &[String]) -> Vec<(Range<usize>, usize)> {
    words_in(text).into_iter().filter_map(|r| wanted(&fold(&text[r.clone()]), words).map(|w| (r, w))).collect()
}

fn different<'a>(found: impl Iterator<Item = &'a (Range<usize>, usize)>) -> usize {
    found.map(|(_, w)| w).collect::<HashSet<_>>().len()
}

/// The part of a message where most of the words are close together.
fn passage(content: &str, words: &[String], limit: usize) -> (String, Vec<Range<usize>>) {
    let text = content.split_whitespace().collect::<Vec<_>>().join(" ");
    let found = places(&text, words);
    let near = |i: usize| different(found[i..].iter().take_while(|(r, _)| r.end - found[i].0.start < limit * 2 / 3));
    let best = (0..found.len().min(400)).rev().max_by_key(|i| near(*i)).map_or(0, |i| found[i].0.start);
    let letter = |mut i: usize| {
        i = i.min(text.len());
        while !text.is_char_boundary(i) {
            i -= 1;
        }
        i
    };
    // A little of what comes before, from the beginning of a word.
    let mut from = letter(best.saturating_sub(limit / 4));
    if from > 0 {
        from = text[from..best].find(' ').map_or(best, |i| from + i + 1);
    }
    let to = letter(from + limit);
    let (head, tail) = (if from > 0 { "…" } else { "" }, if to < text.len() { "…" } else { "" });
    let marks = found.into_iter().map(|(r, _)| r).filter(|r| r.start >= from && r.end <= to).map(|r| r.start - from + head.len()..r.end - from + head.len()).collect();
    (format!("{head}{}{tail}", &text[from..to]), marks)
}

/// The passage of one message around the words of `query`.
pub fn excerpt(content: &str, query: &str, limit: usize) -> String {
    passage(content, &query_words(query), limit).0
}

/// How many of the query's words a text has.
pub fn words_had(content: &str, query: &str) -> usize {
    different(places(content, &query_words(query)).iter())
}

// ------------------------------------------------------------------ database

struct Row {
    id: i64,
    key: String,
    at_ms: i64,
    score: f64,
}

/// Conditions on a message `m`, with and without the index.
const ALLOWED: &str = "m.session_key NOT LIKE 'system:%' AND m.session_key <> ?1 AND m.created_at_ms >= ?2 AND m.created_at_ms < ?3 AND (?4 = '' OR m.role = ?4) AND (?5 IS NULL OR m.session_key IN (SELECT value FROM json_each(?5)))";

impl DbStore {
    /// Adds older messages to the index for about `time`. True when none is left.
    pub fn index_older(&self, time: Duration) -> rusqlite::Result<bool> {
        if !self.indexed.get() {
            return Ok(true);
        }
        let began = std::time::Instant::now();
        let tx = self.conn.unchecked_transaction()?;
        let mut from: i64 = tx.query_row("SELECT indexed_from FROM rs_search_state", [], |r| r.get(0))?;
        let mut all = from <= 1;
        if !all {
            let mut older = tx.prepare("SELECT id, text FROM rs_search_text WHERE id < ?1 ORDER BY id DESC LIMIT 2000")?;
            let mut add = tx.prepare("INSERT INTO rs_search(rowid, text) VALUES (?1, ?2)")?;
            let mut rows = older.query(params![from])?;
            all = true;
            while let Some(r) = rows.next()? {
                from = r.get(0)?;
                add.execute(params![from, r.get_ref(1)?.as_str()?])?;
                all = false;
                if began.elapsed() > time {
                    break;
                }
            }
            tx.execute("UPDATE rs_search_state SET indexed_from = ?1", params![if all { 0 } else { from }])?;
        }
        tx.commit()?;
        Ok(all)
    }

    /// Gives up an index that is damaged, when `e` says so: messages have to be
    /// kept, with or without it. It is made again at the next start.
    pub(crate) fn drop_broken_index(&self, e: &rusqlite::Error) -> bool {
        let broken = matches!(e, rusqlite::Error::SqliteFailure(f, m) if f.code == rusqlite::ErrorCode::DatabaseCorrupt || m.as_deref().is_some_and(|m| m.contains("rs_search")));
        broken && self.drop_index()
    }

    pub(crate) fn drop_index(&self) -> bool {
        if !self.indexed.replace(false) {
            return false;
        }
        // One by one: what cannot be dropped must not keep the rest.
        for part in drop_sql().split_inclusive(';') {
            let _ = self.conn.execute_batch(part);
        }
        true
    }

    /// Another connection to the same file, only for reading.
    fn reader(&self) -> Option<DbStore> {
        let path = self.conn.path().filter(|p| !p.is_empty())?;
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).ok()?;
        conn.busy_timeout(Duration::from_secs(2)).ok()?;
        Some(DbStore { conn, indexed: std::cell::Cell::new(self.indexed.get()) })
    }

    fn matching(&self, expr: &str, q: &Query) -> rusqlite::Result<Vec<Row>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT m.id, m.session_key, m.created_at_ms, -f.score
             FROM (SELECT rowid AS id, rank AS score FROM rs_search WHERE rs_search MATCH ?6 ORDER BY rowid DESC LIMIT {MAX_MATCHES}) f JOIN rs_messages m ON m.id = f.id
             WHERE {ALLOWED} ORDER BY f.score LIMIT {MAX_ROWS}"
        ))?;
        let rows = stmt.query_map(params![q.skip, q.after.unwrap_or(0), q.before.unwrap_or(i64::MAX), q.role, q.only(), expr], |r| {
            Ok(Row { id: r.get(0)?, key: r.get(1)?, at_ms: r.get(2)?, score: r.get::<_, f64>(3)?.max(0.01) })
        })?;
        rows.collect()
    }

    /// Messages with all the words, or with some of them.
    fn look_up(&self, words: &[String], all: bool, q: &Query) -> rusqlite::Result<Vec<Row>> {
        let mut rows = self.matching(&expression(words, if all { " AND " } else { " OR " }), q)?;
        if all && words.len() > 1 {
            // Vietnamese words are several syllables: side by side they mean more.
            let together: Vec<i64> = self.matching(&format!("\"{}\"*", words.join(" ")), q)?.into_iter().map(|r| r.id).collect();
            rows.iter_mut().filter(|r| together.contains(&r.id)).for_each(|r| r.score *= 1.5);
        }
        Ok(rows)
    }

    /// The same without the index: reads every message. Also tells whether
    /// all the words were found together.
    fn scan(&self, words: &[String], q: &Query) -> rusqlite::Result<(Vec<Row>, bool)> {
        let mut stmt = self.conn.prepare(&format!("SELECT m.id, m.session_key, m.created_at_ms, m.content FROM rs_messages m WHERE {ALLOWED} AND {} ORDER BY m.id DESC", indexed_sql("m.").0))?;
        let mut found = stmt.query(params![q.skip, q.after.unwrap_or(0), q.before.unwrap_or(i64::MAX), q.role, q.only()])?;
        let (mut rows, mut all) = (Vec::new(), 0);
        while let Some(r) = found.next()? {
            let text = fold(r.get_ref(3)?.as_str().unwrap_or_default());
            let had = words.iter().filter(|w| text.contains(w.as_str())).count();
            if had > 0 {
                rows.push(Row { id: r.get(0)?, key: r.get(1)?, at_ms: r.get(2)?, score: had as f64 });
                all += (had == words.len()) as usize;
            }
            if all >= MAX_ROWS {
                break;
            }
        }
        if all > 0 {
            rows.retain(|r| r.score as usize == words.len());
        }
        Ok((rows, all > 0))
    }

    fn passage_of(&self, row: &Row, words: &[String]) -> rusqlite::Result<Passage> {
        let (role, content): (String, String) = self.conn.query_row("SELECT role, content FROM rs_messages WHERE id = ?1", params![row.id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let index: i64 = self.conn.query_row("SELECT COUNT(*) FROM rs_messages WHERE session_key = ?1 AND id < ?2", params![row.key, row.id], |r| r.get(0))?;
        let (text, marks) = passage(&content, words, PASSAGE_CHARS);
        Ok(Passage { index: index as usize, role, at_ms: row.at_ms, text, marks })
    }

    /// The first thing the user wrote in a chat.
    pub fn first_question(&self, key: &str) -> Option<String> {
        let sql = "SELECT content FROM rs_messages WHERE session_key = ?1 AND role = 'user' AND content <> '' ORDER BY id LIMIT 1";
        self.conn.query_row(sql, params![key], |r| r.get(0)).optional().ok().flatten()
    }

    /// The `@handle` names that are given, with the key of their chat.
    pub fn handles(&self) -> HashMap<String, String> {
        let sql = "SELECT json_extract(metadata, '$.session_handle') AS h, key FROM rs_sessions WHERE json_valid(metadata) AND h IS NOT NULL";
        let Ok(mut stmt) = self.conn.prepare_cached(sql) else { return HashMap::new() };
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)));
        rows.map(|r| r.flatten().collect()).unwrap_or_default()
    }

    fn filling(&self) -> bool {
        self.conn.query_row("SELECT indexed_from > 1 FROM rs_search_state", [], |r| r.get(0)).unwrap_or(false)
    }
}

/// Looks through all chats: titles first, then messages. It has a connection of
/// its own, so nobody waits for it; it can take a while in a large history, so
/// call it off the UI thread and off the async workers.
pub fn find(db: &Mutex<DbStore>, q: &Query) -> Found {
    let own = db.lock().unwrap().reader();
    let Some(own) = own else { return look(&db.lock().unwrap(), q) };
    let had = own.indexed.get();
    let found = look(&own, q);
    if had && !own.indexed.get() {
        db.lock().unwrap().drop_index();
    }
    found
}

fn look(db: &DbStore, q: &Query) -> Found {
    let words = query_words(&q.text);
    let mut out = Found::default();
    let limit = q.limit.max(1);
    let active = |c: &SessionListRow| c.conversation_activity_ms.or_else(|| chrono::DateTime::parse_from_rfc3339(&c.updated_at).ok().map(|d| d.timestamp_millis())).unwrap_or(0);
    let hit = |c: &SessionListRow| Hit { key: c.key.clone(), title: c.title.trim().to_string(), archived: c.archived, at_ms: active(c), ..Default::default() };
    let in_time = |t: i64| q.after.is_none_or(|a| t >= a) && q.before.is_none_or(|b| t < b);
    let mut chats = db.list_sessions(None).unwrap_or_default();
    chats.retain(|c| !c.key.starts_with("system:") && c.key != q.skip && q.only.as_ref().is_none_or(|only| only.contains(&c.key)));

    // Titles; without words, the latest chats.
    if words.is_empty() || q.role.is_empty() {
        let fits = |title: &str| {
            let title = fold(title);
            words.iter().all(|w| title.contains(w.as_str()))
        };
        out.hits = chats.iter().filter(|c| in_time(active(c)) && fits(&c.title)).map(|c| Hit { in_title: !words.is_empty(), ..hit(c) }).collect();
        out.hits.sort_by_key(|h| std::cmp::Reverse(h.at_ms));
        out.hits.truncate(limit);
    }
    if words.is_empty() {
        return out;
    }

    let mut rows = None;
    if db.indexed.get() {
        let found = db.look_up(&words, true, q).and_then(|r| {
            if r.is_empty() && out.hits.is_empty() && words.len() > 1 { Ok((db.look_up(&words, false, q)?, false)) } else { Ok((r, true)) }
        });
        match found {
            Ok(r) => {
                rows = Some(r);
                out.filling = db.filling();
            }
            Err(_) => db.indexed.set(false),
        }
    }
    let (mut rows, all) = rows.or_else(|| db.scan(&words, q).ok()).unwrap_or_default();
    if !all && !out.hits.is_empty() {
        rows.clear();
    }
    out.some_words = !all && !rows.is_empty();

    // One entry per chat, with the messages that fit best.
    let now = chrono::Utc::now().timestamp_millis() as f64;
    let mut groups: HashMap<String, Vec<Row>> = HashMap::new();
    for mut r in rows {
        r.score *= 1.0 + 0.25 * 0.5f64.powf((now - r.at_ms as f64).max(0.0) / DAY_MS / 30.0);
        // Automations say the same thing every day: what was talked about comes first.
        if r.key.contains(":cron-") {
            r.score *= 0.5;
        }
        groups.entry(r.key.clone()).or_default().push(r);
    }
    let mut ranked: Vec<(f64, Vec<Row>)> = groups
        .into_values()
        .map(|mut rows| {
            rows.sort_by(|a, b| b.score.total_cmp(&a.score).then(b.id.cmp(&a.id)));
            (rows[0].score + rows.get(1).map_or(0.0, |r| r.score * 0.25), rows)
        })
        .collect();
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| b.1[0].id.cmp(&a.1[0].id)));
    for (_, rows) in ranked {
        let key = &rows[0].key;
        let passages = || rows.iter().take(PASSAGES).filter_map(|r| db.passage_of(r, &words).ok()).collect();
        if let Some(h) = out.hits.iter_mut().find(|h| h.key == *key) {
            h.passages = passages();
        } else if let Some(c) = chats.iter().find(|c| c.key == *key).filter(|_| out.hits.len() < limit) {
            out.hits.push(Hit { at_ms: rows[0].at_ms, passages: passages(), ..hit(c) });
        }
    }
    out
}

/// Adds what is older than the index, a little at a time, so that the chats
/// stay usable meanwhile.
pub async fn fill_index(state: Arc<AppState>) {
    loop {
        let st = state.clone();
        let step = tokio::task::spawn_blocking(move || {
            let db = st.db.lock().unwrap();
            db.index_older(Duration::from_millis(15)).inspect_err(|e| {
                db.drop_broken_index(e);
            })
        });
        if !matches!(step.await, Ok(Ok(false))) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::StoredMessage;

    fn open(name: &str) -> (Mutex<DbStore>, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!("puni-{name}-{}.sqlite3", uuid::Uuid::new_v4().simple()));
        (Mutex::new(DbStore::open(&path).unwrap()), path)
    }

    fn say(db: &Mutex<DbStore>, key: &str, role: &str, content: &str, at: i64) {
        let db = db.lock().unwrap();
        db.ensure_session(key, None, None).unwrap();
        db.append_message(key, &StoredMessage { role: role.into(), content: content.into(), tool_calls: None, tool_call_id: None, name: None, media: None, created_at_ms: at, unseen: None }).unwrap();
    }

    fn keys(db: &Mutex<DbStore>, text: &str) -> Vec<String> {
        find(db, &Query { text: text.into(), limit: 10, ..Default::default() }).hits.into_iter().map(|h| h.key).collect()
    }

    /// The index holds exactly what the messages say.
    fn check(db: &Mutex<DbStore>) {
        db.lock().unwrap().conn.execute("INSERT INTO rs_search(rs_search, rank) VALUES ('integrity-check', 1)", []).expect("the index and the messages agree");
    }

    #[test]
    fn accents_order_and_operators_do_not_matter() {
        let (db, path) = open("find");
        say(&db, "websocket:a", "user", "Soạn giúp tôi Hợp đồng thuê nhà ở Đà Nẵng", 1_000);
        say(&db, "websocket:a", "tool", "hợp đồng trong kết quả công cụ", 1_001);
        say(&db, "websocket:b", "assistant", "Tie\u{302}\u{301}ng Vie\u{323}\u{302}t vie\u{302}\u{301}t ro\u{31b}\u{300}i", 2_000);
        for q in ["hop dong", "HỢP ĐỒNG", "nhà thuê", "da nang", "dong thu", "\"hợp\" -đồng: (AND) *"] {
            assert_eq!(keys(&db, q), ["websocket:a"], "{q}");
        }
        assert_eq!(keys(&db, "tiếng việt"), ["websocket:b"]);
        // What the tools printed is not searched.
        assert!(keys(&db, "công cụ").is_empty());
        // Nothing that is typed can be an error.
        for q in ["\"", "a AND", "NOT", "-x", "x:y", "*", "(", "^a", "{a b}", "NEAR(a b)", "a\"b", "'; DROP TABLE x;--", "\0", "🙂", "c++ / c#", "a*b*"] {
            find(&db, &Query { text: q.into(), limit: 5, ..Default::default() });
            assert!(db.lock().unwrap().indexed.get(), "{q:?} broke the search");
        }
        // Not one message has both words, so the chats with one of them count.
        let f = find(&db, &Query { text: "hợp đồng xe máy".into(), limit: 5, ..Default::default() });
        assert!(f.some_words && f.hits[0].key == "websocket:a");
        let p = &f.hits[0].passages[0];
        assert_eq!((p.index, p.role.as_str()), (0, "user"));
        assert!(p.marked().contains("**Hợp** **đồng** thuê"), "{}", p.marked());
        drop(db);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn every_way_of_writing_and_deleting_reaches_the_index() {
        let (db, path) = open("sync");
        for i in 0..6 {
            say(&db, "websocket:a", if i % 2 == 0 { "user" } else { "assistant" }, &format!("chuyện số {i} mùa đông"), i * 10);
        }
        {
            let d = db.lock().unwrap();
            d.fork_session("websocket:a", "websocket:b", Some(50), None).unwrap();
            d.truncate_from_time("websocket:b", 30).unwrap();
            d.conn.execute("UPDATE rs_messages SET content = 'đổi thành mùa hè' WHERE session_key = 'websocket:b' AND created_at_ms = 0", []).unwrap();
        }
        check(&db);
        assert_eq!(keys(&db, "mua he"), ["websocket:b"]);
        assert_eq!(keys(&db, "mua dong").len(), 2);
        db.lock().unwrap().delete_session("websocket:a").unwrap();
        check(&db);
        assert_eq!(keys(&db, "mua dong"), ["websocket:b"]);
        db.lock().unwrap().clear_messages_and_events("websocket:b").unwrap();
        check(&db);
        assert!(keys(&db, "mua").is_empty());
        drop(db);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn an_old_database_is_filled_in_steps() {
        let (db, path) = open("old");
        for i in 0..50 {
            say(&db, "websocket:a", "user", &format!("thư cũ số {i}"), i);
        }
        // As an older build left it: no index at all.
        db.lock().unwrap().conn.execute_batch(&drop_sql()).unwrap();
        drop(db);
        // Read only, it cannot have one: the messages are read instead.
        let mut access = std::fs::metadata(&path).unwrap().permissions();
        access.set_readonly(true);
        std::fs::set_permissions(&path, access.clone()).unwrap();
        let db = Mutex::new(DbStore::open(&path).unwrap());
        assert!(!db.lock().unwrap().indexed.get());
        assert_eq!(keys(&db, "thu cu"), ["websocket:a"]);
        drop(db);
        #[allow(clippy::permissions_set_readonly_false)]
        access.set_readonly(false);
        std::fs::set_permissions(&path, access).unwrap();
        let db = Mutex::new(DbStore::open(&path).unwrap());
        assert!(keys(&db, "thu cu").is_empty());
        say(&db, "websocket:b", "user", "thư mới", 100);
        assert_eq!(keys(&db, "thu"), ["websocket:b"]);
        // One step takes at least one message. Messages that are not in the index yet may go.
        assert!(!db.lock().unwrap().index_older(Duration::ZERO).unwrap());
        assert!(find(&db, &Query { text: "thu".into(), limit: 5, ..Default::default() }).filling);
        db.lock().unwrap().conn.execute("DELETE FROM rs_messages WHERE created_at_ms < 10", []).unwrap();
        while !db.lock().unwrap().index_older(Duration::from_millis(5)).unwrap() {}
        check(&db);
        let f = find(&db, &Query { text: "thư cũ".into(), limit: 5, ..Default::default() });
        assert_eq!((f.hits.len(), f.filling), (1, false));
        drop(db);
        // Opened again: nothing is done twice.
        let db = DbStore::open(&path).unwrap();
        assert!(db.index_older(Duration::ZERO).unwrap());
        drop(db);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn a_broken_index_costs_no_message() {
        let (db, path) = open("broken");
        say(&db, "websocket:a", "user", "đặt vé máy bay đi Huế", 1);
        db.lock().unwrap().conn.execute_batch("PRAGMA writable_schema = ON; DELETE FROM rs_search_data; DELETE FROM rs_search_idx; PRAGMA writable_schema = OFF;").unwrap();
        say(&db, "websocket:a", "assistant", "đã tìm được ba chuyến bay", 2);
        say(&db, "websocket:b", "user", "xe đi Huế", 3);
        assert!(!db.lock().unwrap().indexed.get(), "the index was given up");
        assert_eq!(db.lock().unwrap().get_messages("websocket:a").unwrap().len(), 2);
        db.lock().unwrap().truncate_from_time("websocket:a", 2).unwrap();
        // Found without it, with accents or not, and it comes back at the next start.
        assert_eq!(keys(&db, "may bay"), ["websocket:a"]);
        assert_eq!(keys(&db, "hue ve"), ["websocket:a"]);
        drop(db);
        let db = Mutex::new(DbStore::open(&path).unwrap());
        while !db.lock().unwrap().index_older(Duration::from_millis(5)).unwrap() {}
        check(&db);
        assert_eq!(keys(&db, "hue").len(), 2);
        drop(db);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn chats_are_ranked_filtered_and_grouped() {
        let (db, path) = open("rank");
        let now = chrono::Utc::now().timestamp_millis();
        let day = 86_400_000;
        say(&db, "websocket:old", "user", "thực đơn ăn chay cho cả tuần", now - 400 * day);
        say(&db, "websocket:new", "user", "thực đơn ăn chay cho cả tuần", now - day);
        say(&db, "websocket:new", "assistant", "Đây là thực đơn: đậu phụ, nấm, rau", now - day + 1);
        say(&db, "websocket:new", "user", "đơn giản hơn, thực tế hơn", now - day + 2);
        say(&db, "websocket:cron-1", "assistant", "thực đơn ăn chay cho cả tuần", now);
        say(&db, "websocket:me", "user", "thực đơn", now);
        say(&db, "system:heartbeat", "user", "thực đơn", now);
        say(&db, "websocket:t", "user", "chuyện khác", now - 2 * day);
        db.lock().unwrap().rename_session("websocket:t", "Thực đơn tháng 12").unwrap();
        let q = Query { text: "thuc don".into(), skip: "websocket:me".into(), limit: 10, ..Default::default() };
        let hits = find(&db, &q).hits;
        let order: Vec<&str> = hits.iter().map(|h| h.key.as_str()).collect();
        assert_eq!(order, ["websocket:t", "websocket:new", "websocket:old", "websocket:cron-1"]);
        assert!(hits[0].in_title && hits[0].passages.is_empty());
        // Archived, and the words in another order: found by its title all the same.
        db.lock().unwrap().set_archived(&["websocket:t".to_string()], true).unwrap();
        let hits_12 = find(&db, &Query { text: "tháng 12 thực đơn".into(), ..q.clone() }).hits;
        assert!(hits_12.len() == 1 && hits_12[0].in_title && hits_12[0].archived && hits_12[0].passages.is_empty());
        assert_eq!(hits[1].passages.len(), 2);
        assert!(hits[1].passages.iter().all(|p| p.index != 2), "the two words apart are the weaker passage");
        let only = find(&db, &Query { role: "assistant".into(), after: Some(now - 3 * day), before: Some(now - day / 2), ..q.clone() }).hits;
        assert_eq!(only.iter().map(|h| h.key.as_str()).collect::<Vec<_>>(), ["websocket:new"]);
        // Without words: the latest chats.
        let latest = find(&db, &Query { text: " ?! ".into(), limit: 2, ..q }).hits;
        assert_eq!(latest.len(), 2);
        assert_eq!(db.lock().unwrap().first_question("websocket:new").as_deref(), Some("thực đơn ăn chay cho cả tuần"));
        drop(db);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn passages_are_cut_at_letters_and_show_the_dense_part() {
        let words = query_words("đường dây");
        let text = format!("đường {} Đường dây nóng là 1900 {}", "ậ".repeat(900), "ữ ".repeat(900));
        let (p, marks) = passage(&text, &words, 200);
        assert!(p.contains("Đường dây nóng") && p.starts_with('…') && p.ends_with('…'), "{p}");
        assert_eq!(marks.iter().map(|m| &p[m.clone()]).collect::<Vec<_>>(), ["Đường", "dây"]);
        assert_eq!(excerpt("ngắn", "x", 200), "ngắn");
        assert_eq!(words_had("Gọi đường dây này", "duong day nong"), 2);
    }
}
