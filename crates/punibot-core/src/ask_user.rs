//! `ask_user`: the agent puts a decision to the user, with options to pick
//! from, and waits for the answer. One call holds one to four questions. The
//! user can always answer in their own words, also by typing into the message
//! box as usual ([`answer_text`]): what they had picked on the card by then
//! ([`note_picks`]) counts as well.
//!
//! The question is a `question_request` event; the front end draws it from
//! [`pending`] and answers with [`answer`]. How it ended is a
//! `question_resolved` event that stays in the chat's history, so question and
//! answer are still there when the chat is opened again.
//!
//! The shape (header, options with a description, the recommended one first)
//! is the one coding agents have in common, so models already know it.

use serde::Serialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::{oneshot, watch};

use crate::events::{chat_id_from_key, local_session_key, LOCAL_SESSION_PREFIX};
use crate::state::AppState;

/// How long a question stands before the work goes on without the user.
pub(crate) const PATIENCE: Duration = Duration::from_secs(60 * 60);

const MAX_QUESTIONS: usize = 4;
const MAX_OPTIONS: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Choice {
    pub label: String,
    /// What picking it means.
    pub description: String,
    /// The agent would take this one.
    pub recommended: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Question {
    /// One or two words: what it is about. May be empty.
    pub header: String,
    pub question: String,
    pub options: Vec<Choice>,
    /// Several options may be picked.
    pub multi_select: bool,
}

/// A call that waits for the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asked {
    pub id: String,
    pub questions: Vec<Question>,
    /// What is filled in so far, and the question on show ([`note_picks`]).
    picks: Vec<Picked>,
    at: usize,
}

/// The answer to one question; nothing in it means that it was skipped.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Picked {
    /// Positions in [`Question::options`].
    pub options: Vec<usize>,
    /// What the user wrote, alone or next to a picked option.
    pub own_words: String,
}

impl Picked {
    pub fn is_empty(&self) -> bool {
        self.options.is_empty() && self.own_words.trim().is_empty()
    }
}

enum Reply {
    /// One per question. All empty: the user closed the question.
    Picked(Vec<Picked>),
    /// Typed into the message box while several questions were still open, and
    /// what had been picked by then.
    Words(String, Vec<Picked>),
}

static OPEN: Waiting<Asked, Reply> = Waiting::new();

pub fn tool_definition() -> Value {
    json!({ "type": "function", "function": {
        "name": "ask_user",
        "description": "Let the user decide something, with options to pick from; the work waits for the answer. Use it when the decision is the user's and changes what you do: what they want, a trade-off only they can weigh, something costly or hard to undo. Do not use it for what you can find out (read, search, try it), for small choices with an obvious default (take it and say so), or to ask whether to go on. Look first, then ask everything you need in one call. Put the option you recommend first and end its label with \"(Recommended)\". The user can always write their own answer, so add no \"Other\" option. Write in the user's language.",
        "parameters": {
            "type": "object",
            "properties": {
                "questions": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": MAX_QUESTIONS,
                    "items": {
                        "type": "object",
                        "properties": {
                            "header": { "type": "string", "description": "What it is about, at most 12 characters: 'Database'." },
                            "question": { "type": "string", "description": "The whole question, clear without the conversation." },
                            "options": {
                                "type": "array",
                                "minItems": 2,
                                "maxItems": MAX_OPTIONS,
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "label": { "type": "string", "description": "1 to 5 words." },
                                        "description": { "type": "string", "description": "What it means for the user: the gain and the price." }
                                    },
                                    "required": ["label", "description"]
                                }
                            },
                            "multi_select": { "type": "boolean", "description": "Several options may be picked together (default false)." }
                        },
                        "required": ["header", "question", "options"]
                    }
                }
            },
            "required": ["questions"]
        }
    }})
}

/// Whether the tool makes sense in a turn: somebody sits in front of this chat
/// and sees the options. Not in channel chats and background work, not on the
/// island (it shows text only), and not when the user spoke: then the agent
/// asks aloud, in its answer.
pub fn offered(session_key: &str, from_user: bool, spoken: bool) -> bool {
    from_user && !spoken && session_key.starts_with(LOCAL_SESSION_PREFIX) && chat_id_from_key(session_key) != crate::island::chat_id()
}

// ---------------------------------------------------------------- arguments

fn clip(s: &str, max: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= max {
        return s.to_string();
    }
    format!("{}…", s.chars().take(max - 1).collect::<String>().trim_end())
}

fn text_of(v: &Value, keys: &[&str]) -> String {
    keys.iter().find_map(|k| v.get(*k).and_then(Value::as_str)).unwrap_or("").trim().to_string()
}

/// "SQLite (Recommended)" → ("SQLite", true).
fn take_recommended(label: &str) -> (String, bool) {
    const MARKS: &[&str] = &["recommended", "khuyên dùng", "khuyến nghị", "đề xuất", "nên chọn", "nên dùng"];
    let t = label.trim();
    let cut = t.strip_suffix([')', ']']).and_then(|r| r.rfind(['(', '[']).map(|i| (r[..i].trim_end(), r[i + 1..].trim())));
    match cut {
        Some((rest, mark)) if !rest.is_empty() && MARKS.contains(&mark.to_lowercase().as_str()) => (rest.to_string(), true),
        _ => (t.to_string(), false),
    }
}

/// The user interface has a line for an answer of one's own already.
fn is_other(label: &str) -> bool {
    let l = label.trim().trim_end_matches(['.', '…', ':']).trim_end().to_lowercase();
    matches!(l.as_str(), "other" | "others" | "something else" | "khác" | "ý khác" | "lựa chọn khác" | "cái khác")
}

fn parse_choice(v: &Value) -> Option<Choice> {
    let (raw, description) = match v {
        Value::String(s) => (s.clone(), String::new()),
        _ => (text_of(v, &["label", "title", "name", "value"]), clip(&text_of(v, &["description", "detail"]), 400)),
    };
    let (label, marked) = take_recommended(&raw);
    (!label.is_empty()).then(|| Choice { label: clip(&label, 160), description, recommended: marked || v.get("recommended").and_then(Value::as_bool) == Some(true) })
}

/// A list argument, also when the model sent it as text or left out the brackets.
fn list_of(v: Option<&Value>) -> Vec<Value> {
    match v {
        Some(Value::Array(a)) => a.clone(),
        Some(v @ Value::Object(_)) => vec![v.clone()],
        Some(Value::String(s)) => serde_json::from_str(s).unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// Reads and checks the tool's arguments. The error says what to send instead.
pub fn parse(args: &Value) -> Result<Vec<Question>, String> {
    let mut list = list_of(args.get("questions"));
    if list.is_empty() && args.get("question").is_some() {
        list.push(args.clone());
    }
    if list.is_empty() {
        return Err("ask_user needs 'questions': a list of 1 to 4 objects with header, question and options (2 to 4, each with label and description).".into());
    }
    if list.len() > MAX_QUESTIONS {
        return Err(format!("{} questions at once are too many: send the {MAX_QUESTIONS} that matter most and decide the rest yourself.", list.len()));
    }
    let mut out = Vec::new();
    for (i, q) in list.iter().enumerate() {
        let n = i + 1;
        let question = clip(&text_of(q, &["question", "text", "prompt"]), 1_000);
        if question.is_empty() {
            return Err(format!("question {n} has no text: put it in 'question'."));
        }
        let given = list_of(q.get("options").or_else(|| q.get("choices")));
        let mut options: Vec<Choice> = Vec::new();
        for (j, o) in given.iter().enumerate() {
            let Some(c) = parse_choice(o) else {
                return Err(format!("option {} of question {n} has no 'label'.", j + 1));
            };
            if !is_other(&c.label) && !options.iter().any(|x| x.label.eq_ignore_ascii_case(&c.label)) {
                options.push(c);
            }
        }
        if options.len() < 2 {
            return Err(format!("question {n} needs 2 to {MAX_OPTIONS} different options besides the user's own answer, and has {}. Ask an open question in your normal answer instead of with ask_user.", options.len()));
        }
        if options.len() > MAX_OPTIONS {
            return Err(format!("question {n} has {} options, at most {MAX_OPTIONS} fit: merge or drop some, the user can still write another answer.", options.len()));
        }
        let multi_select = ["multi_select", "multiSelect", "multiple", "allow_multiple"].iter().find_map(|k| q.get(*k).and_then(Value::as_bool)).unwrap_or(false);
        out.push(Question { header: clip(&text_of(q, &["header", "title"]), 24), question, options, multi_select });
    }
    Ok(out)
}

// ------------------------------------------------------------------- answers

/// Questions waiting in a chat, oldest first.
pub fn pending(chat_id: &str) -> Vec<Asked> {
    OPEN.of(chat_id)
}

/// Answers a question, one [`Picked`] for each of its parts (missing ones count
/// as skipped). Nothing picked at all closes it without an answer. False when
/// the question is gone.
pub fn answer(id: &str, answers: Vec<Picked>) -> bool {
    OPEN.answer(id, Reply::Picked(answers))
}

/// What the user filled in so far, and which question (`at`) they look at:
/// [`answer_text`] takes it along. The front end says so before it passes a
/// typed message on.
pub fn note_picks(id: &str, at: usize, picks: Vec<Picked>) {
    OPEN.change(id, |a| (a.at, a.picks) = (at, picks));
}

/// A message typed while a question waits in the chat is its answer, next to
/// what was picked already ([`note_picks`]): the name or the number of an option
/// picks it, anything else is an answer in the user's own words. False when
/// nothing waits (then it is an ordinary message).
pub fn answer_text(chat_id: &str, text: &str) -> bool {
    let text = text.trim();
    if text.is_empty() {
        return false;
    }
    let Some(Asked { id, questions, mut picks, at }) = pending(chat_id).into_iter().next() else { return false };
    picks.resize(questions.len(), Picked::default());
    let at = at.min(questions.len() - 1);
    // With more questions to come the text may be about all of them.
    let reply = if picks[at + 1..].iter().any(Picked::is_empty) {
        Reply::Words(text.to_string(), picks)
    } else {
        add_typed(&questions[at], &mut picks[at], text);
        Reply::Picked(picks)
    };
    OPEN.answer(&id, reply)
}

/// Adds a typed text to what is picked for a question. An option it names takes
/// the place of the marked one (or joins it where several may be picked);
/// anything else is a remark next to it.
pub fn add_typed(q: &Question, p: &mut Picked, text: &str) {
    match named(q, text) {
        Some(options) => {
            if !q.multi_select {
                p.options.clear();
            }
            p.options.extend(options);
            p.options.sort_unstable();
            p.options.dedup();
        }
        None if p.own_words.trim().is_empty() => p.own_words = text.trim().to_string(),
        None => p.own_words = format!("{}\n{}", p.own_words.trim(), text.trim()),
    }
}

/// The options a typed text stands for: the name of one, or its number ("2", or
/// "1, 3" where several may be picked). `None` when it is an answer of its own.
pub fn named(q: &Question, text: &str) -> Option<Vec<usize>> {
    let bare = text.trim().trim_end_matches(['.', '!']).trim_end().to_lowercase();
    if let Some(i) = q.options.iter().position(|o| o.label.to_lowercase() == bare) {
        return Some(vec![i]);
    }
    // Among amounts ("2 cột", "4 cột") a number is an amount too, not a position.
    let digit = |s: &str| s.starts_with(|c: char| c.is_ascii_digit());
    let amounts = q.options.iter().any(|o| digit(&o.label));
    let place = |part: &str| {
        if !amounts {
            return part.parse::<usize>().ok().filter(|n| (1..=q.options.len()).contains(n)).map(|n| n - 1);
        }
        let first = |o: &Choice| o.label.split_whitespace().next().unwrap_or("").trim_end_matches(['.', ')', ':']).to_lowercase();
        let mut hits = q.options.iter().enumerate().filter(|(_, o)| digit(part) && first(o) == part).map(|(i, _)| i);
        hits.next().filter(|_| hits.next().is_none())
    };
    let mut options = bare.split([',', ';', '+', '&', ' ']).filter(|p| !p.is_empty()).map(place).collect::<Option<Vec<usize>>>()?;
    options.sort_unstable();
    options.dedup();
    (options.len() == 1 || options.len() > 1 && q.multi_select).then_some(options)
}

/// The labels picked for a question (positions that do not exist are dropped).
fn labels<'a>(q: &'a Question, p: &Picked) -> Vec<&'a str> {
    p.options.iter().filter_map(|i| q.options.get(*i)).map(|o| o.label.as_str()).collect()
}

const CLOSED: &str = "The user closed the question without answering: go on with the most sensible choice and say which.";

/// What the model reads.
fn told(questions: &[Question], reply: &Reply) -> String {
    let (picked, words) = match reply {
        Reply::Words(w, p) => (p, w.as_str()),
        Reply::Picked(p) => (p, ""),
    };
    if picked.iter().all(Picked::is_empty) {
        return if words.is_empty() { CLOSED.to_string() } else { format!("The user answered in their own words, for all of it: \"{words}\"") };
    }
    let mut out = String::from("The user answered:");
    for (i, q) in questions.iter().enumerate() {
        let p = picked.get(i).cloned().unwrap_or_default();
        let (names, own) = (labels(q, &p).join("; "), p.own_words.trim());
        let a = match (names.is_empty(), own.is_empty()) {
            (true, true) if !words.is_empty() => "(nothing picked: see below)".to_string(),
            (true, true) => "(skipped: take the most sensible choice and say which)".to_string(),
            (true, false) => format!("in their own words: \"{own}\""),
            (false, true) => names,
            (false, false) => format!("{names}, and they wrote: \"{own}\""),
        };
        out.push_str(&format!("\n{}. {}\n   {a}", i + 1, q.question));
    }
    if !words.is_empty() {
        out.push_str(&format!("\nFor the rest they wrote: \"{words}\""));
    }
    out
}

fn resolved_event(asked: &Asked, outcome: &str, reply: Option<&Reply>) -> Value {
    let none = Vec::new();
    let (picked, words) = match reply {
        Some(Reply::Picked(p)) => (p, ""),
        Some(Reply::Words(w, p)) => (p, w.as_str()),
        None => (&none, ""),
    };
    let answers: Vec<Value> = asked
        .questions
        .iter()
        .enumerate()
        .map(|(i, q)| {
            let p = picked.get(i).cloned().unwrap_or_default();
            json!({ "header": q.header, "question": q.question, "picked": labels(q, &p), "own_words": p.own_words.trim() })
        })
        .collect();
    json!({ "event": "question_resolved", "turn_phase": "activity", "id": asked.id, "outcome": outcome, "answers": answers, "words": words })
}

/// Runs the tool: shows the questions and waits until they are answered or
/// closed, the turn is stopped, or an hour passed. `Err` is a message for the
/// model about wrong arguments, or that the turn was stopped.
pub async fn run(state: &AppState, chat_id: &str, args: &Value, mut cancel: watch::Receiver<bool>) -> Result<String, String> {
    let asked = Asked { id: new_id(), questions: parse(args)?, picks: Vec::new(), at: 0 };
    let request = json!({ "event": "question_request", "turn_phase": "activity", "chat_id": chat_id, "id": asked.id, "questions": asked.questions });
    let end = OPEN.wait(&asked.id, chat_id, asked.clone(), state.send_to_chat(chat_id, &request), PATIENCE, &mut cancel).await;
    let (outcome, reply, result) = match end {
        End::Answered(r) => {
            let text = told(&asked.questions, &r);
            (if text == CLOSED { "dismissed" } else { "answered" }, Some(r), Ok(text))
        }
        End::TimedOut => ("timeout", None, Ok("Nobody answered within an hour; the user is probably away. Go on with the most sensible choice that can be undone and say which you took. Leave what cannot be undone, and list it at the end.".into())),
        End::Stopped => ("stopped", None, Err("The user stopped the turn while the question stood.".into())),
    };
    record(state, chat_id, resolved_event(&asked, outcome, reply.as_ref())).await;
    result
}

// ------------------------------------------------------ waiting for the user

/// Ids that sort by the time they were made.
pub(crate) fn new_id() -> String {
    format!("{:016x}{}", chrono::Utc::now().timestamp_micros(), &uuid::Uuid::new_v4().simple().to_string()[..8])
}

/// Publishes an event of a local chat and keeps it in the chat's history.
pub(crate) async fn record(state: &AppState, chat_id: &str, mut event: Value) {
    let now = chrono::Utc::now().timestamp_millis();
    event["chat_id"] = json!(chat_id);
    event["created_at_ms"] = json!(now);
    let temporary = match state.temporary_chats.write().await.get_mut(chat_id) {
        Some(tc) => {
            tc.thread_events.push(event.clone());
            true
        }
        None => false,
    };
    if !temporary {
        let _ = state.db.lock().unwrap().append_thread_event(&local_session_key(chat_id), None, 0, &event, now);
    }
    state.send_to_chat(chat_id, &event).await;
}

/// Tool calls that wait for the user (questions here, plans in
/// [`crate::plan_mode`]): the call holds one end, the front end answers
/// through the other.
pub(crate) struct Waiting<V, A> {
    open: Mutex<BTreeMap<String, Entry<V, A>>>,
}

struct Entry<V, A> {
    chat_id: String,
    view: V,
    tx: oneshot::Sender<A>,
}

pub(crate) enum End<A> {
    Answered(A),
    TimedOut,
    Stopped,
}

/// Takes the entry away however the wait ends, also when the whole call is
/// dropped: a question nobody listens to must not stay on screen.
struct Gone<'a, V, A>(&'a Waiting<V, A>, &'a str);

impl<V, A> Drop for Gone<'_, V, A> {
    fn drop(&mut self) {
        self.0.lock().remove(self.1);
    }
}

impl<V, A> Waiting<V, A> {
    pub const fn new() -> Self {
        Self { open: Mutex::new(BTreeMap::new()) }
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<String, Entry<V, A>>> {
        self.open.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn answer(&self, id: &str, a: A) -> bool {
        let entry = self.lock().remove(id);
        entry.is_some_and(|e| e.tx.send(a).is_ok())
    }

    /// Changes what is shown of one, if it still waits.
    fn change(&self, id: &str, f: impl FnOnce(&mut V)) {
        if let Some(e) = self.lock().get_mut(id) {
            f(&mut e.view);
        }
    }

    /// Puts `view` up for the chat, announces it and waits for the answer.
    pub async fn wait(&self, id: &str, chat_id: &str, view: V, announce: impl Future<Output = ()>, limit: Duration, cancel: &mut watch::Receiver<bool>) -> End<A> {
        let (tx, rx) = oneshot::channel();
        self.lock().insert(id.to_string(), Entry { chat_id: chat_id.to_string(), view, tx });
        let _gone = Gone(self, id);
        announce.await;
        let stopped = async {
            while !*cancel.borrow() {
                if cancel.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            }
        };
        let _waiting = crate::agent::waiting(chat_id);
        let end = tokio::select! {
            biased;
            a = rx => a.map(End::Answered).unwrap_or(End::Stopped),
            _ = stopped => End::Stopped,
            _ = tokio::time::sleep(limit) => End::TimedOut,
        };
        end
    }
}

impl<V: Clone, A> Waiting<V, A> {
    /// What waits in a chat, oldest first.
    pub fn of(&self, chat_id: &str) -> Vec<V> {
        self.lock().values().filter(|e| e.chat_id == chat_id).map(|e| e.view.clone()).collect()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::config::Config;
    use crate::db::DbStore;
    use std::sync::Arc;

    /// A state on a database of its own, and a chat whose row exists.
    pub(crate) fn state_with_chat() -> (Arc<AppState>, String, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("punibot-ask-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        let mut cfg = Config::default();
        cfg.agents.defaults.workspace = root.join("workspace").to_string_lossy().to_string();
        let db = DbStore::open(&root.join("s.sqlite3")).unwrap();
        let chat = uuid::Uuid::new_v4().to_string();
        db.ensure_session(&local_session_key(&chat), None, None).unwrap();
        (AppState::new(cfg, db), chat, root)
    }

    pub(crate) fn never() -> (watch::Sender<bool>, watch::Receiver<bool>) {
        watch::channel(false)
    }

    async fn until_open(chat: &str) -> Asked {
        loop {
            if let Some(a) = pending(chat).into_iter().next() {
                return a;
            }
            tokio::task::yield_now().await;
        }
    }

    fn one(options: Value) -> Value {
        json!({ "questions": [{ "header": "Database", "question": "Which database?", "options": options }] })
    }

    fn two_options() -> Value {
        json!([{ "label": "SQLite (Recommended)", "description": "One file" }, { "label": "PostgreSQL", "description": "A server" }])
    }

    #[test]
    fn arguments_are_read_kindly() {
        let q = parse(&one(two_options())).unwrap();
        assert_eq!((q[0].options[0].label.as_str(), q[0].options[0].recommended, q[0].options[1].recommended), ("SQLite", true, false));
        assert!(!q[0].multi_select);
        // Plain strings, other spellings, a lone question, the list as text.
        let q = parse(&json!({ "question": "Ngôn ngữ nào?", "options": ["Tiếng Việt (Khuyên dùng)", "English", "Khác…"], "multiSelect": true })).unwrap();
        assert_eq!(q[0].options.iter().map(|o| o.label.as_str()).collect::<Vec<_>>(), ["Tiếng Việt", "English"], "the line for other answers is ours");
        assert!(q[0].multi_select && q[0].options[0].recommended && q[0].header.is_empty());
        let as_text = json!({ "questions": one(two_options())["questions"].to_string() });
        assert_eq!(parse(&as_text).unwrap().len(), 1);
        // A bracket that is part of the name stays.
        assert_eq!(take_recommended("Rust (stable)"), ("Rust (stable)".into(), false));
        assert_eq!(take_recommended("(Recommended)"), ("(Recommended)".into(), false));
        // Cut between characters, not inside one.
        let long = "Cơ sở dữ liệu của ứng dụng ghi chú";
        let q = parse(&json!({ "questions": [{ "header": long, "question": "x?", "options": ["a", "b"] }] })).unwrap();
        assert!(q[0].header.chars().count() <= 24 && q[0].header.ends_with('…'), "{}", q[0].header);
    }

    #[test]
    fn wrong_arguments_say_what_to_send() {
        let err = |v: Value| parse(&v).unwrap_err();
        assert!(err(json!({})).contains("1 to 4 objects"));
        assert!(err(json!({ "questions": [] })).contains("1 to 4 objects"));
        assert!(err(json!({ "questions": "what now" })).contains("1 to 4 objects"));
        let q = one(two_options())["questions"][0].clone();
        assert!(err(json!({ "questions": [q, q, q, q, q] })).contains("the 4 that matter most"));
        assert!(err(json!({ "questions": [{ "header": "x", "options": ["a", "b"] }] })).contains("question 1 has no text"));
        assert!(err(one(json!([{ "label": "Only one" }]))).contains("needs 2 to 4"));
        assert!(err(one(json!(["A", "a"]))).contains("needs 2 to 4"), "the same option twice is one option");
        assert!(err(one(json!(["A", "Other"]))).contains("has 1"));
        assert!(err(one(json!(["A", { "description": "no label" }]))).contains("option 2 of question 1"));
        assert!(err(one(json!(["1", "2", "3", "4", "5"]))).contains("at most 4"));
    }

    fn choose(multi: bool, labels: &[&str]) -> Question {
        Question { header: String::new(), question: "?".into(), options: labels.iter().map(|l| Choice { label: l.to_string(), description: String::new(), recommended: false }).collect(), multi_select: multi }
    }

    #[test]
    fn typed_answers_pick_an_option_or_stand_as_written() {
        let single = choose(false, &["SQLite", "Đám mây"]);
        assert_eq!(named(&single, "đám mây."), Some(vec![1]));
        assert_eq!(named(&single, "1"), Some(vec![0]));
        for own in ["1 2", "3", "0", "SQLite nhưng mã hoá", "1.5", "...", ""] {
            assert_eq!(named(&single, own), None, "{own}");
        }
        let multi = choose(true, &["CSV", "PDF", "JSON"]);
        assert_eq!(named(&multi, "3, 1, 3"), Some(vec![0, 2]));
        assert_eq!(named(&multi, "1, 4"), None, "one of them is not there");
    }

    #[test]
    fn a_number_among_numbers_is_not_a_position() {
        let pick = |labels: &[&str], text: &str| named(&choose(false, labels), text);
        // A label that is a number means itself.
        assert_eq!(pick(&["8", "2", "4"], "2"), Some(vec![1]));
        assert_eq!(pick(&["2", "3", "4"], "1"), None);
        assert_eq!(pick(&["5", "10", "20"], "3"), None);
        assert_eq!(pick(&["2 cột", "3 cột", "4 cột"], "2"), Some(vec![0]));
        assert_eq!(pick(&["2 cột", "3 cột", "4 cột"], "1"), None);
        // Two fit: the user's words say more than a guess.
        assert_eq!(pick(&["2 cột", "2 hàng"], "2"), None);
        // One amount among names is enough, and a word is no number.
        assert_eq!(pick(&["Không chia", "2 cột"], "1"), None);
        assert_eq!(pick(&["Không chia", "2 cột"], "không"), None);
        // Options the model numbered itself.
        assert_eq!(pick(&["1. SQLite", "2) PostgreSQL"], "2"), Some(vec![1]));
        assert_eq!(named(&choose(true, &["2 cột", "3 cột", "4 cột"]), "2, 4"), Some(vec![0, 2]));
    }

    #[test]
    fn typed_text_joins_what_is_marked() {
        let marked = |q: &Question, options: &[usize], own: &str, text: &str| {
            let mut p = Picked { options: options.to_vec(), own_words: own.into() };
            add_typed(q, &mut p, text);
            p
        };
        let (single, multi) = (choose(false, &["SQLite", "PostgreSQL"]), choose(true, &["CSV", "PDF", "JSON"]));
        assert_eq!(marked(&single, &[0], "", " nhớ mã hoá "), Picked { options: vec![0], own_words: "nhớ mã hoá".into() });
        assert_eq!(marked(&single, &[0], "bản mới", "2"), Picked { options: vec![1], own_words: "bản mới".into() });
        assert_eq!(marked(&single, &[], "bản mới", "và nhanh").own_words, "bản mới\nvà nhanh");
        assert_eq!(marked(&multi, &[2], "", "csv").options, [0, 2]);
    }

    #[test]
    fn the_model_reads_every_question_with_its_answer() {
        let qs = parse(&json!({ "questions": [
            { "header": "DB", "question": "Which database?", "options": ["SQLite", "PostgreSQL"] },
            { "header": "Export", "question": "Which exports?", "options": ["CSV", "JSON"], "multi_select": true },
            { "header": "Where", "question": "Where does it run?", "options": ["Here", "Cloud"] },
        ] }))
        .unwrap();
        let text = told(&qs, &Reply::Picked(vec![Picked { options: vec![0], own_words: String::new() }, Picked { options: vec![0, 1], own_words: " PDF nữa ".into() }]));
        assert_eq!(text, "The user answered:\n1. Which database?\n   SQLite\n2. Which exports?\n   CSV; JSON, and they wrote: \"PDF nữa\"\n3. Where does it run?\n   (skipped: take the most sensible choice and say which)");
        assert_eq!(told(&qs, &Reply::Picked(vec![])), CLOSED);
        assert_eq!(told(&qs, &Reply::Picked(vec![Picked::default(); 3])), CLOSED);
        for none in [vec![], vec![Picked::default(); 3]] {
            assert_eq!(told(&qs, &Reply::Words("tuỳ bạn".into(), none)), "The user answered in their own words, for all of it: \"tuỳ bạn\"");
        }
        let some = Reply::Words("tuỳ bạn".into(), vec![Picked { options: vec![1], own_words: String::new() }, Picked::default(), Picked::default()]);
        assert_eq!(told(&qs, &some), "The user answered:\n1. Which database?\n   PostgreSQL\n2. Which exports?\n   (nothing picked: see below)\n3. Where does it run?\n   (nothing picked: see below)\nFor the rest they wrote: \"tuỳ bạn\"");
        // A position that does not exist is no panic.
        assert!(told(&qs, &Reply::Picked(vec![Picked { options: vec![9], own_words: String::new() }])).contains("skipped"));
    }

    #[tokio::test]
    async fn asks_waits_and_keeps_the_answer() {
        let (state, chat, root) = state_with_chat();
        let mut bus = state.subscribe();
        let (_tx, cancel) = never();
        let (st, c) = (state.clone(), chat.clone());
        let call = tokio::spawn(async move { run(&st, &c, &one(two_options()), cancel).await });
        let asked = until_open(&chat).await;
        assert_eq!(bus.recv().await.unwrap().payload["event"], "question_request");
        assert!(pending("another chat").is_empty());
        assert!(answer(&asked.id, vec![Picked { options: vec![1], own_words: "bản 16".into() }]));
        let out = call.await.unwrap().unwrap();
        assert!(out.contains("PostgreSQL, and they wrote: \"bản 16\""), "{out}");
        assert!(pending(&chat).is_empty() && !answer(&asked.id, vec![]), "answered once");
        let ev = bus.recv().await.unwrap().payload;
        assert_eq!((ev["event"].as_str(), ev["outcome"].as_str(), &ev["answers"][0]["picked"]), (Some("question_resolved"), Some("answered"), &json!(["PostgreSQL"])));
        // Still there when the chat is opened again.
        let stored = crate::sessions::thread_events(&state, &local_session_key(&chat), 10).await;
        assert_eq!((stored.len(), &stored[0]["id"]), (1, &json!(asked.id)));
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn a_typed_message_answers_the_oldest_question() {
        let (state, chat, root) = state_with_chat();
        assert!(!answer_text(&chat, "xin chào"), "nothing waits: an ordinary message");
        let ask = |args: Value| {
            let (st, c) = (state.clone(), chat.clone());
            tokio::spawn(async move {
                let (_tx, cancel) = never();
                run(&st, &c, &args, cancel).await
            })
        };
        let first = ask(one(two_options()));
        until_open(&chat).await;
        let second = ask(json!({ "questions": [one(two_options())["questions"][0], { "header": "b", "question": "Which colour?", "options": ["Red", "Blue"] }] }));
        while pending(&chat).len() < 2 {
            tokio::task::yield_now().await;
        }
        assert!(!answer_text(&chat, "  "));
        assert!(answer_text(&chat, "2"));
        assert!(first.await.unwrap().unwrap().contains("PostgreSQL"));
        assert!(answer_text(&chat, "1 và màu xanh"));
        assert_eq!(second.await.unwrap().unwrap(), "The user answered in their own words, for all of it: \"1 và màu xanh\"");
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn a_typed_message_keeps_what_was_picked_on_the_card() {
        let (state, chat, root) = state_with_chat();
        let three = json!({ "questions": [
            { "header": "DB", "question": "Which database?", "options": ["SQLite", "PostgreSQL"] },
            { "header": "Export", "question": "Which export?", "options": ["CSV", "PDF"] },
            { "header": "Where", "question": "Where does it run?", "options": ["Here", "Cloud"] },
        ] });
        let pick = |i: usize| Picked { options: vec![i], own_words: String::new() };
        // The questions, what the card holds, the question it shows, what is typed → what the model reads, and the event.
        let round = |args: Value, picks: Vec<Picked>, at: usize, text: &'static str| {
            let (state, chat) = (state.clone(), chat.clone());
            async move {
                let (st, c) = (state.clone(), chat.clone());
                let call = tokio::spawn(async move {
                    let (_tx, cancel) = never();
                    run(&st, &c, &args, cancel).await
                });
                let asked = until_open(&chat).await;
                note_picks(&asked.id, at, picks);
                assert!(answer_text(&chat, text));
                let out = call.await.unwrap().unwrap();
                let event = crate::sessions::thread_events(&state, &local_session_key(&chat), 50).await.pop().unwrap();
                (out, event)
            }
        };
        // The last answer is typed, the first two were picked.
        let (out, ev) = round(three.clone(), vec![pick(0), pick(1), Picked::default()], 2, "máy chủ ở nhà").await;
        assert_eq!(out, "The user answered:\n1. Which database?\n   SQLite\n2. Which export?\n   PDF\n3. Where does it run?\n   in their own words: \"máy chủ ở nhà\"");
        assert_eq!((&ev["answers"][0]["picked"], &ev["answers"][2]["own_words"], &ev["words"]), (&json!(["SQLite"]), &json!("máy chủ ở nhà"), &json!("")));
        let (out, _) = round(three.clone(), vec![pick(0), pick(1), Picked::default()], 2, "2").await;
        assert!(out.ends_with("Where does it run?\n   Cloud"), "{out}");
        // Another question is still open: the text is for the rest, the pick stays.
        let (out, ev) = round(three.clone(), vec![pick(1), Picked::default()], 1, "còn lại tuỳ bạn").await;
        assert!(out.contains("PostgreSQL") && out.ends_with("For the rest they wrote: \"còn lại tuỳ bạn\""), "{out}");
        assert_eq!((&ev["answers"][0]["picked"], &ev["words"]), (&json!(["PostgreSQL"]), &json!("còn lại tuỳ bạn")));
        // One question, with an option marked: the text is a remark on it.
        let (out, _) = round(one(two_options()), vec![pick(0)], 0, "nhớ mã hoá").await;
        assert!(out.ends_with("SQLite, and they wrote: \"nhớ mã hoá\""), "{out}");
        // Noted too late, or with a step that does not exist: nothing breaks.
        note_picks("gone", 7, vec![pick(0)]);
        let (out, _) = round(one(two_options()), vec![pick(0); 5], 9, "2").await;
        assert!(out.ends_with("PostgreSQL"), "{out}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn ends_when_stopped_dropped_or_closed() {
        let (state, chat, root) = state_with_chat();
        let (tx, cancel) = never();
        let (st, c) = (state.clone(), chat.clone());
        let call = tokio::spawn(async move { run(&st, &c, &one(two_options()), cancel).await });
        until_open(&chat).await;
        tx.send(true).unwrap();
        assert!(call.await.unwrap().unwrap_err().contains("stopped the turn"));
        assert!(pending(&chat).is_empty());
        // Already stopped before it began.
        let (_tx, stopped) = watch::channel(true);
        assert!(run(&state, &chat, &one(two_options()), stopped).await.is_err());
        // The task is thrown away in the middle: the question goes with it.
        let (_tx, cancel) = never();
        let (st, c) = (state.clone(), chat.clone());
        let call = tokio::spawn(async move { run(&st, &c, &one(two_options()), cancel).await });
        until_open(&chat).await;
        call.abort();
        assert!(call.await.unwrap_err().is_cancelled());
        assert!(pending(&chat).is_empty());
        // Closed without an answer.
        let (_tx, cancel) = never();
        let (st, c) = (state.clone(), chat.clone());
        let call = tokio::spawn(async move { run(&st, &c, &one(two_options()), cancel).await });
        let asked = until_open(&chat).await;
        assert!(answer(&asked.id, vec![]));
        assert_eq!(call.await.unwrap().unwrap(), CLOSED);
        let outcomes: Vec<String> = crate::sessions::thread_events(&state, &local_session_key(&chat), 10).await.iter().filter_map(|e| e["outcome"].as_str().map(str::to_string)).collect();
        assert_eq!(outcomes, ["stopped", "stopped", "dismissed"]);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test(start_paused = true)]
    async fn goes_on_alone_after_an_hour() {
        let (state, chat, root) = state_with_chat();
        let (_tx, cancel) = never();
        let at = tokio::time::Instant::now();
        let out = run(&state, &chat, &one(two_options()), cancel).await.unwrap();
        assert!(out.contains("Nobody answered") && out.contains("can be undone"), "{out}");
        assert!(at.elapsed() >= PATIENCE && pending(&chat).is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn temporary_chats_keep_it_in_memory_only() {
        let (state, _, root) = state_with_chat();
        let chat = crate::sessions::new_temporary_chat(&state).await;
        let (_tx, cancel) = never();
        let (st, c) = (state.clone(), chat.clone());
        let call = tokio::spawn(async move { run(&st, &c, &one(two_options()), cancel).await });
        until_open(&chat).await;
        assert!(answer_text(&chat, "sqlite"));
        assert!(call.await.unwrap().unwrap().contains("SQLite"));
        assert_eq!(state.temporary_chats.read().await[&chat].thread_events.len(), 1);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn offered_only_where_somebody_can_pick() {
        assert!(offered("websocket:abc", true, false));
        assert!(!offered("websocket:abc", false, false) && !offered("websocket:abc", true, true));
        assert!(!offered("telegram:1", true, false));
        assert!(!offered(&local_session_key(&crate::island::chat_id()), true, false));
        assert_eq!(tool_definition()["function"]["name"], "ask_user");
    }
}
