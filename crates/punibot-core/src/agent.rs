//! The agent turn: builds the request, calls the model (with recovery), runs
//! tools, accepts messages sent while it works, keeps sustained goals going and
//! waits for background subagents before it ends.
//!
//! Within a turn the conversation only grows: the system prompt, the tools and
//! every message stay as they were sent, and what the app has to tell the model
//! is added at the end (`prompt::note`). That keeps the provider's cache warm
//! and the model's reasoning valid; `Turn::shrink` is the one place that
//! rewrites the history, when it has become too long.

use chrono::Utc;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::{mpsc, watch};

use crate::channels::{company, Company};
use crate::config::{Config, ResolvedModelRuntime};
use crate::context::{self, Archive, Compact, Keep, Live, Meter};
use crate::db::StoredMessage;
use crate::goals::{self, Goal};
use crate::model_limits;
use crate::prompt::{note, Memory};
use crate::rules::proof::{self, ended_well, goes_on_in, Proofs, Question};
use crate::providers::{ErrorKind, LlmResponse, LlmUsage, ProviderError, StreamChunk};
use crate::runner::{call_for_turn, model_chain_for, Begins};
use crate::state::{ActiveTurn, AppState, WorkspaceScope};
use crate::subagents::{Brief, Spawn};
use crate::tools::{format_tool_hint, tool_definitions_for_scope, ToolExecutionResult};
use crate::coding::progress::{CallOutcome, Ledger, Verdict};
use crate::turn_tools::{self, Done, Host, Worker};
use crate::workspaces::remember_project;

/// How long a finished turn waits for subagents it started.
const SUBAGENT_WAIT: Duration = Duration::from_secs(300);
/// Checkpoints that may fail in a row before the turn stops asking for them.
const MAX_COMPACT_FAILURES: u32 = 3;
/// What the next turn hears of one that was stopped.
const STOPPED: &str = "The user stopped the previous turn before it was finished. Do not simply go on with it: see what they want now.";
/// The same where an answer stands above that breaks off.
const STOPPED_ANSWER: &str = "The user stopped you here: the answer above breaks off in the middle. Do not simply go on with it: see what they want now. When they ask for the rest, go on exactly where it breaks off, without saying again what is there.";
/// ... because the request for it failed.
const FAILED_ANSWER: &str = "The request failed here: the answer above breaks off in the middle. When the user asks for the rest, go on exactly where it breaks off, without saying again what is there.";
/// ... which had got stuck.
const STUCK_ANSWER: &str = "The answer above got stuck repeating its last passage and was broken off; the repeats are left out here. See what the user wants now. When they ask for the rest, go on with what comes next, without that passage.";

/// Where an input came from. Only `User` inputs are drawn as user bubbles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputOrigin {
    User,
    Subagent,
    Cron,
    Trigger,
    Heartbeat,
    Session,
    /// A command that went on in the background has ended.
    Command,
}

impl InputOrigin {
    fn as_str(self) -> &'static str {
        match self {
            InputOrigin::User => "user",
            InputOrigin::Subagent => "subagent",
            InputOrigin::Cron => "cron",
            InputOrigin::Trigger => "trigger",
            InputOrigin::Heartbeat => "heartbeat",
            InputOrigin::Session => "session",
            InputOrigin::Command => "command",
        }
    }
}

/// One message for the agent: typed by the user, or produced in the background.
#[derive(Debug, Clone)]
pub struct TurnInput {
    pub input_id: String,
    /// Text shown in the chat and stored as the user message.
    pub text: String,
    /// What the model sees, when it differs from `text`.
    pub model_text: Option<String>,
    pub attachments: Vec<String>,
    pub media_urls: Vec<Value>,
    pub origin: InputOrigin,
    /// Scheduled work: what the owner said when he had it made
    /// (`rules::order_of`).
    pub owner: String,
    /// Spoken into the microphone: the answer is heard.
    pub spoken: bool,
    /// Told how the turn that read this input ended. Dropped without a word
    /// when Stop throws the input away.
    pub ended: Option<mpsc::UnboundedSender<TurnResult>>,
    /// The report of a command or a helper: when that began (ms since the
    /// epoch, 0: not known).
    pub began_ms: i64,
    /// Given with `/goal` while a turn ran ([`register`] says so): the user
    /// wants it recorded as a goal, and the text no longer shows it.
    pub starts_goal: bool,
    /// From another chat: what comes back for something this one has written
    /// there in a turn that may ask the user, or the word that nothing does.
    pub comes_back: bool,
}

impl TurnInput {
    pub fn user(text: String, attachments: Vec<String>, media_urls: Vec<Value>) -> Self {
        Self {
            input_id: format!("in_{}", uuid::Uuid::new_v4().simple()),
            text,
            model_text: None,
            attachments,
            media_urls,
            origin: InputOrigin::User,
            owner: String::new(),
            spoken: false,
            ended: None,
            began_ms: 0,
            starts_goal: false,
            comes_back: false,
        }
    }

    pub fn background(origin: InputOrigin, text: String, model_text: String) -> Self {
        Self {
            input_id: format!("in_{}", uuid::Uuid::new_v4().simple()),
            text,
            model_text: Some(model_text),
            attachments: Vec::new(),
            media_urls: Vec::new(),
            origin,
            owner: String::new(),
            spoken: false,
            ended: None,
            began_ms: 0,
            starts_goal: false,
            comes_back: false,
        }
    }

    /// The message as the user typed it, to show it while it waits and to give
    /// it back when he wants to change it.
    pub fn as_typed(&self) -> String {
        if self.starts_goal { format!("/goal {}", self.text) } else { self.text.clone() }
    }

    fn model_content(&self) -> String {
        let mut content = self.model_text.clone().unwrap_or_else(|| self.text.clone());
        if !self.attachments.is_empty() {
            let note = self.attachments.iter().map(|p| format!("[Attached file: {p}]")).collect::<Vec<_>>().join("\n");
            content = if content.trim().is_empty() { note } else { format!("{content}\n\n{note}") };
        }
        content
    }
}

pub struct TurnRequest {
    pub chat_id: String,
    pub session_key: String,
    pub turn_id: String,
    /// `None` resumes an interrupted session without new input.
    pub input: Option<TurnInput>,
    pub scope: WorkspaceScope,
    pub temporary: bool,
    pub model_preset: Option<String>,
    /// Store thread events (local chats). Channel and heartbeat turns only store messages.
    pub record_events: bool,
    /// The user ran `/goal`: ask the model to record a sustained goal.
    pub goal_start_requested: bool,
}

impl TurnRequest {
    pub fn local(chat_id: &str, session_key: &str, input: TurnInput, scope: WorkspaceScope, temporary: bool) -> Self {
        Self {
            chat_id: chat_id.to_string(),
            session_key: session_key.to_string(),
            turn_id: uuid::Uuid::new_v4().simple().to_string(),
            input: Some(input),
            scope,
            temporary,
            model_preset: None,
            record_events: true,
            goal_start_requested: false,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct TurnResult {
    /// "completed" | "cancelled" | "failed"
    pub outcome: String,
    /// The last answer the model gave.
    pub text: String,
    pub failure: Option<String>,
}

pub enum Admission {
    Started(String),
    /// A turn is already running for this chat; the input will be read by it.
    Queued,
}

/// Starts a turn, or hands the input to the turn already running in that chat.
pub async fn admit(state: &Arc<AppState>, req: TurnRequest) -> Admission {
    match register(state, &req).await {
        Some(cancel_rx) => {
            let turn_id = req.turn_id.clone();
            tokio::spawn(run_turn(state.clone(), req, cancel_rx));
            Admission::Started(turn_id)
        }
        None => Admission::Queued,
    }
}

/// Like [`admit`], but waits for the turn and returns its result.
/// Returns `None` when the input was queued into a running turn.
pub async fn admit_and_wait(state: &Arc<AppState>, req: TurnRequest) -> Option<TurnResult> {
    let cancel_rx = register(state, &req).await?;
    Some(run_turn(state.clone(), req, cancel_rx).await)
}

async fn register(state: &Arc<AppState>, req: &TurnRequest) -> Option<watch::Receiver<bool>> {
    let mut active = state.active_turns.write().await;
    if active.contains_key(&req.chat_id) {
        if let Some(input) = &req.input {
            let input = TurnInput { starts_goal: input.starts_goal || req.goal_start_requested, ..input.clone() };
            state.pending.lock().unwrap().entry(req.chat_id.clone()).or_default().push(input.clone());
            drop(active);
            state.pending_notify.notify_waiters();
            if input.origin == InputOrigin::User {
                state
                    .send_to_chat(
                        &req.chat_id,
                        &json!({ "event": "input_queued", "chat_id": req.chat_id, "input_id": input.input_id, "text": input.as_typed() }),
                    )
                    .await;
            }
        }
        return None;
    }
    let (cancel_tx, cancel_rx) = watch::channel(false);
    active.insert(
        req.chat_id.clone(),
        ActiveTurn {
            turn_id: req.turn_id.clone(),
            started_at: Utc::now().timestamp_millis() as f64 / 1000.0,
            cancel: cancel_tx,
        },
    );
    Some(cancel_rx)
}

/// How long the turn of each chat waited for the user (a permission, a
/// question, a plan): "worked for" at its end leaves that time out. Waits
/// that overlap (two helpers asking at once) count once: (cards open now,
/// since when one has been open, time with one or more open).
static WAITED: std::sync::Mutex<Option<std::collections::HashMap<String, (u32, Instant, Duration)>>> = std::sync::Mutex::new(None);

/// A card that waits for the user in `chat_id`, from now until it is dropped.
pub struct Waiting(String);

pub fn waiting(chat_id: &str) -> Waiting {
    let mut all = WAITED.lock().unwrap();
    let w = all.get_or_insert_with(Default::default).entry(chat_id.to_string()).or_insert((0, Instant::now(), Duration::ZERO));
    if w.0 == 0 {
        w.1 = Instant::now();
    }
    w.0 += 1;
    Waiting(chat_id.to_string())
}

impl Drop for Waiting {
    fn drop(&mut self) {
        if let Some(w) = WAITED.lock().unwrap().as_mut().and_then(|m| m.get_mut(&self.0)) {
            w.0 = w.0.saturating_sub(1);
            if w.0 == 0 {
                w.2 += w.1.elapsed();
            }
        }
    }
}

/// The time the turn of `chat_id` waited so far, cleared for the next turn
/// (a card still open goes on counting from now).
fn take_waited(chat_id: &str) -> Duration {
    let mut all = WAITED.lock().unwrap();
    let Some(w) = all.as_mut().and_then(|m| m.get_mut(chat_id)) else { return Duration::ZERO };
    let mut total = std::mem::take(&mut w.2);
    if w.0 > 0 {
        total += w.1.elapsed();
        w.1 = Instant::now();
    }
    total
}

/// Takes a message of the user back before the running turn has read it
/// (to change it, or not to send it at all). `None` when the turn read it
/// already. Everybody who shows the chat hears of it: the window and each phone
/// have a card of their own for what waits.
pub fn unqueue(state: &AppState, chat_id: &str, input_id: &str) -> Option<TurnInput> {
    let mut pending = state.pending.lock().unwrap();
    let queue = pending.get_mut(chat_id)?;
    let at = queue.iter().position(|i| i.input_id == input_id && i.origin == InputOrigin::User)?;
    let input = queue.remove(at);
    if queue.is_empty() {
        pending.remove(chat_id);
    }
    drop(pending);
    no_longer_waits(state, chat_id, input_id);
    Some(input)
}

/// Tells every screen that no turn will read this message: its card goes.
fn no_longer_waits(state: &AppState, chat_id: &str, input_id: &str) {
    let payload = json!({ "event": "input_unqueued", "chat_id": chat_id, "input_id": input_id });
    let _ = state.events.send(crate::events::BusEvent { chat_id: Some(chat_id.to_string()), payload });
}

/// The conversation is over, and what waited in it goes with it.
pub(crate) fn drop_queue(state: &AppState, chat_id: &str) {
    let waited = state.pending.lock().unwrap().remove(chat_id).unwrap_or_default();
    for input in waited.iter().filter(|i| i.origin == InputOrigin::User) {
        no_longer_waits(state, chat_id, &input.input_id);
    }
}

fn take_pending(state: &AppState, chat_id: &str) -> Vec<TurnInput> {
    state.pending.lock().unwrap().remove(chat_id).unwrap_or_default()
}

/// Stop throws away what the queue holds besides the user's own messages. How a
/// command or a helper has ended is told with his next message all the same:
/// it was promised, and it cannot be asked for again.
pub(crate) fn keep_reports(state: &AppState, session_key: &str, dropped: Vec<TurnInput>) {
    for i in dropped.into_iter().filter(|i| matches!(i.origin, InputOrigin::Command | InputOrigin::Subagent)) {
        state.add_note_of(session_key, i.model_text.unwrap_or(i.text), i.began_ms);
    }
}

/// Edited files whose check waits for a command of the model's own that still
/// runs in the background and looks at them ([`Turn::running_check`]).
#[derive(Debug, Clone)]
pub struct LeftCheck {
    /// The session of the command.
    id: String,
    command: String,
    cwd: PathBuf,
    began: SystemTime,
    files: Vec<PathBuf>,
}

/// Takes those of a chat for which `f` holds.
fn take_left(state: &AppState, session_key: &str, f: impl Fn(&LeftCheck) -> bool) -> Vec<LeftCheck> {
    let mut all = state.left_checks.lock().unwrap();
    let Some(left) = all.get_mut(session_key) else { return Vec::new() };
    let (taken, rest): (Vec<LeftCheck>, Vec<LeftCheck>) = std::mem::take(left).into_iter().partition(|l| f(l));
    if rest.is_empty() {
        all.remove(session_key);
    } else {
        *left = rest;
    }
    taken
}

/// ... and those whose command is over although nobody has read its report as
/// a message.
async fn take_left_over(state: &AppState, session_key: &str) -> Vec<LeftCheck> {
    let ids: Vec<String> = state.left_checks.lock().unwrap().get(session_key).into_iter().flatten().map(|l| l.id.clone()).collect();
    let mut over = Vec::new();
    for id in ids {
        if !state.exec_sessions.works(&id).await {
            over.push(id);
        }
    }
    if over.is_empty() { Vec::new() } else { take_left(state, session_key, |l| over.contains(&l.id)) }
}

/// The commands `ids` say nothing in this chat any more: nor is there anything
/// to check behind them.
pub(crate) fn forget_left_checks(state: &AppState, session_key: &str, ids: &[String]) {
    take_left(state, session_key, |l| ids.contains(&l.id));
}

fn has_pending(state: &AppState, chat_id: &str) -> bool {
    state.pending.lock().unwrap().get(chat_id).is_some_and(|v| !v.is_empty())
}

/// Sends events to the chat and stores the ones that make up its history.
#[derive(Clone)]
struct Emitter {
    state: Arc<AppState>,
    session_key: String,
    chat_id: String,
    turn_id: String,
    seq: Arc<AtomicI64>,
    temporary: bool,
    record: bool,
    /// The task id of a subagent: its events are its own, not the chat's.
    task: Option<String>,
    /// When each running call started (ms since the epoch): its stored end
    /// event carries it, so a reloaded chat still knows how long it took.
    starts: Arc<std::sync::Mutex<std::collections::HashMap<String, i64>>>,
}

impl Emitter {
    async fn emit(&self, mut event: Value, persist: bool) {
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let now_ms = Utc::now().timestamp_millis();
        if let Some(obj) = event.as_object_mut() {
            obj.entry("chat_id").or_insert_with(|| json!(self.chat_id));
            obj.entry("turn_id").or_insert_with(|| json!(self.turn_id));
            obj.entry("turn_seq").or_insert_with(|| json!(seq));
            obj.entry("created_at_ms").or_insert_with(|| json!(now_ms));
        }
        if let Some(task) = &self.task {
            self.state.subagents.event(&self.state, task, &event, persist).await;
            return;
        }
        if persist && self.record {
            if self.temporary {
                if let Some(tc) = self.state.temporary_chats.write().await.get_mut(&self.chat_id) {
                    tc.thread_events.push(event.clone());
                }
            } else {
                let db = self.state.db.lock().unwrap();
                let _ = db.append_thread_event(&self.session_key, Some(&self.turn_id), seq, &event, now_ms);
            }
        }
        self.state.send_to_chat(&self.chat_id, &event).await;
        if persist {
            self.tell_unsaved().await;
        }
    }

    /// The database takes nothing at the moment (the drive is full): said once in
    /// each chat until it does again. The chat goes on from memory meanwhile.
    async fn tell_unsaved(&self) {
        // PUNI's own sessions and temporary chats are nothing to be kept.
        if self.temporary || self.session_key.starts_with("system:") {
            return;
        }
        let trouble = self.state.db.lock().unwrap().trouble_of(&self.session_key);
        let Some((why, first)) = trouble else { return };
        if first {
            keep_saving(&self.state);
        }
        let folder = crate::config::data_dir();
        let drive = folder.components().next().map(|c| c.as_os_str().to_string_lossy().into_owned()).unwrap_or_default();
        if !crate::rules::in_app(&self.session_key) {
            // Whoever writes in a chat channel may be a customer: the owner hears of
            // it in a chat of the app. (Nobody waits for that: a scheduled run may be
            // at work there, and here somebody waits for an answer.)
            let channel = self.session_key.split(':').next().unwrap_or_default();
            let text = say!(
                "What is said in the chats of your channels ({channel}) could not be saved ({why}). PUNI goes on answering there: it keeps everything in memory and saves it as soon as that works again. Mostly the drive is full: free some space on {drive} before you quit PUNI, or what was said since then is lost.",
                "Chưa lưu được các cuộc trò chuyện trên kênh chat ({channel}): {why}. PUNI vẫn trả lời ở đó, giữ mọi thứ trong bộ nhớ và tự lưu ngay khi ghi lại được. Thường là do ổ đĩa đầy: hãy dọn bớt chỗ trên ổ {drive} trước khi thoát PUNI, nếu không phần nói từ lúc đó sẽ mất."
            );
            let state = self.state.clone();
            tokio::spawn(async move { crate::automation::tell_owner(&state, &text, "unsaved").await });
            return;
        }
        let text = say!(
            "This chat could not be saved ({why}). You can go on: PUNI keeps it in memory and saves it as soon as that works again. Mostly the drive is full: free some space on {drive} before you quit PUNI, or what was said since then is lost.",
            "Chưa lưu được cuộc trò chuyện này ({why}). Bạn cứ trò chuyện tiếp: PUNI giữ trong bộ nhớ và tự lưu ngay khi ghi lại được. Thường là do ổ đĩa đầy: hãy dọn bớt chỗ trên ổ {drive} trước khi thoát PUNI, nếu không phần nói từ lúc đó sẽ mất."
        );
        let (seq, at) = (self.seq.fetch_add(1, Ordering::SeqCst) + 1, now_ms());
        let event = json!({ "event": "message", "kind": "notice", "turn_phase": "activity", "text": text, "chat_id": self.chat_id, "turn_id": self.turn_id, "turn_seq": seq, "created_at_ms": at });
        if self.record {
            let _ = self.state.db.lock().unwrap().append_thread_event(&self.session_key, Some(&self.turn_id), seq, &event, at);
        }
        self.state.send_to_chat(&self.chat_id, &event).await;
    }

    async fn notice(&self, text: &str) {
        self.emit(json!({ "event": "message", "kind": "notice", "turn_phase": "activity", "text": text }), true).await;
    }

    /// A row of the activity list: a tool at work, or done with it.
    async fn tool_row(&self, id: &str, name: &str, hint: &str, status: &str) {
        // Only the end of a call is stored; it says when the call began.
        let started = {
            let mut starts = self.starts.lock().unwrap();
            if status == "running" {
                starts.insert(id.to_string(), Utc::now().timestamp_millis());
                None
            } else {
                starts.remove(id)
            }
        };
        let mut row = json!({ "id": id, "name": name, "status": if status == "stopped" { "error" } else { status } });
        if status == "stopped" {
            row["by_rule"] = json!(true);
        }
        if let Some(at) = started {
            row["started_ms"] = json!(at);
        }
        self.emit(json!({ "event": "message", "turn_phase": "activity", "kind": "tool_hint", "text": hint, "tool_events": [row] }), status != "running").await;
    }

    async fn store_message(&self, msg: StoredMessage) {
        if self.temporary {
            if let Some(tc) = self.state.temporary_chats.write().await.get_mut(&self.chat_id) {
                tc.model_messages.push(msg);
            }
        } else {
            let _ = self.state.db.lock().unwrap().append_message(&self.session_key, &msg);
            self.tell_unsaved().await;
        }
    }

    /// Keeps a note of the app for the model behind the newest message: a later
    /// turn sends it again where it stood.
    async fn keep_note(&self, text: &str) {
        if self.temporary {
            if let Some(m) = self.state.temporary_chats.write().await.get_mut(&self.chat_id).and_then(|tc| tc.model_messages.last_mut()) {
                m.unseen.get_or_insert_with(Default::default).notes.push(text.to_string());
            }
        } else {
            let _ = self.state.db.lock().unwrap().note_behind(&self.session_key, text);
        }
    }
}

/// Tries now and then to write down what waits for the database, also when
/// nobody says anything any more.
fn keep_saving(state: &Arc<AppState>) {
    let state = Arc::downgrade(state);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(20)).await;
            let Some(state) = state.upgrade() else { return };
            let saved = state.db.lock().unwrap().save_again();
            if saved {
                // A chat that began meanwhile stands in the list from now on.
                state.broadcast_all(&json!({ "event": "sessions_changed" })).await;
                return;
            }
        }
    });
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

fn message(role: &str, content: String) -> StoredMessage {
    StoredMessage { role: role.into(), content, tool_calls: None, tool_call_id: None, name: None, media: None, created_at_ms: now_ms(), unseen: None }
}

fn usage_json(u: &LlmUsage) -> Value {
    json!({
        "prompt_tokens": u.prompt_tokens,
        "completion_tokens": u.completion_tokens,
        "total_tokens": u.prompt_tokens + u.completion_tokens,
        "cached_tokens": u.cache_read_tokens,
        "cache_write_tokens": u.cache_write_tokens,
    })
}

/// Said below an answer whose request failed in the middle of it.
fn breaks_off_here() -> String {
    say!("The answer breaks off here: the rest could not be fetched", "Câu trả lời bị cắt ngang ở đây: PUNI không lấy được phần còn lại")
}

/// Publishes streamed answer text, and the moods between it, in their order.
async fn emit_pieces(em: &Emitter, stream_id: &str, pieces: Vec<crate::mood::Piece>) {
    use crate::mood::{Cue, Piece};
    for p in pieces {
        let ev = match p {
            Piece::Text(t) => json!({ "event": "delta", "turn_phase": "answer", "stream_id": stream_id, "text": t }),
            Piece::Cue(Cue::Mood { mood, gesture }) => json!({ "event": "mood", "mood": mood, "gesture": gesture }),
            Piece::Cue(Cue::Wait) => json!({ "event": "voice_wait" }),
            Piece::Cue(Cue::Bye) => json!({ "event": "voice_bye" }),
            Piece::Cue(Cue::Speak) => json!({ "event": "speak" }),
        };
        em.emit(ev, false).await;
    }
}

/// Which signs of a reply do something: those the model was asked for. `[wait]`
/// and `[bye]` answer a spoken message (`tts::voice_note`), `[speak]` belongs to
/// the chats of the app where answers can be heard (`tts::voice_prompt`). A
/// typed message or a chat channel must not open the microphone.
#[derive(Clone, Copy, Default)]
struct Signs {
    spoken: bool,
    heard: bool,
}

impl Signs {
    fn count(self, cue: &crate::mood::Cue) -> bool {
        use crate::mood::Cue;
        match cue {
            Cue::Mood { .. } => true,
            Cue::Wait | Cue::Bye => self.spoken,
            Cue::Speak => self.heard,
        }
    }

    /// The reply may be this sign and nothing else.
    fn is_answer(self, cue: &crate::mood::Cue) -> bool {
        use crate::mood::Cue;
        matches!(cue, Cue::Wait | Cue::Bye) && self.count(cue)
    }
}

/// What of a reply is on the screen while it arrives.
#[derive(Default)]
struct OnScreen {
    signs: Signs,
    text: String,
    /// The thoughts of the try that runs.
    thoughts: String,
    /// The words are those of a try that was given up; this is what the next one
    /// has said by now. They stay until it says something else than they do: when
    /// it never does, they are all there is.
    anew: Option<String>,
}

impl OnScreen {
    async fn show(&mut self, em: &Emitter, stream_id: &str, pieces: Vec<crate::mood::Piece>) {
        for p in pieces {
            if matches!(&p, crate::mood::Piece::Cue(c) if !self.signs.count(c)) {
                continue;
            }
            if let crate::mood::Piece::Text(t) = &p {
                if let Some(new) = &mut self.anew {
                    new.push_str(t);
                    if !self.text.starts_with(new.as_str()) {
                        self.replace_old(em, stream_id).await;
                    }
                    continue;
                }
                self.text.push_str(t);
            }
            emit_pieces(em, stream_id, vec![p]).await;
        }
    }

    /// The words of the try that runs take the place of the old ones, or go on
    /// behind them when they began the same.
    async fn replace_old(&mut self, em: &Emitter, stream_id: &str) {
        let Some(new) = self.anew.take() else { return };
        let more = match new.strip_prefix(self.text.as_str()) {
            Some(more) => more.to_string(),
            None => {
                em.emit(json!({ "event": "stream_reset", "stream_ids": [stream_id] }), false).await;
                new.clone()
            }
        };
        self.text = new;
        if !more.is_empty() {
            emit_pieces(em, stream_id, vec![crate::mood::Piece::Text(more)]).await;
        }
    }

    /// The try is given up: its thoughts go now, its words when others come.
    async fn give_up(&mut self, em: &Emitter, r_stream_id: &str) {
        self.anew = (!self.text.is_empty()).then(String::new);
        if !std::mem::take(&mut self.thoughts).is_empty() {
            em.emit(json!({ "event": "stream_reset", "stream_ids": [r_stream_id] }), false).await;
        }
    }
}

/// The pieces of an answer the owner's rules let through now. Feelings pass:
/// they are no words.
fn through(showing: &mut crate::rules::Show, pieces: Vec<crate::mood::Piece>, passed: &mut Option<String>) -> Vec<crate::mood::Piece> {
    use crate::mood::Piece;
    match showing {
        crate::rules::Show::Free => pieces,
        crate::rules::Show::Whole => Vec::new(),
        crate::rules::Show::Through(f) => pieces
            .into_iter()
            .filter_map(|p| match p {
                Piece::Text(t) => Some(f.push(&t)).filter(|t| !t.is_empty()).map(|t| {
                    passed.get_or_insert_with(String::new).push_str(&t);
                    Piece::Text(t)
                }),
                cue => Some(cue),
            })
            .collect(),
    }
}

/// Steps the owner's rules stopped in a turn. Three files refused in one round
/// are one refusal, and a step that worked in between is a new start: only a
/// model that runs into the same rule round after round is stopped.
#[derive(Default)]
struct Refusals {
    rounds: u32,
    last: Option<String>,
    total: usize,
}

impl Refusals {
    /// Whether the model should be made to answer now.
    fn round(&mut self, state: &AppState, done: &[Done]) -> bool {
        // The rule and its sentence, up to what was wrong this time.
        let rule = |text: &str| text.strip_prefix(crate::rules::REFUSED).map(|r| r.split("): ").next().unwrap_or(r).to_string());
        // ... also of what was stopped or undone while a step ran.
        let hidden = |v: &crate::rules::Violation| rule(&crate::rules::refusal(v));
        let refused: Vec<String> = done.iter().flat_map(|d| if d.ran { d.told.broke.iter().filter_map(hidden).collect() } else { Vec::from_iter(rule(&d.output)) }).collect();
        let acted = done.iter().any(|d| d.ran && !d.is_error && crate::rules::acts(state, &d.name, &d.args));
        if refused.is_empty() {
            if acted {
                (self.rounds, self.last) = (0, None);
            }
            return false;
        }
        self.total += refused.len();
        let same = self.last.as_ref().is_some_and(|l| refused.contains(l));
        self.rounds = if same && !acted { self.rounds + 1 } else { 1 };
        self.last = refused.into_iter().next();
        self.rounds >= 3
    }
}

/// Runs one turn to the end. The caller must have registered it with [`register`].
/// Boxed because a turn can start the next one (inputs that arrived at its end).
pub fn run_turn(
    state: Arc<AppState>,
    req: TurnRequest,
    cancel_rx: watch::Receiver<bool>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = TurnResult> + Send>> {
    let place = Place { state: state.clone(), chat_id: req.chat_id.clone(), turn_id: req.turn_id.clone(), given_back: false };
    Box::pin(async move {
        let result = run_turn_inner(state, req, cancel_rx).await;
        place.given_back();
        result
    })
}

/// The chat of a turn, which `finish` gives free. A turn that is dropped before
/// (whoever waited for it was ended) would leave the chat busy for good: every
/// later message would only be queued.
struct Place {
    state: Arc<AppState>,
    chat_id: String,
    turn_id: String,
    given_back: bool,
}

impl Place {
    /// `finish` has run: there is nothing left to do.
    fn given_back(mut self) {
        self.given_back = true;
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        if self.given_back {
            return;
        }
        let (state, chat_id, turn_id) = (self.state.clone(), std::mem::take(&mut self.chat_id), std::mem::take(&mut self.turn_id));
        let free = move |active: &mut std::collections::HashMap<String, ActiveTurn>| {
            if active.get(&chat_id).is_some_and(|a| a.turn_id == turn_id) {
                active.remove(&chat_id);
                let idle = json!({ "event": "goal_status", "chat_id": chat_id, "turn_id": turn_id, "status": "idle" });
                let _ = state.events.send(crate::events::BusEvent { chat_id: Some(chat_id.clone()), payload: idle });
            }
        };
        if let Ok(mut active) = self.state.active_turns.try_write() {
            free(&mut *active);
            return;
        }
        let state = self.state.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let mut active = state.active_turns.write().await;
                free(&mut *active);
            });
        }
    }
}

/// What the owner himself said last in each chat, as far as this run of PUNI
/// knows: a turn that a helper or a command brings back goes on with it, and a
/// job made in it keeps it.
static OWNER_SAID: std::sync::Mutex<Option<std::collections::HashMap<String, String>>> = std::sync::Mutex::new(None);

pub fn owner_said(session_key: &str) -> String {
    OWNER_SAID.lock().unwrap_or_else(|p| p.into_inner()).as_ref().and_then(|m| m.get(session_key).cloned()).unwrap_or_default()
}

fn owner_says(session_key: &str, words: &str) {
    let mut all = OWNER_SAID.lock().unwrap_or_else(|p| p.into_inner());
    let all = all.get_or_insert_with(Default::default);
    if words.is_empty() {
        all.remove(session_key);
        return;
    }
    // Chats are many over the weeks an app stays open.
    if all.len() > 500 {
        all.clear();
    }
    all.insert(session_key.to_string(), words.to_string());
}

/// Chats that wrote to another one last in a turn that may ask the user.
static ASKING: std::sync::Mutex<std::collections::BTreeSet<String>> = std::sync::Mutex::new(std::collections::BTreeSet::new());

/// Whether the user is asked about what comes back for a message of this chat to
/// another one: when he is in the turn that sends it. (A scheduled job may write
/// to another chat as well, and nobody is there when it goes on.)
pub(crate) fn asks_on(session_key: &str) -> bool {
    ASKING.lock().unwrap_or_else(|p| p.into_inner()).contains(session_key)
}

fn set_asking(session_key: &str, asks: bool) {
    let mut all = ASKING.lock().unwrap_or_else(|p| p.into_inner());
    if asks {
        all.insert(session_key.to_string());
    } else {
        all.remove(session_key);
    }
}

/// Work nobody has just asked for.
fn is_scheduled(origin: InputOrigin) -> bool {
    matches!(origin, InputOrigin::Cron | InputOrigin::Trigger | InputOrigin::Heartbeat)
}

/// How many earlier messages of the user the rules look back at.
const ASKED_BEFORE: usize = 5;

/// Everything one turn works with.
struct Turn {
    state: Arc<AppState>,
    req: TurnRequest,
    /// This turn is a subagent's.
    brief: Option<Brief>,
    cfg: Config,
    em: Emitter,
    /// The chosen model and its fallbacks.
    chain: Vec<ResolvedModelRuntime>,
    system: String,
    tools: Vec<Value>,
    /// Estimated tokens of the system prompt and of the tools ([`Turn::fixed`]).
    fixed: (usize, usize),
    wire: Vec<Value>,
    archive: Archive,
    /// What is new in the memory since this chat's last turn, not told yet.
    news: Option<String>,
    meter: Meter,
    /// The mascot is on screen: the model decides what she feels.
    face: bool,
    /// The user is there and can answer questions.
    can_ask: bool,
    /// ... but has let one run out (`turn_tools::Host::is_away`).
    away: bool,
    /// The user wrote during this turn, whoever started it.
    joined: bool,
    /// The newest message of the user was spoken.
    spoken: bool,
    /// Those who wait for the end of a turn that has read their input.
    waiting: Vec<mpsc::UnboundedSender<TurnResult>>,
    cancel: watch::Receiver<bool>,
    started: Instant,
    run_id: String,
    sequence: i64,
    total: LlmUsage,
    round_usages: Vec<Value>,
    compact_failures: u32,
    /// Size after the last local condensing: it is not done again for every step.
    condensed_to: usize,
    /// How often the conversation was made shorter in this turn.
    cuts: u32,
    /// The model whose thoughts of earlier turns go back to it.
    mind: Option<String>,
    /// Ids of all tool calls of the chat so far.
    call_ids: std::collections::HashSet<String>,
    /// How long the model thought before its latest reply (`reasoning_end.ms`).
    thought: Duration,
    /// The owner's rules for this chat (`crate::rules`).
    guard: Option<crate::rules::Guard>,
    /// The rules as the system prompt of this turn has them: it stays as it is
    /// when the owner changes them meanwhile.
    rules_at_top: String,
    /// The reminder behind the messages when this turn began ([`Turn::sent`]).
    reminder_at_top: Option<String>,
    /// ... and as the model knows them by now.
    rules_known: String,
    /// When the rule files and settings were last changed, as this turn read
    /// them: a rule saved while it works counts from its next step.
    rules_seen: Vec<Option<std::time::SystemTime>>,
    /// Whether the rules of the app's chats hold (a helper takes its chat's).
    rules_local: bool,
    /// How large the conversation was when the rules last stood near its end,
    /// and how often they were put there again.
    rules_near: (usize, u32),
    /// The newest message somebody wrote: what an answer answers.
    asked: String,
    /// The ones before it, the newest first: "ngắn hơn" goes on with them.
    asked_before: Vec<String>,
    /// What the owner himself said last, in a chat of the app: "trừ khi tôi
    /// yêu cầu" is met by nothing else (`rules::Guard::hear`). Not a customer
    /// in a chat channel, not the task a model wrote for a helper.
    owner: String,
    /// Drafts the rules sent back and the notes about them: never shown, and
    /// never summed up into what is kept of the conversation.
    rejected: Vec<String>,
    /// The words of a request that ended before its reply did, if some of them
    /// are on the screen.
    unfinished: Option<Unfinished>,
    /// The conversation says already where this turn was stopped.
    stop_told: bool,
    /// False from the moment the agent calls its goal complete until that was
    /// looked at ([`goals::judge`]).
    reviewed: bool,
    /// Tools not offered with every request: found with `tool_search`, called
    /// by name or through `call_tool` (`tools::offer`).
    deferred: Vec<Value>,
}

/// Words whose reply never came to its end.
struct Unfinished {
    stream_id: String,
    text: String,
    /// The model that wrote them and its thoughts before them, where it wants
    /// those back.
    thoughts: Option<(String, String)>,
}

/// A question to the model that the user does not see. The answer may be "OK":
/// then nobody sees that either, and the answer given before stands.
struct Quiet {
    note: Value,
    /// It is about a step that was only announced, not about the whole work:
    /// the checks at the end of the turn are still to come.
    step: bool,
}

/// One answer of the model, with what was shown of it.
struct Reply {
    resp: LlmResponse,
    /// Index in the chain of the model that answered.
    used: usize,
    stream_id: String,
    r_stream_id: String,
    request_id: String,
    saw_text: bool,
    saw_reasoning: bool,
    /// The server read far less than was sent.
    cut_warning: Option<String>,
    /// What the filter of the owner's rules let through, when one was at work.
    passed: Option<String>,
    /// What the model feels, taken out of its words and not shown yet.
    cues: Vec<crate::mood::Cue>,
}

impl Reply {
    /// Nothing was asked: the answer is there already.
    fn none() -> Self {
        Self { resp: LlmResponse::default(), used: 0, stream_id: String::new(), r_stream_id: String::new(), request_id: String::new(), saw_text: false, saw_reasoning: false, cut_warning: None, passed: None, cues: Vec::new() }
    }
}

impl Turn {
    fn stopped(&self) -> bool {
        *self.cancel.borrow()
    }

    /// Tokens in front of the conversation for the model at `at` in the chain:
    /// the system prompt, and the tools unless it takes none (then they are not
    /// sent, `model_limits::refused`).
    fn fixed(&self, at: usize) -> usize {
        let (prompt, tools) = self.fixed;
        prompt + if model_limits::refused(&self.chain[at]).contains("tools") { 0 } else { tools }
    }

    /// The signs that count in its replies.
    fn signs(&self) -> Signs {
        let local = self.brief.is_none() && self.req.session_key.starts_with(crate::events::LOCAL_SESSION_PREFIX);
        Signs { spoken: local && self.spoken, heard: local && crate::tts::can_speak(&self.cfg.tts) }
    }

    fn size(&self) -> usize {
        self.size_for(self.lead())
    }

    /// The model of the chain this conversation is fitted to.
    fn lead(&self) -> usize {
        crate::runner::lead(&self.chain)
    }

    fn size_for(&self, at: usize) -> usize {
        self.meter.size(self.fixed(at), &self.wire)
    }

    /// Whose context tool results go into.
    fn reader(&self) -> &str {
        self.brief.as_ref().map_or(&self.req.session_key, |b| &b.task_id)
    }

    fn temporary_chat(&self) -> Option<&str> {
        self.req.temporary.then_some(self.req.chat_id.as_str())
    }

    /// Usage is booked for stored chats and for subagents, which work for one.
    fn books_usage(&self) -> bool {
        !self.req.temporary || self.brief.is_some()
    }

    /// A scheduled run, or the look at what there may be to do now and then:
    /// nobody watches it, and it may end with nothing to tell.
    fn unattended(&self) -> bool {
        self.brief.is_none() && !self.joined && self.req.input.as_ref().is_some_and(|i| matches!(i.origin, InputOrigin::Cron | InputOrigin::Heartbeat))
    }

    /// Who a usage row belongs to.
    fn source(&self) -> &'static str {
        if self.brief.is_some() || self.req.input.as_ref().is_some_and(|i| i.origin != InputOrigin::User) {
            "background"
        } else {
            "user"
        }
    }

    /// A note of the app for the model. Later turns send it again where it
    /// stands, so they begin as this one does and the provider finds all of it
    /// in its cache. What counts for this turn only is pushed without this.
    async fn tell(&mut self, text: &str) {
        let n = note(text);
        if let Some(t) = n["content"].as_str() {
            self.em.keep_note(t).await;
        }
        self.wire.push(n);
    }

    /// A message as it is stored: an answer with the thoughts before it, when
    /// its model wants them back.
    fn stored_answer(&self, r: &Reply, content: String) -> StoredMessage {
        let mut m = message("assistant", content);
        if let Some(by) = context::thinks_as(&self.chain[r.used]).filter(|_| !r.resp.reasoning.is_empty()) {
            m.unseen = Some(crate::db::Unseen { thoughts: Some((by, r.resp.reasoning.clone())), ..Default::default() });
        }
        m
    }

    /// Gives calls whose id an earlier reply of the chat has used another one:
    /// some servers count from zero in every reply. The new one is stored, so
    /// the history built from it later is the same.
    fn fresh_ids(&mut self, calls: &mut [crate::providers::ToolCall]) {
        for c in calls {
            while c.id.trim().is_empty() || !self.call_ids.insert(c.id.clone()) {
                c.id = format!("{}_{}", if c.id.trim().is_empty() { "call" } else { c.id.trim() }, &uuid::Uuid::new_v4().simple().to_string()[..8]);
            }
        }
    }

    fn planning(&self) -> bool {
        self.plans() && crate::plan_mode::is_on(&self.state, &self.req.session_key)
    }

    /// What this chat has shown about its work (`rules::proof`), when a rule
    /// wants a check before a commit or before work is done. A helper's steps
    /// count for its chat.
    fn proofs(&self) -> Option<Proofs> {
        let key = self.brief.as_ref().map_or(&self.req.session_key, |b| &b.session_key);
        Proofs::of(self.guard.as_ref(), key, &self.req.scope, &self.cfg.agents.defaults.workspace)
    }

    /// Helpers or commands of this chat are still at work.
    async fn background(&self) -> bool {
        self.brief.is_none() && (self.state.subagents.running_for_session(&self.req.session_key).await > 0 || self.state.exec_sessions.working_for(&self.req.session_key).await)
    }

    /// The user goes on after he has stopped a turn: the commands it left
    /// running tell of their end again, as the model was promised. It hears
    /// which ones there are, or the report of an old build would send it back
    /// to the work he stopped.
    async fn wake_held(&mut self) {
        let held = self.state.exec_sessions.wake_held(&self.req.session_key).await;
        if held.is_empty() {
            return;
        }
        let list: Vec<String> = held.iter().map(|(id, c)| format!("- `{}` (session_id {id})", c.lines().next().unwrap_or("").chars().take(200).collect::<String>())).collect();
        self.tell(&format!("When the user stopped you these commands went on, and they still run. You get a message when one ends. Whether it is still wanted depends on what the user says now; exec_session with terminate=true ends one.\n{}", list.join("\n"))).await;
    }

    /// Records an input in the history and adds it to the request.
    async fn accept(&mut self, input: &TurnInput) {
        if input.origin == InputOrigin::User && self.brief.is_none() {
            self.wake_held().await;
            self.joined = true;
            self.away = false;
            self.spoken = input.spoken;
            self.can_ask = self.req.session_key.starts_with(crate::events::LOCAL_SESSION_PREFIX);
        } else if input.comes_back && !self.req.input.as_ref().is_some_and(|i| is_scheduled(i.origin)) {
            // It goes on with the user's own work, as the report of a command
            // does: whoever allowed the message has not allowed what follows.
            self.can_ask = self.req.session_key.starts_with(crate::events::LOCAL_SESSION_PREFIX);
        }
        self.waiting.extend(input.ended.clone());
        self.hear(input);
        // The message and its event have the same time: by that the one is found
        // for the other when the user writes it anew.
        let at = now_ms();
        match input.origin {
            InputOrigin::User | InputOrigin::Cron | InputOrigin::Trigger | InputOrigin::Heartbeat | InputOrigin::Session => {
                let last = std::mem::replace(&mut self.asked, input.text.clone());
                if !last.trim().is_empty() {
                    self.asked_before.insert(0, last);
                    self.asked_before.truncate(ASKED_BEFORE);
                }
                let mut ev = json!({
                    "event": "user_message",
                    "text": input.text,
                    "turn_phase": "user",
                    "input_id": input.input_id,
                    "origin": input.origin.as_str(),
                    "created_at_ms": at,
                });
                if !input.media_urls.is_empty() {
                    ev["media_urls"] = Value::Array(input.media_urls.clone());
                }
                self.em.emit(ev, true).await;
            }
            InputOrigin::Subagent | InputOrigin::Command => self.em.notice(&input.text).await,
        }
        let matter = self.matter();
        if let Some(g) = &mut self.guard {
            g.asked(&matter);
        }
        // A check that ended in the background has passed as well as any other.
        if let (InputOrigin::Command, Some(p)) = (input.origin, self.proofs()) {
            p.told(input.model_text.as_deref().unwrap_or(&input.text)).await;
        }
        crate::workspaces::allow_reading(&input.attachments);
        let mut msg = message("user", input.model_content());
        msg.created_at_ms = at;
        msg.media = (!input.attachments.is_empty()).then(|| input.attachments.clone());
        // How to talk, and what the memory says about this: for the model, not
        // part of the chat. It stays behind this message in later turns.
        let mut added: Vec<String> = Vec::new();
        if input.spoken {
            added.push(crate::tts::voice_note(&self.cfg.tts));
        }
        if !self.req.temporary && self.brief.is_none() && company(&self.state, &self.cfg, &self.req.session_key) != Company::Group {
            added.extend(crate::memory::vault::recall_note(Path::new(&self.cfg.agents.defaults.workspace), &input.text));
        }
        let unseen = crate::db::Unseen { added: added.join("\n\n"), pictures: context::picture_marks(&input.attachments), ..Default::default() };
        msg.unseen = Some(unseen).filter(|u| !u.is_empty());
        self.wire.push(context::wire_message(&msg, self.face, true));
        self.em.store_message(msg).await;
        if input.starts_goal && self.brief.is_none() && !self.req.temporary {
            let active = goals::read_goal(&self.state, &self.req.session_key).is_some_and(|g| g.is_active());
            self.tell(&goals::start_note(active)).await;
        }
        self.tell_plan_mode().await;
        if is_scheduled(input.origin) && !self.joined && !self.req.temporary && goals::read_goal(&self.state, &self.req.session_key).is_some_and(|g| g.is_active() || g.status == "blocked") {
            self.tell(goals::NOT_HERE).await;
        }
    }

    /// Whose words lift a rule that waits for the owner's: his own in a chat of
    /// the app, and those he had a scheduled job made with. What a helper or a
    /// command brings back goes on with what he said before; a trigger, the
    /// heartbeat and other sessions bring nobody's.
    fn hear(&mut self, input: &TurnInput) {
        if self.brief.is_none() {
            match input.origin {
                InputOrigin::User => self.owner = if crate::rules::in_app(&self.req.session_key) { input.text.clone() } else { String::new() },
                // It came into a turn the owner had begun.
                InputOrigin::Cron if self.joined && !self.owner.is_empty() => self.owner = format!("{}\n{}", self.owner, input.owner),
                InputOrigin::Cron => self.owner = input.owner.clone(),
                _ => {}
            }
            owner_says(&self.req.session_key, &self.owner);
        }
        if let Some(g) = &mut self.guard {
            g.hear(&self.owner);
        }
    }

    /// What the talk is about, for the rules that hold only under a topic: the
    /// newest message, whoever wrote it, and the two before it ("Giá áo thun?",
    /// then "Còn áo khoác?"). A helper goes by its task and by the talk of the
    /// chat that asked for it.
    fn matter(&self) -> String {
        let chat = self.brief.as_ref().map(|b| b.matter.as_str());
        std::iter::once(self.asked.as_str()).chain(chat).chain(self.asked_before.iter().take(2).map(String::as_str)).collect::<Vec<_>>().join("\n")
    }

    /// Plan mode is the user's business: scheduled work in the chat goes on.
    fn plans(&self) -> bool {
        self.brief.is_none() && (self.joined || !self.req.input.as_ref().is_some_and(|i| is_scheduled(i.origin)))
    }

    /// A plan can be shown for a decision in this turn.
    fn presents(&self) -> bool {
        self.brief.is_none() && self.can_ask && self.offers("present_plan")
    }

    /// The model may call this tool in this turn, also one behind `tool_search`.
    fn offers(&self, name: &str) -> bool {
        self.tools.iter().chain(&self.deferred).any(|t| t.pointer("/function/name").and_then(Value::as_str) == Some(name))
    }

    /// The last checks before work counts as done: what the owner's rules want
    /// to have run, then the app's own check and the tests of the edited files.
    /// Returns what goes back to the model. `closing`: it has no rounds left, so
    /// only the rules' checks run, once, and the user hears how they went.
    /// `own`: the app's own check runs too (not while one of the model's own is
    /// at it, [`Turn::running_check`]).
    async fn last_checks(&self, edits: &mut crate::coding::verify::EditLog, record: &mut crate::coding::claims::Record, closing: bool, own: bool) -> Option<String> {
        use crate::coding::project_commands::{self, Belongs};
        use crate::coding::verify::{gate_for, Wanted, WantedCommand};
        let coding = &crate::config::CodingToolsConfig { verify: self.cfg.tools.coding.verify && own, ..self.cfg.tools.coding.clone() };
        let project = PathBuf::from(&self.req.scope.project_path);
        let proofs = self.proofs();
        let open = match &proofs {
            Some(p) => p.open_work().await,
            None => None,
        };
        if let Some(o) = &open {
            o.files.iter().for_each(|f| edits.found(f, o.since));
        }
        let files = edits.files();
        let changed = !files.is_empty() || open.is_some_and(|o| o.unseen);
        // Said once in a chat: the rule may be one for every folder there is.
        let said_once = |what: &str| crate::rules::once(format!("{}\n{}\n{what}", self.req.session_key, project.display()));
        let mut wanted = Wanted { last: closing, ..Default::default() };
        let mut seen = Vec::new();
        for (command, rule) in self.guard.as_ref().filter(|_| changed).map(|g| g.before_end(&files)).unwrap_or_default() {
            let (f, p, c) = (files.clone(), project.clone(), command.clone());
            if !command.is_empty() {
                match tokio::task::spawn_blocking(move || project_commands::belongs(&c, &f, &p)).await.unwrap_or(Belongs::To(vec![project.clone()])) {
                    Belongs::To(places) => {
                        for root in places {
                            // What the agent has just run itself is not run again.
                            match &proofs {
                                Some(p) if p.has_passed(&command, &root, &mut seen).await => edits.note_wanted(&command),
                                _ => wanted.commands.push(WantedCommand { command: command.clone(), root, tests: false }),
                            }
                        }
                    }
                    Belongs::Untouched => {}
                    Belongs::Nowhere if said_once(&command) => self.em.notice(&say!("`{command}` was not run: this project has no such command (rule: “{rule}”)", "Không chạy `{command}`: dự án này không có lệnh đó (quy tắc: “{rule}”)")).await,
                    Belongs::Nowhere => {}
                }
                continue;
            }
            if let Some(p) = &proofs {
                if p.has_passed("", &project, &mut seen).await {
                    edits.note_wanted("the tests");
                    continue;
                }
            }
            // Those that belong to the edited files run beside the app's own
            // check; else those next to them, else the project's.
            wanted.tests = true;
            if edits.has_related_tests() {
                continue;
            }
            let around = tokio::task::spawn_blocking(move || {
                let near = crate::coding::related_tests::loose(&f, &p);
                let whole = || if f.is_empty() { project_commands::tests(&p).map(|c| (p.clone(), c)) } else { project_commands::tests_around(&f, &p) };
                if near.is_empty() { whole().into_iter().collect() } else { near }
            });
            let around: Vec<(PathBuf, String)> = around.await.unwrap_or_default();
            if around.is_empty() && project_commands::has_programs(&files) && said_once("tests") {
                self.em.notice(&say!("No tests were run: none were found for the changed files (rule: “{rule}”)", "Không chạy test: không tìm thấy test nào cho những file đã sửa (quy tắc: “{rule}”)")).await;
            }
            wanted.commands.extend(around.into_iter().map(|(root, command)| WantedCommand { command, root, tests: true }));
        }
        if coding.verify && !closing && edits.has_edits() || wanted.tests || !wanted.commands.is_empty() {
            let host = CheckHost { t: self, passed: Default::default(), row: Default::default(), put_off: Default::default() };
            let back = gate_for(edits, &wanted, coding, &project, &host).await;
            let put_off = host.put_off.load(Ordering::SeqCst);
            let passed = host.passed.into_inner().unwrap();
            for (c, _) in &passed {
                record.built();
                record.command(c);
            }
            if let Some(p) = &proofs {
                p.ran(&passed).await;
            }
            // Stopped, sent back, or put off: the work is still open.
            if self.stopped() || back.is_some() || put_off {
                return back;
            }
        }
        if let Some(p) = &proofs {
            p.settled(self.state.exec_sessions.working_for(&self.req.session_key).await).await;
        }
        None
    }

    /// Edits whose check had to wait because a helper still changes files, or
    /// because a check of the model's own (`by`) still runs: the turn that gets
    /// the report goes on from there.
    async fn leave_unchecked(&self, edits: &crate::coding::verify::EditLog, by: Option<&LeftCheck>) {
        if self.brief.is_none() && self.cfg.tools.coding.verify && edits.has_edits() {
            let files = edits.open_files(&self.cfg.tools.coding, Path::new(&self.req.scope.project_path));
            if files.is_empty() {
                return;
            }
            match by {
                Some(l) => self.state.left_checks.lock().unwrap().entry(self.req.session_key.clone()).or_default().push(LeftCheck { files, ..l.clone() }),
                None => self.state.subagents.leave_edits(&self.req.session_key, files).await,
            }
        }
    }

    /// A check the model has started itself, of the files as they stand after
    /// `changes`, that still runs in the background. The app's own one beside it
    /// would mostly wait for it (Cargo lets one build in at a time), and the
    /// whole turn with it; and how it ends is reported.
    async fn running_check(&self, behind: &Behind, changes: u32) -> Option<LeftCheck> {
        let project = Path::new(&self.req.scope.project_path);
        for (id, (command, cwd, before, began)) in &behind.0 {
            if *before == changes && crate::workspaces::path_is_within(project, cwd) && crate::coding::verify::is_check_command(command) && self.state.exec_sessions.works(id).await {
                return Some(LeftCheck { id: id.clone(), command: command.clone(), cwd: cwd.clone(), began: *began, files: Vec::new() });
            }
        }
        None
    }

    /// 1 when a helper has changed files this turn does not know of yet: the one
    /// `report` is about, or any that is done. They count as changed from here on
    /// (`file_changes`), so a check begun before has not seen them.
    async fn helper_changes(&self, report: Option<&str>) -> u32 {
        self.state.subagents.changed_files(&self.req.session_key, report).await as u32
    }

    /// What the model has to know about plan mode now and the conversation does
    /// not say yet.
    async fn tell_plan_mode(&mut self) {
        if self.brief.is_some() {
            return;
        }
        let said = crate::plan_mode::said(&self.wire);
        let text = if self.plans() { crate::plan_mode::turn_note(&self.state, &self.req.session_key, self.presents(), said) } else { crate::plan_mode::scheduled_note(said) };
        if let Some(text) = text {
            self.tell(text).await;
        }
    }

    /// Makes the conversation shorter when it is getting too long for the
    /// model at `at` in the chain. `refused`: the provider did not take one of
    /// this size (first), and now it must not have more than that (second).
    async fn shrink(&mut self, at: usize, refused: Option<(usize, usize)>) {
        let mut rt = self.chain[at].clone();
        let must = refused.is_some();
        if let Some((size, _)) = refused {
            rt.context_window_tokens = rt.context_window_tokens.min(size as u32);
        }
        let b = context::budget(&rt);
        let (most, room) = refused.map_or((b.input, b.input * 9 / 10), |(_, most)| (most, most));
        let fixed = self.fixed(at);
        let size = self.size_for(at);
        if size <= b.condense_at && !must {
            return;
        }
        // Old tool work first, without a model. Every rewrite costs the
        // provider's cache, so it has to be worth it.
        if must || size > self.condensed_to + b.input / 8 {
            let mut shorter = self.wire.clone();
            // Where it is condensed is remembered: later turns send the same.
            let mut marks = self.archive.condensed.clone();
            if let Some(c) = crate::context_condense::condense_for(&mut shorter, self.meter.room(fixed, most), &mut marks) {
                let gain = c.before - c.after;
                if must || gain > (size / 12).max((b.input / 40).min(2_000)) {
                    context::drop_bound_reasoning(&mut shorter);
                    self.wire = shorter;
                    self.archive.condensed = marks;
                    context::remember_condensed(&self.state, &self.req.session_key, self.temporary_chat(), &self.archive.condensed).await;
                    self.meter.rewritten();
                    self.rules_near.0 = 0;
                    self.cuts += 1;
                    crate::tools::file_state::context_cut(self.reader());
                    self.em.notice(&say!("Condensed older tool steps ({} → {} tokens)", "Đã rút gọn các bước cũ ({} → {} token)", c.before, c.after)).await;
                }
            }
            self.condensed_to = self.size_for(at);
        }
        if self.size_for(at) > if must { most } else { b.compact_at } && self.compact_failures < MAX_COMPACT_FAILURES && !self.stopped() {
            self.compact(&rt, most, must).await;
        }
        if self.size_for(at) > most {
            let dropped = context::squeeze(&mut self.wire, fixed, room, &mut self.meter);
            if dropped > 0 {
                self.cuts += 1;
                self.condensed_to = 0;
                self.tell_plan_mode().await;
                self.tell_rules().await;
                crate::tools::file_state::context_cut(self.reader());
                self.em.notice(&say!("Left out {dropped} older messages to fit the model's context", "Đã bỏ {dropped} tin nhắn cũ để vừa ngữ cảnh của model")).await;
            }
        }
    }

    /// Makes a conversation shorter that the server has refused as too long or
    /// too heavy. `named`: it said how much it takes. Returns whether that is
    /// worth another try.
    async fn cut_down(&mut self, at: usize, named: bool) -> bool {
        for rt in &mut self.chain {
            model_limits::refresh(rt);
        }
        let (size, fixed) = (self.size_for(at), self.meter.scaled(self.fixed(at)));
        let words = size.saturating_sub(fixed);
        let mut most = size * 8 / 10;
        if named {
            most = most.min(context::budget(&self.chain[at]).input);
        } else {
            // The prompt and the tools stay as they are. When they are most of
            // it, half of the conversation is given up at a time, not all.
            most = most.max(size - words / 2);
        }
        self.shrink(at, Some((size, most))).await;
        self.size_for(at).saturating_sub(fixed) * 10 < words * 9
    }

    /// The conversation as it is sent: the rules' reminder stands behind every
    /// message somebody wrote. On the way to the model only, never in the
    /// history, and the same bytes in every request: where the owner changed
    /// the rules in this turn, what stood there before that was told keeps the
    /// reminder it was sent with.
    fn sent<'a>(&self, wire: &'a [Value]) -> std::borrow::Cow<'a, [Value]> {
        let now = self.guard.as_ref().and_then(|g| g.reminder.as_deref());
        let with = |part: &[Value], r: Option<&str>| r.map_or_else(|| part.to_vec(), |r| crate::rules::with_reminders(part, r));
        if now == self.reminder_at_top.as_deref() {
            return now.map_or_else(|| wire.into(), |r| crate::rules::with_reminders(wire, r).into());
        }
        let told = wire.iter().rposition(crate::rules::notes::tells_a_change).unwrap_or(wire.len());
        let (before, after) = wire.split_at(told);
        [with(before, self.reminder_at_top.as_deref()), with(after, now)].concat().into()
    }

    /// Lets the model replace the older part by a checkpoint.
    async fn compact(&mut self, rt: &ResolvedModelRuntime, input: usize, must: bool) {
        let keep = Keep::Tail(context::kept_tail(input));
        // `/compact` may have written one since this turn read the conversation:
        // nobody has to pay for another.
        let (_, stored) = context::load(&self.state, &self.req.session_key, self.temporary_chat()).await;
        let newer = stored.upto > self.archive.upto;
        if !newer && !context::can_compact(&self.state, &self.req.session_key, self.temporary_chat(), keep).await {
            self.compact_failures += 1;
            return;
        }
        if !newer {
            self.em.notice(&say!("Summing up the older part of the conversation", "Đang tóm tắt phần cũ của cuộc trò chuyện")).await;
        }
        let size = self.size();
        // By their words: condensing may have rewritten the messages around them.
        let kept: Vec<Value> = self
            .wire
            .iter()
            .filter(|m| {
                let text = m.get("content").and_then(Value::as_str).unwrap_or("");
                !(text.contains(crate::rules::REWRITE_MARK) || !text.trim().is_empty() && self.rejected.iter().any(|r| r.trim() == text.trim()))
            })
            .cloned()
            .collect();
        // As the requests before it had them: the provider has read all of it.
        let kept = self.sent(&kept);
        let done = if newer {
            Ok(Some(stored))
        } else {
            let c = Compact {
                session_key: &self.req.session_key,
                temporary: self.temporary_chat(),
                keep,
                live: (!must).then_some(Live { system: &self.system, tools: &self.tools, messages: &kept, size }),
                focus: "",
                cancel: self.cancel.clone(),
            };
            context::compact(&self.state, rt, c).await
        };
        match done {
            Ok(Some(archive)) => {
                let (history, _) = context::load(&self.state, &self.req.session_key, self.temporary_chat()).await;
                let mut notes = context::last_notes(&self.wire);
                crate::rules::notes::drop_old(&mut notes, self.guard.as_ref());
                let archive = archive.sent_to(&self.chain[0]);
                (self.wire, _) = so_far(history, &archive, self.guard.as_ref(), self.face, self.mind.as_deref());
                self.archive = archive;
                self.meter.rewritten();
                self.compact_failures = 0;
                self.cuts += 1;
                self.condensed_to = 0;
                crate::tools::file_state::context_cut(self.reader());
                // The list lives in the app, not in the messages.
                let open = self.open_todos();
                if !open.is_empty() {
                    self.tell(&format!("Your task list as it stands:\n{}", open.join("\n"))).await;
                }
                if let Some(path) = crate::plan_mode::accepted_plan(&self.state, &self.req.session_key) {
                    self.tell(&format!("The plan the user accepted is kept in {path}.")).await;
                }
                // What was told for this turn only is not in the history.
                for n in notes {
                    if !self.wire.contains(&n) {
                        self.wire.push(n);
                    }
                }
                self.tell_plan_mode().await;
                let voice = crate::tts::voice_note(&self.cfg.tts);
                if self.spoken && !self.wire.contains(&note(&voice)) {
                    self.tell(&voice).await;
                }
                self.tell_rules().await;
            }
            Ok(None) => self.compact_failures += 1,
            Err(e) => {
                self.compact_failures += 1;
                if !self.stopped() {
                    self.em.notice(&say!("The summary did not work out ({e})", "Tóm tắt không thành ({e})")).await;
                }
            }
        }
    }

    /// Reads the owner's rules again when a rule file, an approval or the
    /// settings changed since this turn read them: every check follows them
    /// from then on, also what the model has just asked for.
    async fn reread_rules(&mut self) {
        let project = PathBuf::from(&self.req.scope.project_path);
        let now = crate::rules::stamp(&project);
        if now == self.rules_seen {
            return;
        }
        let first = self.rules_seen.is_empty();
        self.rules_seen = now;
        let cfg = self.state.config.read().await.clone();
        // What a new text adds counts at once; only the owner takes a rule back
        // in the middle of a turn.
        let r = crate::rules::renewed(&cfg, self.guard.as_ref().filter(|_| !first), self.rules_local, &project);
        for n in &r.notices {
            self.em.notice(n).await;
        }
        self.guard = r.guard;
        let matter = self.matter();
        if let Some(g) = &mut self.guard {
            g.hear(&self.owner);
            g.asked(&matter);
        }
    }

    /// ... and tells the model of the change, where a note may stand: between
    /// two rounds. The system prompt stays as it was, for the provider's cache.
    async fn refresh_rules(&mut self) {
        self.reread_rules().await;
        let words = self.guard.as_ref().map(|g| g.prompt()).unwrap_or_default();
        if words == self.rules_known {
            return;
        }
        self.rules_known = words;
        let text = self.guard.as_ref().map_or_else(|| crate::rules::notes::TAKEN_BACK.into(), |g| g.news());
        self.tell(&text).await;
        self.rules_near.0 = self.size();
    }

    /// The rules once more at the end of the conversation, where what is read
    /// last weighs most: after it was made shorter. The note stays where it
    /// is, so the provider's cache holds. When the owner has changed the rules
    /// since the turn began, the prompt at the top has the old ones: that is
    /// said again as well.
    async fn tell_rules(&mut self) {
        let text = match self.guard.as_ref().filter(|g| g.holds()) {
            Some(g) if g.prompt() != self.rules_at_top => g.news(),
            Some(g) if g.broken.is_none() => g.note(),
            None if !self.rules_at_top.is_empty() => crate::rules::notes::TAKEN_BACK.into(),
            _ => String::new(),
        };
        if !text.is_empty() {
            self.tell(&text).await;
        }
        self.rules_near.0 = self.size();
    }

    /// After much work the rules only the model can keep are said again, a few
    /// times in a turn at most; those about files when such a file is first
    /// touched.
    async fn remind_rules(&mut self, files: &[PathBuf]) {
        /// Tokens that push the rules out of sight.
        const FAR: usize = 24_000;
        let Some(g) = self.guard.as_ref().filter(|g| !g.rules.is_empty()) else { return };
        let told = g.told();
        // The conversation says which of them it holds, from earlier turns too.
        if let Some((_, text)) = g.note_for(files, &g.told_in(&self.wire)) {
            self.tell(&text).await;
            return;
        }
        let size = self.size();
        if self.rules_near.0 == 0 {
            self.rules_near.0 = size;
        }
        if size > self.rules_near.0 + FAR && self.rules_near.1 < 3 && told {
            self.rules_near.1 += 1;
            self.tell_rules().await;
        }
    }

    /// Answers of this turn are held to the owner's rules before anyone sees
    /// them. A helper's report is not: the answer made of it is.
    fn checks_rules(&self) -> bool {
        self.brief.is_none() && self.guard.as_ref().is_some_and(|g| g.holds())
    }

    /// How an answer of this turn is shown while it is written.
    fn showing(&self) -> crate::rules::Show {
        match self.guard.as_ref().filter(|_| self.checks_rules()) {
            Some(g) if g.broken.is_some() => crate::rules::Show::Whole,
            Some(g) => {
                let outside = !crate::rules::in_app(&self.req.session_key);
                crate::rules::show(&g.rules, crate::rules::reply::Asked { now: &self.asked, before: &self.asked_before, outside }, outside)
            }
            None => crate::rules::Show::Free,
        }
    }

    fn open_todos(&self) -> Vec<String> {
        if self.req.temporary {
            return Vec::new();
        }
        crate::coding::todo::read(&self.state, &self.req.session_key).into_iter().filter(|t| t.status != "completed").map(|t| format!("- [{}] {}", t.status, t.content)).collect()
    }

    /// The task list has items, and all of them are done.
    fn list_is_done(&self) -> bool {
        let list = if self.req.temporary { Vec::new() } else { crate::coding::todo::read(&self.state, &self.req.session_key) };
        !list.is_empty() && list.iter().all(|t| t.status == "completed")
    }

    /// The answer is there, and the only item still open is the last one, which
    /// was being done: it is done with the answer. Models forget to say so, and
    /// to ask them took two requests. Whether there was one like that.
    async fn finish_last_todo(&mut self) -> bool {
        if self.req.temporary {
            return false;
        }
        let mut list = crate::coding::todo::read(&self.state, &self.req.session_key);
        let Some((last, before)) = list.split_last_mut() else { return false };
        if last.status != "in_progress" || before.is_empty() || before.iter().any(|t| t.status != "completed") {
            return false;
        }
        last.status = "completed".into();
        crate::coding::todo::write(&self.state, &self.req.session_key, &list);
        self.em.emit(crate::coding::todo::event(&list), true).await;
        self.tell("The last item of your task list counts as completed with this answer; the list needs no further call.").await;
        true
    }

    /// Asks the model, shortening the conversation when it turns out to be too
    /// long. `closing`: no more tools, only an answer. `quiet`: nothing of the
    /// reply is shown while it arrives. `files`: the user has just sent some.
    async fn ask(&mut self, closing: bool, quiet: bool, files: bool) -> Result<Reply, ProviderError> {
        let request_id = uuid::Uuid::new_v4().simple().to_string();
        self.em
            .emit(
                json!({ "event": "model_request", "turn_phase": "activity", "request_id": request_id, "run_id": self.run_id,
                        "sequence": self.sequence, "phase": "started" }),
                false,
            )
            .await;
        let stream_id = format!("s_{}_{}", self.sequence, uuid::Uuid::new_v4().simple());
        let r_stream_id = format!("r_{}_{}", self.sequence, uuid::Uuid::new_v4().simple());
        let mut tries = 0;
        // The size a server refused without saying how much it takes, and whose it is.
        let mut refused: Option<(usize, usize)> = None;
        let mut on_screen = OnScreen { signs: self.signs(), ..Default::default() };
        let (res, saw_text, saw_reasoning, passed) = loop {
            let size = self.size();
            let mut chain = self.chain.clone();
            for rt in &mut chain {
                model_limits::refresh(rt);
                context::fit_output(rt, size);
                rt.no_tool_calls = closing;
            }
            let (chunk_tx, mut chunk_rx) = mpsc::unbounded_channel::<StreamChunk>();
            let em = self.em.clone();
            let (sid, rsid) = (stream_id.clone(), r_stream_id.clone());
            // What the owner's rules let through while it is written; what it
            // holds back is shown when the answer is complete and right.
            let mut showing = self.showing();
            let mut screen = std::mem::take(&mut on_screen);
            let (ended, ended_well) = tokio::sync::oneshot::channel::<bool>();
            let fwd = tokio::spawn(async move {
                let (mut saw_text, mut saw_reasoning) = (false, false);
                let mut passed: Option<String> = matches!(showing, crate::rules::Show::Through(_)).then(String::new);
                // How long the model thought: from its first thought to its
                // first word (or the end of the reply).
                let (mut thought_from, mut thought_to) = (None::<Instant>, None::<Instant>);
                let mut filter = crate::mood::Filter::default();
                let mut reset = false;
                while let Some(chunk) = chunk_rx.recv().await {
                    let right_behind_reset = std::mem::take(&mut reset);
                    match chunk {
                        StreamChunk::Notice(t) => em.notice(&t).await,
                        _ if quiet => {}
                        StreamChunk::ReasoningDelta(t) => {
                            if right_behind_reset {
                                // Without a word about another try: what stood
                                // there as text was a thought (`Sieve`).
                                screen.replace_old(&em, &sid).await;
                            }
                            saw_reasoning = true;
                            thought_from.get_or_insert_with(Instant::now);
                            screen.thoughts.push_str(&t);
                            em.emit(json!({ "event": "reasoning_delta", "turn_phase": "reasoning", "stream_id": rsid, "text": t }), false).await;
                        }
                        StreamChunk::TextDelta(t) => {
                            if thought_from.is_some() {
                                thought_to.get_or_insert_with(Instant::now);
                            }
                            let pieces = through(&mut showing, filter.push(&t), &mut passed);
                            saw_text |= !pieces.is_empty();
                            screen.show(&em, &sid, pieces).await;
                        }
                        StreamChunk::Reset => {
                            reset = true;
                            // The thinking time starts again; whether a thought is
                            // kept is decided by the reply that comes through
                            // (Gemini Web resets at the end of every reply).
                            (thought_from, thought_to) = (None, None);
                            filter = crate::mood::Filter::default();
                            if let (crate::rules::Show::Through(f), Some(p)) = (&mut showing, &mut passed) {
                                f.restart();
                                p.clear();
                            }
                            screen.give_up(&em, &rsid).await;
                        }
                    }
                }
                // What is held back of a reply that broke off stays back: half a
                // mood, a sentence no rule has looked at.
                if ended_well.await.unwrap_or(false) {
                    let mut rest = through(&mut showing, filter.finish(), &mut passed);
                    if let (crate::rules::Show::Through(f), Some(p)) = (&mut showing, &mut passed) {
                        let end = f.finish();
                        p.push_str(&end);
                        if !end.is_empty() {
                            rest.push(crate::mood::Piece::Text(end));
                        }
                        if f.is_broken() {
                            // It stopped somewhere: that is not all there was.
                            passed = None;
                        }
                    }
                    saw_text |= !rest.is_empty();
                    screen.show(&em, &sid, rest).await;
                    // It says less than what stands there, or nothing at all.
                    screen.replace_old(&em, &sid).await;
                }
                let thought = thought_from.map(|from| thought_to.unwrap_or_else(Instant::now).duration_since(from));
                (saw_text, saw_reasoning, thought, passed, screen)
            });
            let res = call_for_turn(
                &self.state.http,
                &self.state.model_health,
                &chain,
                &self.cfg.agents.defaults.provider_retry_mode,
                &self.system,
                &self.sent(&self.wire),
                &self.tools,
                &self.deferred,
                self.signs().spoken,
                match tries {
                    0 if self.sequence == 0 => Begins::Turn,
                    0 if files => Begins::File,
                    _ => Begins::Nothing,
                },
                chunk_tx,
                self.cancel.clone(),
            )
            .await;
            let _ = ended.send(matches!(&res, Ok((r, _)) if r.broke_off.is_none()));
            let (saw_text, saw_reasoning, thought, passed, left) = fwd.await.unwrap_or_default();
            on_screen = left;
            if let Some(d) = thought {
                self.thought = d;
            }
            let mut err = match res {
                Err(e) if !self.stopped() => e,
                r => break (r, saw_text, saw_reasoning, passed),
            };
            let at = err.at.min(self.chain.len() - 1);
            let pictures = context::has_pictures(&self.wire);
            if err.kind == ErrorKind::TooLarge && !pictures {
                // Too heavy without a picture in it: the conversation is too long.
                err.kind = ErrorKind::Overflow;
            }
            if err.kind == ErrorKind::Overflow && err.limit.is_none() {
                refused = Some((at, self.size_for(at)));
            }
            tries += 1;
            let helped = tries <= 3
                && match err.kind {
                    ErrorKind::Overflow => self.cut_down(at, err.limit.is_some()).await,
                    // Usually the pictures. When they are not what is left to
                    // give up and the error does not speak of them, the words.
                    ErrorKind::TooLarge => {
                        self.meter.rewritten();
                        let about_pictures = ["image", "picture", "photo", "video", "pdf"].iter().any(|w| err.body.to_lowercase().contains(w));
                        let weight = context::pictures_weigh(&self.wire);
                        let lighter = context::lighten(&mut self.wire);
                        if lighter {
                            // The next message begins with less at once.
                            model_limits::learn_heavy(&self.chain[at], weight);
                        }
                        lighter || !about_pictures && self.cut_down(at, false).await
                    }
                    _ => false,
                };
            if !helped {
                break (Err(err), saw_text, saw_reasoning, passed);
            }
            self.book_lost(&err, None);
            on_screen.give_up(&self.em, &r_stream_id).await;
        };
        self.sequence += 1;
        // The rest of a long answer never came. Where somebody has read along that
        // is a request that failed: what stands on the screen stays. So it is for
        // a scheduled run, which is tried again, unless it would end there again.
        // Else nobody has a word of it yet, and what there is goes its way first
        // (`work`).
        let goes_out = self.unattended() && matches!(&res, Ok((r, _)) if r.broke_off.as_ref().is_some_and(ProviderError::ends_there));
        let failed = !goes_out && (quiet || !on_screen.text.is_empty() && self.is_read_along().await);
        let res = match res {
            Ok((LlmResponse { broke_off: Some(mut e), usage, spent, others, .. }, _)) if failed => {
                (e.spent, e.others) = (usage, others);
                e.spent.add(&spent);
                Err(e)
            }
            r => r,
        };
        match res {
            Ok((resp, used)) => {
                // Compared before the count becomes the new measure. Only with
                // what was sent: a model that takes no tools got none.
                let cut_warning = model_limits::cut_by_server(&self.chain[used], self.size_for(used), resp.usage.prompt_tokens);
                let before = self.meter.ratio();
                if cut_warning.is_none() {
                    self.meter.record(self.fixed(used), &self.wire, &resp.usage);
                }
                if let Some((at, size)) = refused.filter(|(at, _)| *at == used) {
                    // In the provider's own count, now that it is known.
                    self.learn_refused_size(at, (size as f32 * self.meter.ratio() / before) as usize);
                }
                Ok(Reply { resp, used, stream_id, r_stream_id, request_id, saw_text, saw_reasoning, cut_warning, passed, cues: Vec::new() })
            }
            Err(e) => {
                if let Some((at, size)) = refused.filter(|_| !self.stopped()) {
                    // The next turn begins shorter than this one ended, with a
                    // shorter prompt when that is what stands in the way.
                    self.learn_refused_size(at, size);
                }
                let OnScreen { text, thoughts, anew, .. } = on_screen;
                if !text.is_empty() {
                    let by = context::thinks_as(&self.chain[e.at.min(self.chain.len() - 1)]).filter(|_| anew.is_none() && !thoughts.is_empty());
                    self.unfinished = Some(Unfinished { stream_id, text, thoughts: by.map(|by| (by, thoughts)) });
                }
                let phase = if e.kind == ErrorKind::Cancelled || self.stopped() { "cancelled" } else { "failed" };
                self.em.emit(json!({ "event": "model_request", "turn_phase": "activity", "request_id": request_id, "run_id": self.run_id, "phase": phase }), false).await;
                Err(e)
            }
        }
    }

    /// A server that refuses a size without naming its limit: what it refused
    /// counts as its limit for a day. Else every later message would be refused
    /// once, and the conversation cut again.
    fn learn_refused_size(&mut self, at: usize, size: usize) {
        /// No model that can hold a conversation reads less.
        const LEAST: usize = 4_096;
        let size = size.max(LEAST);
        if size < self.chain[at].context_window_tokens as usize {
            model_limits::learn_window(&self.chain[at], size as u64);
            for rt in &mut self.chain {
                model_limits::refresh(rt);
            }
        }
    }

    /// What a rule sent back, put right by force: what is wrong goes, or the
    /// fallback stands in its place.
    async fn force(&self, draft: &str) -> String {
        use crate::rules::{names, reply};
        let Some(g) = &self.guard else { return draft.to_string() };
        let asked = reply::Asked { now: &self.asked, before: &self.asked_before, outside: !crate::rules::in_app(&self.req.session_key) };
        let wrong = reply::judge(draft, &g.rules, asked, crate::rules::Spot::Answer).wrong;
        let long = wrong.iter().all(|v| v.kind == crate::rules::Kind::Long);
        let wrong = names(&wrong);
        let f = reply::forced(draft, &g.rules, asked);
        let told = match &f.text {
            None => say!("The answer broke a rule and was replaced ({wrong})", "Câu trả lời trái quy tắc nên đã được thay ({wrong})"),
            Some(_) if f.shortened && long => say!("The answer was longer than a rule allows, so its end was left out ({wrong})", "Câu trả lời dài hơn mức quy tắc cho phép nên phần cuối đã bị lược bớt ({wrong})"),
            Some(_) if f.shortened => say!("What broke a rule was taken out of the answer ({wrong})", "Đã bỏ phần trái quy tắc khỏi câu trả lời ({wrong})"),
            Some(_) => say!("The answer is not quite as a rule wants it ({})", "Câu trả lời chưa đúng hẳn quy tắc ({})", names(&f.left)),
        };
        if f.text.is_none() || f.shortened || !f.left.is_empty() {
            self.em.notice(&told).await;
        }
        f.text.unwrap_or_else(|| g.fallback_text())
    }

    /// Whether somebody reads an answer of this turn while it is written: in the
    /// app, or in a chat channel that shows it as it comes.
    async fn is_read_along(&self) -> bool {
        if self.brief.is_some() {
            return false;
        }
        let channel = self.req.session_key.split(':').next().unwrap_or_default();
        self.em.record || self.state.channels.get(channel).await.is_some_and(|(c, _)| c.streaming())
    }

    /// The request ended before its reply did: the user stopped it, or it
    /// `failed`. What stands on the screen is this turn's answer then, there and
    /// in the conversation, so that "viết tiếp đi" has something to go on from.
    /// Returns it; `None` when nobody has read a word.
    async fn keep_unfinished(&mut self, failed: bool) -> Option<String> {
        let u = self.unfinished.take()?;
        let text = u.text.trim_end().to_string();
        if text.is_empty() || !self.is_read_along().await {
            return None;
        }
        // A loop is a good reason to press Stop. It stands on the screen, but a
        // model that reads it goes on with it.
        let good = crate::stream_text::before_it_repeats(&text).trim_end();
        let mut m = message("assistant", good.to_string());
        m.unseen = u.thoughts.map(|t| crate::db::Unseen { thoughts: Some(t), ..Default::default() });
        self.em.store_message(m).await;
        self.tell(if good.len() < text.len() { STUCK_ANSWER } else if failed { FAILED_ANSWER } else { STOPPED_ANSWER }).await;
        self.stop_told = !failed;
        if self.em.record || failed {
            // (A chat channel has the words already. After a Stop it gets nothing
            // more; else this ends the message it has been writing on.)
            self.em
                .emit(json!({ "event": "stream_end", "turn_phase": "answer", "stream_id": u.stream_id, "text": text, "resuming": true, "cut": true }), true)
                .await;
        }
        if failed {
            self.em.notice(&breaks_off_here()).await;
        }
        if !self.req.temporary {
            let preview: String = text.chars().take(120).collect();
            let _ = self.state.db.lock().unwrap().set_title_and_preview(&self.req.session_key, None, Some(&preview), now_ms());
        }
        Some(text)
    }

    /// An answer that went back and never came again (the request failed, or the
    /// user stopped it): it is shown without what was wrong in it, and kept.
    async fn show_draft(&mut self, draft: &str) -> String {
        if let Some(u) = self.unfinished.take() {
            self.em.emit(json!({ "event": "stream_reset", "stream_ids": [u.stream_id] }), false).await;
        }
        let text = self.force(draft).await;
        let shown = if self.unattended() { crate::automation::report(&text).unwrap_or("") } else { &text };
        if !shown.is_empty() {
            self.em.emit(json!({ "event": "message", "turn_phase": "answer", "text": shown }), true).await;
        }
        self.em.store_message(message("assistant", text.clone())).await;
        if !self.req.temporary {
            let preview: String = text.chars().take(120).collect();
            let _ = self.state.db.lock().unwrap().set_title_and_preview(&self.req.session_key, None, Some(&preview), now_ms());
        }
        text
    }

    /// Drafts the rules sent back, and what was said about them, leave the
    /// conversation once the answer stands: the history has none of them, so
    /// the next message would read everything behind them anew.
    fn drop_drafts(&mut self, drafts: &mut Vec<Value>) -> bool {
        let mut first = None;
        for d in drafts.drain(..) {
            if let Some(i) = self.wire.iter().rposition(|m| *m == d) {
                self.wire.remove(i);
                first = Some(first.map_or(i, |f: usize| f.min(i)));
            }
        }
        if let Some(i) = first {
            context::drop_bound_reasoning(&mut self.wire[i..]);
            self.meter.rewritten();
        }
        first.is_some()
    }

    /// Takes a question back that nobody has to read any more.
    fn take_back(&mut self, q: &Quiet) {
        if let Some(i) = self.wire.iter().rposition(|m| *m == q.note) {
            self.wire.remove(i);
            self.meter.rewritten();
        }
    }

    /// The question about a step that an answer only announces, when there is
    /// reason to ask it. `own`: the answer as the model wrote it, `shown`: as it
    /// is on screen. Not in chat channels and not in scheduled runs: whoever
    /// reads there gets one answer, and it counts as it stands.
    async fn step_question(&self, own: &str, shown: &str, worked: bool, ran: &std::collections::HashSet<String>) -> Option<Quiet> {
        use crate::coding::claims::{self, Promise};
        let chat = self.brief.as_ref().map_or(&self.req.session_key, |b| &b.session_key);
        let scheduled = !self.joined && self.req.input.as_ref().is_some_and(|i| is_scheduled(i.origin));
        // A model without tools can only talk about it.
        let only_talks = self.tools.is_empty() || model_limits::refused(&self.chain[0]).contains("tools");
        if !crate::rules::in_app(chat) || scheduled || only_talks || self.planning() {
            return None;
        }
        let a = claims::announced(own, worked)?;
        if !claims::holds(shown, &a.said) || !worked && claims::asks_for_words(&self.asked) {
            return None;
        }
        // Some tools do what is announced for later, or have just done it.
        let did = |tools: &[&str]| tools.iter().any(|t| ran.contains(*t));
        let kept = match a.what {
            Promise::Step => false,
            Promise::Tell => did(&["message", "send_session_message", "memory", "cron", "island"]),
            Promise::Later => !self.offers("cron") || did(&["cron", "island"]) || crate::cron_jobs::load_jobs(&self.cfg).iter().any(|j| j.enabled && j.session_key.as_ref() == Some(chat)),
        };
        // A goal goes on by itself, and so does what runs in the background.
        let goal = !self.req.temporary && goals::read_goal(&self.state, chat).is_some_and(|g| g.is_active());
        if kept || goal || self.background().await {
            return None;
        }
        Some(Quiet { note: note(&claims::step_question(&a, self.brief.is_some())), step: true })
    }

    /// An error as the user reads it.
    fn why(&self, e: &ProviderError) -> String {
        let rt = &self.chain[e.at.min(self.chain.len() - 1)];
        let label = crate::registry::find_provider_spec(&rt.provider_name).map(|s| s.label.to_string()).unwrap_or_else(|| rt.provider_name.clone());
        e.for_user(&label, &rt.model)
    }

    /// Books what a call used up that brought no reply. One that failed for good
    /// (`failed`: after this long) counts even when it used up nothing.
    fn book_lost(&mut self, e: &ProviderError, failed: Option<Duration>) {
        self.total.add(&e.spent);
        for (_, u) in &e.others {
            self.total.add(u);
        }
        if !self.books_usage() {
            return;
        }
        crate::runner::book(&self.state, self.source(), &self.chain, &e.others);
        if failed.is_some() || !e.spent.is_empty() {
            crate::runner::book_one(&self.state, self.source(), &self.chain[e.at.min(self.chain.len() - 1)], &e.spent, true, failed.unwrap_or_default());
        }
    }

    /// Books the usage of a reply and shows what was not shown yet.
    /// `hidden`: an answer the rules turned down, never shown.
    async fn publish(&mut self, r: &mut Reply, resuming: bool, took: Duration, hidden: bool) {
        let used = self.chain[r.used].clone();
        // Moods are events, not text: what is shown, stored and sent back has none.
        let (clean, mut cues) = crate::mood::strip(&r.resp.content);
        cues.splice(0..0, std::mem::take(&mut r.cues));
        if !cues.is_empty() {
            r.resp.content = clean;
            if !r.saw_text && !hidden {
                let signs = self.signs();
                emit_pieces(&self.em, &r.stream_id, cues.into_iter().filter(|c| signs.count(c)).map(crate::mood::Piece::Cue).collect()).await;
            }
        }
        // What was on screen of an answer that is not shown goes again.
        if hidden && r.saw_text {
            self.em.emit(json!({ "event": "stream_reset", "stream_ids": [r.stream_id] }), false).await;
        }
        let mut paid = r.resp.usage.clone();
        paid.add(&r.resp.spent);
        for (_, u) in &r.resp.others {
            self.total.add(u);
        }
        let u = &paid;
        self.total.prompt_tokens += u.prompt_tokens;
        self.total.completion_tokens += u.completion_tokens;
        self.total.cache_read_tokens += u.cache_read_tokens;
        self.total.cache_write_tokens += u.cache_write_tokens;
        // The size of the conversation is what the last request held.
        let mut ru = usage_json(&r.resp.usage);
        ru["context_tokens"] = json!(r.resp.usage.prompt_tokens);
        self.round_usages.push(ru.clone());
        if self.books_usage() {
            crate::runner::book(&self.state, self.source(), &self.chain, &r.resp.others);
            let _ = self.state.db.lock().unwrap().record_usage(
                &used.provider_name,
                &used.model,
                self.source(),
                u.prompt_tokens,
                u.completion_tokens,
                u.cache_read_tokens,
                u.cache_write_tokens,
                false,
                took.as_millis() as i64,
            );
        }
        if let Some(warning) = r.cut_warning.take() {
            self.em.notice(&warning).await;
        }
        if r.saw_reasoning && !r.resp.reasoning.is_empty() {
            let ms = std::mem::take(&mut self.thought).as_millis() as i64;
            self.em.emit(json!({ "event": "reasoning_end", "turn_phase": "reasoning", "stream_id": r.r_stream_id, "text": r.resp.reasoning, "ms": ms }), true).await;
        }
        // Of a scheduled run only the result is shown, if there is one.
        let shown = match self.unattended() {
            _ if hidden => "",
            true if resuming => "",
            true => crate::automation::report(&r.resp.content).unwrap_or(""),
            false => &r.resp.content,
        };
        if !shown.is_empty() {
            self.em
                .emit(
                    json!({ "event": "stream_end", "turn_phase": "answer", "stream_id": r.stream_id, "text": shown,
                            "resuming": resuming,
                            "response_sources": [{ "provider": used.provider_name, "model": used.model, "preset": used.preset_name }] }),
                    true,
                )
                .await;
        }
        self.em
            .emit(
                json!({ "event": "model_request", "turn_phase": "activity", "request_id": r.request_id, "run_id": self.run_id,
                        "sequence": self.sequence - 1, "phase": "completed", "request_usage": ru, "usage": usage_json(&self.total),
                        "context_window_tokens": used.context_window_tokens }),
                true,
            )
            .await;
    }

    fn worker<'a>(&'a self, prompt: &'a str) -> Worker<'a> {
        let b = self.brief.as_ref();
        Worker {
            state: &self.state,
            cfg: &self.cfg,
            scope: &self.req.scope,
            // A subagent works in the name of the chat that asked for it.
            session_key: b.map_or(&self.req.session_key, |b| &b.session_key),
            chat_id: b.map_or(&self.req.chat_id, |b| &b.chat_id),
            turn_id: b.map_or(&self.req.turn_id, |b| &b.turn_id),
            prompt,
            reader: self.reader(),
            tools: &self.tools,
            guard: self.guard.as_ref(),
            can_ask: self.can_ask,
            temporary: self.req.temporary && b.is_none(),
            wakes: b.is_none(),
            // At most a third of the request, in characters.
            round_chars: (context::input_budget(&self.chain[self.lead()]) * 4 / 3).clamp(12_000, 240_000),
        }
    }
}

/// The turn as the tool round sees it: events for the chat, and the tools that
/// belong to the loop.
struct TurnHost<'a> {
    em: &'a Emitter,
    hint_len: usize,
    brief: Option<&'a Brief>,
    can_ask: bool,
    /// See [`Turn::away`].
    away: std::sync::atomic::AtomicBool,
    /// The user talks: they look at no card, and the answer is the voice.
    spoken: bool,
    /// ... which also makes the sound they ask for (they want no file).
    aloud: bool,
    /// Plan mode counts for this turn, and whether it can show a plan.
    plans: bool,
    presents: bool,
    scope: &'a WorkspaceScope,
    cancel: &'a watch::Receiver<bool>,
    /// The tools this turn holds back, for `tool_search`.
    deferred: &'a [Value],
    /// The owner's rules, and what the chat has shown about its work.
    guard: Option<&'a crate::rules::Guard>,
    /// Whose rules they are (`Turn::rules_local`), when they were read, and
    /// what they are by now if that is something else.
    rules_local: bool,
    rules_seen: std::sync::Mutex<Vec<Option<std::time::SystemTime>>>,
    rules_now: std::sync::Mutex<Option<Arc<Option<crate::rules::Guard>>>>,
    proofs: Option<Proofs>,
    /// PUNI's own folder ([`Turn::proofs`]).
    workspace: &'a str,
    /// Calls the owner has to be asked about, found while they were judged.
    questions: std::sync::Mutex<Vec<(String, Question)>>,
    /// What the owner said last: a helper works under it too.
    owner: &'a str,
    /// See [`Turn::matter`].
    matter: String,
    /// When each call began, by its id.
    began: std::sync::Mutex<std::collections::HashMap<String, SystemTime>>,
}

impl TurnHost<'_> {
    /// The rules as they are by now, when they are others than at the
    /// beginning of the round.
    fn now(&self) -> Option<Arc<Option<crate::rules::Guard>>> {
        self.rules_now.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    fn held_to<'g>(&'g self, now: &'g Option<Arc<Option<crate::rules::Guard>>>) -> Option<&'g crate::rules::Guard> {
        now.as_ref().map_or(self.guard, |g| (**g).as_ref())
    }

    /// What the chat has shown about its work, as the rules ask for it by now:
    /// one that was saved during the round may be the first that wants a check.
    fn proof(&self) -> Option<Proofs> {
        let now = self.now();
        if now.is_none() {
            return self.proofs.clone();
        }
        let chat = self.brief.map_or(&self.em.session_key, |b| &b.session_key);
        Proofs::of(self.held_to(&now), chat, self.scope, self.workspace)
    }

    /// What a step shows: its name and first argument, or its name alone where
    /// that argument may be words nobody checked (a chat channel under rules,
    /// a text the rules refused, a forbidden phrase in it). Of a command or a
    /// file they stopped the owner sees which one it was.
    fn hint(&self, name: &str, args: &Value, refused: bool) -> String {
        let full = format_tool_hint(name, &args.to_string(), self.hint_len);
        let now = self.now();
        let Some(g) = self.held_to(&now) else { return full };
        let channel = !crate::rules::in_app(&self.em.session_key) && g.holds();
        let names_it = matches!(name, "exec" | "exec_session" | "git" | "run_cli_app" | "write_file" | "edit_file" | "read_file" | "list_dir" | "find_files" | "grep" | "web_fetch" | "web_search");
        if refused && !(names_it && crate::tools::redact::secrets(&full).is_empty()) || channel || !crate::rules::forbidden_in(&full, &g.rules_for(name, args)).is_empty() {
            return name.to_string();
        }
        full
    }

    /// A commit a rule wants checked first, in a project that has nothing to
    /// check it with: the owner decides, once for the chat if they like. Where
    /// nobody can be asked there is nothing to wait for.
    async fn unchecked_commit(&self, name: &str, args: &Value, q: Question) {
        let chat = self.brief.map_or(&self.em.session_key, |b| &b.session_key);
        if self.can_ask {
            let allowed = crate::coding::approval::allowed_in(&self.em.state, chat);
            if !q.remember.iter().any(|r| allowed.contains(r)) {
                self.questions.lock().unwrap().push((format!("{name} {args}"), q));
            }
        } else {
            self.em.notice(&say!("The commit goes ahead unchecked. {}", "Commit vẫn chạy dù chưa kiểm tra. {}", q.why)).await;
        }
    }
}

#[async_trait::async_trait]
impl Host for TurnHost<'_> {
    async fn started(&self, id: &str, name: &str, args: &Value) {
        self.em.tool_row(id, name, &self.hint(name, args, false), "running").await;
        if let Some(p) = self.proof() {
            p.begins(id, crate::rules::acts(&self.em.state, name, args)).await;
        }
        self.began.lock().unwrap().insert(id.to_string(), SystemTime::now());
    }

    async fn finished(&self, d: &Done) {
        if !d.file_edits.is_empty() {
            self.em.emit(json!({ "event": "file_edit", "turn_phase": "activity", "edits": d.file_edits }), true).await;
        }
        // What a helper's command has changed no event tells: its chat checks that too.
        if let Some(b) = self.brief.filter(|_| !d.touched.is_empty()) {
            self.em.state.subagents.touched(&b.task_id, &d.touched).await;
        }
        // Stopped before it ran, or something of it while it ran.
        let refused = !d.ran && d.output.starts_with(crate::rules::REFUSED) || !d.told.broke.is_empty();
        for n in &d.told.notices {
            self.em.notice(n).await;
        }
        self.em.tool_row(&d.id, &d.name, &self.hint(&d.name, &d.args, refused), if !d.is_error { "done" } else if refused { "stopped" } else { "error" }).await;
        if let Some(p) = self.proof() {
            p.ended(d, crate::rules::acts(&self.em.state, &d.name, &d.args), self.scope).await;
        }
    }

    async fn asks(&self, name: &str, args: &Value) -> Option<Question> {
        let key = format!("{name} {args}");
        let mut open = self.questions.lock().unwrap();
        let i = open.iter().position(|(k, _)| *k == key)?;
        Some(open.remove(i).1)
    }

    async fn own(&self, _id: &str, name: &str, args: &Value) -> Option<ToolExecutionResult> {
        match name {
            "tool_search" if !self.deferred.is_empty() => Some(crate::tools::tool_search_in(&self.em.state, self.deferred, args).await),
            "create_goal" | "update_goal" if !self.em.temporary => {
                let (out, is_error, changed) = goals::execute_tool(&self.em.state, &self.em.session_key, name, args);
                if changed {
                    let g = goals::read_goal(&self.em.state, &self.em.session_key);
                    goals::publish(&self.em.state, &self.em.chat_id, g.as_ref()).await;
                }
                Some(if is_error { ToolExecutionResult::error(out) } else { crate::tools::ok(out) })
            }
            // (The tool itself does not know this turn.)
            "send_session_message" => {
                set_asking(&self.em.session_key, self.can_ask);
                None
            }
            "ask_user" | "present_plan" if self.brief.is_none() && (!self.can_ask || name == "ask_user" && self.is_away()) => {
                Some(crate::tools::err("Nobody sits in front of this chat now. Decide it yourself: take the sensible choice and say in your answer which one."))
            }
            "ask_user" if self.brief.is_none() && self.spoken => Some(crate::tools::err("The user is talking with you and looks at no card. Ask your question aloud: write it as your answer, in one sentence.")),
            "text_to_speech" if self.aloud => Some(crate::tools::err("The user is talking with you: the words of your answer are the voice. Write what they want to hear in the answer itself, in full.")),
            "ask_user" | "present_plan" if self.brief.is_none() => {
                let (state, chat, cancel) = (&self.em.state, &self.em.chat_id, self.cancel.clone());
                let r = if name == "ask_user" { crate::ask_user::run(state, chat, args, cancel).await } else { crate::plan_mode::present(state, chat, args, cancel).await };
                if r.as_ref().is_ok_and(|told| told.starts_with(crate::ask_user::NOBODY_ANSWERED)) {
                    self.went_away();
                }
                Some(r.map_or_else(|e| crate::tools::err(&e), crate::tools::ok))
            }
            "spawn" if self.brief.is_none() => {
                let c = Spawn { session_key: &self.em.session_key, chat_id: &self.em.chat_id, turn_id: &self.em.turn_id, scope: self.scope, can_ask: self.can_ask, planning: self.planning(), plans: self.plans, owner: self.owner, matter: &self.matter, cancel: Some(self.cancel), args };
                Some(match self.em.state.subagents.spawn(&self.em.state, c).await {
                    Ok(report) => crate::tools::ok(report),
                    Err(e) if e.starts_with('[') => ToolExecutionResult::error(e),
                    Err(e) => crate::tools::err(&e),
                })
            }
            _ => None,
        }
    }

    /// Read again when a rule file, an approval or the settings changed: what
    /// the owner adds counts for the very next call.
    async fn rules(&self) -> Option<Arc<Option<crate::rules::Guard>>> {
        let project = PathBuf::from(&self.scope.project_path);
        let stamp = crate::rules::stamp(&project);
        let same = {
            let mut seen = self.rules_seen.lock().unwrap_or_else(|p| p.into_inner());
            std::mem::replace(&mut *seen, stamp.clone()) == stamp
        };
        if !same {
            let cfg = self.em.state.config.read().await.clone();
            let before = self.now();
            let r = crate::rules::renewed(&cfg, self.held_to(&before), self.rules_local, &project);
            for n in &r.notices {
                self.em.notice(n).await;
            }
            let mut g = r.guard;
            if let Some(g) = &mut g {
                g.hear(self.owner);
                g.asked(&self.matter);
            }
            *self.rules_now.lock().unwrap_or_else(|p| p.into_inner()) = Some(Arc::new(g));
        }
        self.now()
    }

    async fn vetoes(&self, calls: &[(&str, &Value)]) -> Vec<Option<String>> {
        let now = self.now();
        let Some(g) = self.held_to(&now) else { return Vec::new() };
        let state = &self.em.state;
        // The rules could not be read: nothing that acts runs.
        if let Some(e) = &g.broken {
            let found: Vec<Option<String>> = calls.iter().map(|(n, a)| crate::rules::acts(state, n, a).then(|| crate::rules::unchecked(&format!("the owner's rule file could not be read: {e}")))).collect();
            if found.iter().any(Option::is_some) {
                self.em.notice(&say!("A step was stopped: RULES.md could not be read", "Đã chặn một bước: không đọc được RULES.md")).await;
            }
            return found;
        }
        // A session message goes where `to` points: a channel's session
        // follows the channels' rules.
        let resolved: Vec<Value> = calls
            .iter()
            .map(|(n, a)| {
                let mut a = (*a).clone();
                if *n == "send_session_message" {
                    if let Some(key) = a.get("to").and_then(Value::as_str).and_then(|to| crate::tools::resolve_handle(state, to).ok()) {
                        a["session_key"] = json!(key);
                    }
                }
                a
            })
            .collect();
        let calls: Vec<(&str, &Value)> = calls.iter().zip(&resolved).map(|((n, _), a)| (*n, a)).collect();
        let calls = &calls[..];
        // What a rule forbids, found in code: nothing of it runs. Text sent
        // into a chat channel follows the channels' rules too.
        let mut found: Vec<Option<crate::rules::Violation>> = Vec::with_capacity(calls.len());
        let proofs = self.proof();
        for (n, a) in calls {
            let rules = g.rules_for(n, a);
            let mut stops = crate::rules::veto(&rules, n, a, self.scope);
            if let Some(p) = proofs.as_ref().filter(|_| stops.is_none()) {
                match p.commit(&rules, n, a, self.scope).await {
                    Some(proof::Verdict::Refused(v)) => stops = Some(v),
                    Some(proof::Verdict::Ask(q)) => self.unchecked_commit(n, a, q).await,
                    None => {}
                }
            }
            found.push(stops);
        }
        // Looking stays free of what is only told once more below.
        let blocked: Vec<crate::rules::Violation> = found.iter().flatten().cloned().collect();
        if !blocked.is_empty() {
            self.em.notice(&say!("A step was stopped because it breaks a rule ({})", "Đã chặn một bước vì trái quy tắc ({})", crate::rules::names(&blocked))).await;
        }
        found.iter_mut().map(|v| v.take().map(|v| crate::rules::refusal(&v))).collect()
    }

    fn is_away(&self) -> bool {
        self.away.load(Ordering::SeqCst)
    }

    fn went_away(&self) {
        self.away.store(true, Ordering::SeqCst);
    }

    fn screen(&self, name: &str, output: &str) -> Option<String> {
        // What tools print has gone through the same net on its way.
        let now = self.now();
        (name == "hook").then(|| crate::rules::withheld(&self.held_to(&now)?.rules, name, output, self.scope)).flatten()
    }

    fn refuses(&self, name: &str, args: &Value) -> Option<String> {
        match self.brief {
            Some(b) => b.agent.refuses(&self.em.state, name, args).or_else(|| {
                // Started before the user began to plan.
                let looks = crate::tools::reads_only(&self.em.state, name, args) || (name == "exec_session" && crate::plan_mode::only_waits(args));
                let held = b.plans && !b.agent.read_only && !looks && crate::plan_mode::is_on(&self.em.state, &b.session_key);
                held.then(|| crate::plan_mode::HELPER.to_string())
            }),
            // What only looks is fine, also the tools of MCP servers that say so.
            None if !self.planning() || crate::tools::reads_only(&self.em.state, name, args) => None,
            None => crate::plan_mode::refuses(name, args, self.scope, self.presents),
        }
    }
}

impl TurnHost<'_> {
    fn planning(&self) -> bool {
        self.plans && crate::plan_mode::is_on(&self.em.state, &self.em.session_key)
    }
}

/// What is told at the start of a turn although nobody asked: results that
/// came while nothing ran, files that changed since `reader` has read them
/// ([`Turn::reader`]: a helper that is asked again hears of them as well).
fn opening_note(state: &AppState, session_key: &str, reader: &str) -> Option<String> {
    let mut parts = state.take_notes(session_key);
    let changed = crate::tools::file_state::changed_elsewhere(reader);
    if !changed.is_empty() {
        let names: Vec<String> = changed.iter().take(20).map(|p| format!("- {}", crate::workspaces::clean_win_path(p))).collect();
        parts.push(format!("These files changed on disk since you read them. Read them again before you edit or quote them:\n{}", names.join("\n")));
    }
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

async fn run_turn_inner(state: Arc<AppState>, req: TurnRequest, cancel_rx: watch::Receiver<bool>) -> TurnResult {
    let chat_id = req.chat_id.clone();
    let em = Emitter {
        state: state.clone(),
        session_key: req.session_key.clone(),
        chat_id: chat_id.clone(),
        turn_id: req.turn_id.clone(),
        seq: Arc::new(AtomicI64::new(0)),
        temporary: req.temporary,
        record: req.record_events,
        task: None,
        starts: Default::default(),
    };
    state
        .send_to_chat(
            &chat_id,
            &json!({ "event": "goal_status", "chat_id": chat_id, "turn_id": req.turn_id, "status": "running",
                     "started_at": Utc::now().timestamp_millis() as f64 / 1000.0 }),
        )
        .await;

    let mut turn = begin(state, req, em, cancel_rx).await;
    let (outcome, final_text, failure) = work(&mut turn).await;
    finish(turn, outcome, final_text, failure).await
}

/// Runs a subagent: the same loop, with the brief's prompt, tools and limits,
/// on a conversation that lives in memory only. Returns the result and the
/// tokens it used.
pub async fn run_sub(state: Arc<AppState>, brief: Brief, task: String, cancel: watch::Receiver<bool>) -> (TurnResult, Value) {
    let cfg = state.config.read().await.clone();
    let id = brief.task_id.clone();
    let scope = state.resolve_session_scope("", &id).await;
    let req = TurnRequest {
        chat_id: id.clone(),
        session_key: format!("sub:{id}"),
        turn_id: brief.turn_id.clone(),
        input: Some(TurnInput::background(InputOrigin::Session, task.clone(), task)),
        scope,
        temporary: true,
        model_preset: None,
        record_events: true,
        goal_start_requested: false,
    };
    let em = Emitter {
        state: state.clone(),
        session_key: req.session_key.clone(),
        chat_id: id.clone(),
        turn_id: req.turn_id.clone(),
        seq: Arc::new(AtomicI64::new(0)),
        temporary: true,
        record: true,
        task: Some(id.clone()),
        starts: Default::default(),
    };
    let chat_preset = crate::chat_model::of_chat(&state, &brief.session_key);
    // A helper thinks as its chat does, as far as its model takes that level.
    let chat_effort = crate::effort::of_chat(&state, &brief.session_key);
    let mut chain = model_chain_for(&cfg, Some(brief.model.as_str()).filter(|m| !m.is_empty()).or(chat_preset.as_deref()), chat_effort.as_deref());
    for rt in &mut chain {
        model_limits::refresh(rt);
        rt.cache_key = format!("puni-{id}");
    }
    let primary = chain[0].clone();
    let mut tools = tool_definitions_for_scope(&state, &cfg, None).await;
    // What speaks for PUNI or outlives the task is the main agent's business.
    const NOT_FOR_HELPERS: &[&str] = &["message", "cron", "my", "send_session_message", "island", "text_to_speech", "memory", "spawn", "ui_theme", "crew"];
    tools.retain(|t| t.pointer("/function/name").and_then(Value::as_str).is_some_and(|n| !NOT_FOR_HELPERS.contains(&n) && brief.agent.allows(n)));
    // The rules of the chat the helper works for.
    let local_rules = crate::rules::in_app(&brief.session_key);
    let guard = crate::rules::Settings::load(&cfg).guard_for(local_rules, Some(Path::new(&req.scope.project_path)));
    without_tools(&mut tools, guard.as_ref());
    let rules_at_top = guard.as_ref().map(|g| g.prompt()).unwrap_or_default();
    let system = crate::prompt::for_agent(&cfg, &req.scope, &brief.agent, &crate::prompt::model_name(&primary), guard.is_some().then_some(rules_at_top.as_str()), guard.as_ref().and_then(|g| g.closed.as_deref()));
    let fixed = (context::estimate_tokens(&system), sizes(&tools));
    crate::tools::file_state::new_turn(&id);
    // One that is asked again goes on where it was, with its thoughts.
    let (history, archive) = context::load(&state, &req.session_key, Some(&id)).await;
    let mind = context::thinks_as(&primary);
    let archive = archive.sent_to(&primary);
    let (wire, call_ids) = so_far(history, &archive, guard.as_ref(), false, mind.as_deref());
    let mut t = Turn {
        meter: Meter::new(&chain[crate::runner::lead(&chain)]),
        wire,
        can_ask: brief.can_ask,
        away: false,
        joined: false,
        spoken: false,
        waiting: Vec::new(),
        owner: brief.owner.clone(),
        brief: Some(brief),
        state,
        cfg,
        em,
        chain,
        system,
        tools,
        fixed,
        archive,
        news: None,
        face: false,
        cancel,
        started: Instant::now(),
        run_id: uuid::Uuid::new_v4().simple().to_string(),
        sequence: 0,
        total: LlmUsage::default(),
        round_usages: Vec::new(),
        thought: Duration::ZERO,
        compact_failures: 0,
        condensed_to: 0,
        cuts: 0,
        mind,
        call_ids,
        reminder_at_top: guard.as_ref().and_then(|g| g.reminder.clone()),
        guard,
        rules_known: rules_at_top.clone(),
        rules_at_top,
        rules_seen: Vec::new(),
        rules_local: local_rules,
        rules_near: (0, 0),
        asked: String::new(),
        asked_before: Vec::new(),
        rejected: Vec::new(),
        unfinished: None,
        stop_told: false,
        reviewed: true,
        // A helper's tools are few already: all of them are offered.
        deferred: Vec::new(),
        req,
    };
    let (outcome, text, failure) = work(&mut t).await;
    (TurnResult { outcome: outcome.into(), text, failure }, usage_json(&t.total))
}

/// Tools that stand in front of `tool_search` in this chat: those `needed` now
/// and those an earlier turn needed (plan mode, a goal, `/crew`). They stay
/// there, so the list changes once and not with every turn.
pub(crate) fn in_front(state: &AppState, session_key: &str, needed: &[&'static str]) -> Vec<&'static str> {
    const KEY: &str = "tools_in_front";
    const ALL: [&str; 8] = ["present_plan", "create_goal", "update_goal", "ui_theme", "crew", "cron", "generate_image", "search_sessions"];
    let before = crate::plan_mode::read(state, session_key);
    let before: Vec<&str> = before.get(KEY).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    let all: Vec<&'static str> = ALL.into_iter().filter(|t| needed.contains(t) || before.contains(t)).collect();
    if all.len() > before.len() {
        crate::plan_mode::change(state, session_key, |m| {
            m.insert(KEY.into(), json!(all));
        });
    }
    all
}

/// Leaves out the tools the owner's rules turn off: what is not there cannot
/// be argued about (and [`crate::rules::veto`] stops a call by its name).
fn without_tools(tools: &mut Vec<Value>, guard: Option<&crate::rules::Guard>) {
    let off = guard.map(|g| g.tools_off()).unwrap_or_default();
    if !off.is_empty() {
        tools.retain(|t| t.pointer("/function/name").and_then(Value::as_str).is_none_or(|n| !crate::rules::is_off(&off, n)));
    }
}

/// Estimated tokens of tool definitions.
fn sizes(tools: &[Value]) -> usize {
    tools.iter().map(|t| context::estimate_tokens(&t.to_string())).sum()
}

/// A stored conversation as the next request has it, and the ids its calls have
/// used. What an earlier turn was told about rules that are others now is left out.
fn so_far(mut history: Vec<StoredMessage>, archive: &Archive, guard: Option<&crate::rules::Guard>, face: bool, mind: Option<&str>) -> (Vec<Value>, std::collections::HashSet<String>) {
    crate::rules::notes::leave_out_old(&mut history, guard);
    let ids = history.iter().filter_map(|m| m.tool_calls.as_ref()?.as_array()).flatten().filter_map(|c| c.get("id")?.as_str().map(str::to_string)).collect();
    (context::wire_from(&history, archive, face, mind), ids)
}

/// Model, history, prompt and tools of the turn.
async fn begin(state: Arc<AppState>, req: TurnRequest, em: Emitter, cancel: watch::Receiver<bool>) -> Turn {
    // Waits left over from a turn that ended some other way do not count here.
    let _ = take_waited(&req.chat_id);
    let cfg = state.config.read().await.clone();
    let mut first_turn = false;
    if !req.temporary {
        remember_project(&req.scope.project_path);
        let db = state.db.lock().unwrap();
        first_turn = !db.session_exists(&req.session_key);
        let _ = db.ensure_session(&req.session_key, Some(&req.scope), req.model_preset.as_deref());
    }
    // The model the user picked for this chat stays with it: its helpers, titles
    // and context view go by this. (Of a temporary chat it is kept in memory.)
    if let Some(p) = req.model_preset.as_deref().filter(|p| cfg.agents.defaults.model_presets.contains_key(*p)) {
        crate::chat_model::keep(&state, &req.session_key, p);
    }
    // (What was chosen before the chat had a row moves into it here.)
    let session_preset = crate::chat_model::of_chat(&state, &req.session_key);
    if !req.temporary {
        let db = state.db.lock().unwrap();
        if let Some(input) = req.input.as_ref().filter(|i| i.origin == InputOrigin::User) {
            let snippet = crate::sessions::short_name(&input.text, crate::titles::SNIPPET);
            // One row, not the whole list of sessions on every turn.
            let has_title = db.title_of(&req.session_key).map(|t| !t.trim().is_empty());
            let title = if has_title == Some(true) { None } else { Some(snippet.as_str()) };
            let _ = db.set_title_and_preview(&req.session_key, title, Some(&snippet), now_ms());
        }
    }
    // Whoever read the list of chats when the turn began did not find it there.
    if first_turn {
        state.broadcast_all(&json!({ "event": "sessions_changed" })).await;
    }
    // The chat's own thinking level (temporary chats too); read once per turn,
    // so a change counts from the next one.
    let chat_effort = crate::effort::of_chat(&state, &req.session_key);
    let mut chain = model_chain_for(&cfg, req.model_preset.as_deref().or(session_preset.as_deref()), chat_effort.as_deref());
    // What the model can take: asked, not guessed.
    model_limits::probe_local(&state.http, &chain[0]).await;
    let of_combo = chain.iter().take_while(|rt| !rt.combo.is_empty()).count().max(1);
    chain[..of_combo].iter().for_each(|rt| model_limits::learn_in_background(&state.http, rt));
    // One key for the whole install, not one per chat: the system prompt and
    // the tools are the same in every chat, so a new chat finds them cached
    // (OpenAI routes by key and prefix). It says nothing about the chat.
    let cache_key = format!("puni-{:016x}", crate::tools::file_state::hash(crate::config::data_dir().to_string_lossy().as_bytes()));
    for rt in &mut chain {
        model_limits::refresh(rt);
        rt.cache_key = cache_key.clone();
    }
    let primary = chain[0].clone();
    // Whose window all of it is fitted to.
    let measure = chain[crate::runner::lead(&chain)].clone();

    // Idle compaction: summarize old history once a session has been quiet for a while.
    if !req.temporary && cfg.agents.defaults.session_ttl_minutes > 0 {
        let last = state.db.lock().unwrap().get_messages(&req.session_key).ok().and_then(|m| m.last().map(|m| m.created_at_ms));
        let idle_ms = cfg.agents.defaults.session_ttl_minutes as i64 * 60_000;
        if last.is_some_and(|t| now_ms() - t > idle_ms) {
            let keep = Keep::Tail((context::input_budget(&measure) / 8).clamp(2_000, 12_000));
            // (Stop ends it with the turn, which then finds that it was stopped.)
            let c = Compact { session_key: &req.session_key, temporary: None, keep, live: None, focus: "", cancel: cancel.clone() };
            let _ = context::compact(&state, &measure, c).await;
        }
    }

    // A turn the end of a command has started goes on with the work: a file that
    // had to wait for that command is still to be written.
    if !req.input.as_ref().is_some_and(|i| matches!(i.origin, InputOrigin::Command | InputOrigin::Subagent)) {
        crate::tools::file_state::new_turn(&req.session_key);
    }
    let local = req.session_key.starts_with(crate::events::LOCAL_SESSION_PREFIX);
    // The mascot's feelings come from the model, in local chats.
    let face = crate::mood::active() && local;
    let voice = crate::tts::can_speak(&cfg.tts) && local;
    let origin = req.input.as_ref().map_or(InputOrigin::User, |i| i.origin);
    // A plan can also be finished after a helper has reported, or be spoken about.
    let planning = local && matches!(origin, InputOrigin::User | InputOrigin::Subagent | InputOrigin::Command) && req.chat_id != crate::island::chat_id() && crate::plan_mode::is_on(&state, &req.session_key);
    // The report of a command or a helper goes on with the user's own work, and
    // he may well sit there: what he wants to be asked about is asked. Not in
    // scheduled work, nor for what another chat sends of its own accord (what
    // comes back from one: `Turn::accept`).
    let can_ask = local && matches!(origin, InputOrigin::User | InputOrigin::Subagent | InputOrigin::Command);
    let temp = req.temporary.then_some(req.chat_id.as_str());
    let (mut history, archive) = context::load(&state, &req.session_key, temp).await;
    for m in &history {
        crate::workspaces::allow_reading(m.media.as_deref().unwrap_or_default());
    }
    // The memory is the owner's. Where several people read the answers nothing of
    // it is told, and nobody there puts anything into it.
    let company = company(&state, &cfg, &req.session_key);
    if company == Company::Group {
        crate::memory::known::leave_out(&mut history);
    }
    // (Not the reports of helpers and commands, not what a job or a trigger
    // brought: nobody asked for anything there.)
    let typed = |t: &str| !context::automatic(t) && !["[Scheduled task \"", "[Local trigger '"].iter().any(|b| t.starts_with(b));
    // (Without the name a message of a group is stored with: a rule about prices
    // does not begin to hold because somebody is called Gia Bao.)
    let said = |text: &str| if company == Company::Group { crate::channels::relay::unsigned(text).to_string() } else { text.to_string() };
    let mut asked = history.iter().rev().filter(|m| m.role == "user" && typed(m.content.trim_start())).map(|m| said(&m.content));
    let (asked, asked_before) = (asked.next().unwrap_or_default(), asked.take(ASKED_BEFORE).collect());

    let mut tools = tool_definitions_for_scope(&state, &cfg, Some(&req.scope)).await;
    if company == Company::Group {
        tools.retain(|t| t.pointer("/function/name").and_then(Value::as_str) != Some("memory"));
    }
    if !req.temporary {
        tools.extend(goals::tool_definitions());
    }
    // In every turn of a chat somebody can sit in front of, also when nobody
    // does now: a list of tools that changes costs the provider's cache of the
    // whole chat. What does not fit a turn says so when it is called.
    let asks = crate::ask_user::offered(&req.session_key);
    if asks {
        tools.extend([crate::ask_user::tool_definition(), crate::plan_mode::tool_definition()]);
    }
    let goal = if req.temporary { None } else { goals::read_goal(&state, &req.session_key) };
    // The owner's rules for a chat of the app or of a channel, and those of
    // the project it works in, once the owner approved them.
    let owner_rules = crate::rules::Settings::load(&cfg);
    let guard = owner_rules.guard_for(crate::rules::in_app(&req.session_key), Some(Path::new(&req.scope.project_path)));
    if let Some(e) = owner_rules.file_error.as_deref().filter(|e| owner_rules.enabled && crate::rules::once(format!("{}\n{e}", req.session_key))) {
        em.notice(&if owner_rules.unreadable {
            say!("RULES.md could not be read ({e}): until it can, no step that acts runs and no answer is shown", "Không đọc được RULES.md ({e}): cho tới khi đọc được, không bước nào được chạy và không câu trả lời nào được hiện")
        } else {
            say!("RULES.md could not be read ({e}); the rules as read before still count", "Không đọc được RULES.md ({e}); các quy tắc đọc được lần trước vẫn có hiệu lực")
        })
        .await;
    }
    // A line of RULES.md that does nothing where it stands: said once.
    if local && owner_rules.enabled && origin == InputOrigin::User {
        if let Some(w) = crate::rules::warning() {
            em.notice(&format!("RULES.md: {w}")).await;
        }
    }
    if let Some(f) = crate::rules::project_files(Path::new(&req.scope.project_path)).into_iter().find(|f| !f.trusted) {
        if crate::rules::first_mention(&req.session_key, &f) {
            let how = say!("approve it in Settings → Rules to make it count", "vào Cài đặt → Quy tắc để duyệt thì nó mới có hiệu lực");
            let what = if f.changed { say!("changed since it was approved", "đã thay đổi sau khi được duyệt") } else { say!("is not approved yet", "chưa được duyệt") };
            em.notice(&format!("{} {} {what}; {how}.", say!("The rule file", "Tệp quy tắc"), f.path.display())).await;
        }
    }
    let rules_at_top = guard.as_ref().map(|g| g.prompt()).unwrap_or_default();
    let mind = context::thinks_as(&primary);
    // What changes in the memory is told behind the chat, not in front of it.
    let (memory, news) = if req.temporary {
        (None, None)
    } else if company == Company::Group {
        (Some(Memory::Group), None)
    } else {
        let now = crate::memory::prompt_block(Path::new(&cfg.agents.defaults.workspace));
        let (shown, news) = crate::memory::known::for_chat(&state.memory_known, &req.session_key, now, (archive.upto, history.len()), &crate::memory::known::own_calls(&history));
        (Some(if company == Company::Person { Memory::Shared(shown) } else { Memory::Known(shown) }), news)
    };
    let new_chat = history.is_empty() && archive.upto == 0;
    let archive = archive.sent_to(&primary);
    let (wire, call_ids) = so_far(history, &archive, guard.as_ref(), face, mind.as_deref());
    without_tools(&mut tools, guard.as_ref());
    let mut needed: Vec<&'static str> = Vec::new();
    if planning {
        needed.push("present_plan");
    }
    if req.goal_start_requested || goal.as_ref().is_some_and(Goal::is_active) {
        needed.extend(["create_goal", "update_goal"]);
    }
    // `/theme` and `/crew` begin their request like this.
    let begins = |tag: &str| req.input.as_ref().is_some_and(|i| [i.text.as_str(), i.model_text.as_deref().unwrap_or("")].iter().any(|t| t.trim_start().starts_with(tag)));
    needed.extend([("[Theme]", "ui_theme"), ("[Crew]", "crew")].into_iter().filter(|(tag, _)| begins(tag)).map(|(_, tool)| tool));
    if new_chat && origin == InputOrigin::User {
        needed.extend(req.input.as_ref().map(|i| crate::thrift::asked_for(&i.text)).unwrap_or_default());
    }
    let must = in_front(&state, &req.session_key, &needed);
    let opts = crate::prompt::Options {
        include_memory: !req.temporary,
        memory,
        // Scheduled work has its own task, which a note says: a prompt with and
        // without the goal would have the whole chat read anew each time.
        goal_guidance: goals::runtime_guidance(goal.as_ref(), req.goal_start_requested),
        face,
        voice,
        can_ask: asks,
        mcp: crate::prompt::mcp_note(&state).await,
        model: crate::prompt::model_name(&primary),
        lean: None,
        // (Also what the first message asks for: it no longer waits behind
        // tool_search, so the short prompt of a small window has to keep it.)
        must: must.clone(),
        rules: guard.is_some().then(|| rules_at_top.clone()),
        closed: guard.as_ref().and_then(|g| g.closed.clone()),
    };
    let input = context::input_budget(&measure);
    // What every request carries; the rest waits behind tool_search.
    let mcp_held = crate::tools::mcp_deferred(&state).await;
    let mut offer = crate::tools::offer(tools, crate::tools::is_code_project(&req.scope.project_path), &must, mcp_held);
    // MCP tools behind tool_search run as themselves, called by name or through call_tool.
    if mcp_held {
        offer.deferred.extend(state.mcp.openai_tool_definitions().await);
        without_tools(&mut offer.deferred, guard.as_ref());
    }
    let crate::prompt::Fixed { parts, tools, tokens } = crate::prompt::fit(&cfg, &req.scope, opts, offer.core, input);
    let system = crate::prompt::join(&parts);
    let of_tools = sizes(&tools);

    Turn {
        meter: Meter::new(&measure),
        brief: None,
        state,
        cfg,
        em,
        chain,
        system,
        tools,
        fixed: (tokens.saturating_sub(of_tools), of_tools),
        wire,
        archive,
        news,
        face,
        can_ask,
        away: false,
        joined: false,
        spoken: false,
        waiting: Vec::new(),
        cancel,
        started: Instant::now(),
        run_id: uuid::Uuid::new_v4().simple().to_string(),
        sequence: 0,
        total: LlmUsage::default(),
        round_usages: Vec::new(),
        thought: Duration::ZERO,
        compact_failures: 0,
        condensed_to: 0,
        cuts: 0,
        mind,
        call_ids,
        reminder_at_top: guard.as_ref().and_then(|g| g.reminder.clone()),
        guard,
        rules_known: rules_at_top.clone(),
        rules_at_top,
        rules_seen: Vec::new(),
        rules_local: crate::rules::in_app(&req.session_key),
        rules_near: (0, 0),
        asked,
        asked_before,
        owner: if matches!(req.input.as_ref().map(|i| i.origin), None | Some(InputOrigin::Subagent | InputOrigin::Command)) { owner_said(&req.session_key) } else { String::new() },
        rejected: Vec::new(),
        unfinished: None,
        stop_told: false,
        reviewed: true,
        deferred: offer.deferred,
        req,
    }
}

/// The loop: ask, run tools, ask again, until there is nothing left to do.
/// Returns the outcome, the last answer and the error, if it failed.
async fn work(t: &mut Turn) -> (&'static str, String, Option<String>) {
    let mut final_text = String::new();
    if let Some(text) = opening_note(&t.state, &t.req.session_key, t.reader()) {
        if let Some(p) = t.proofs() {
            p.told(&text).await;
        }
        t.tell(&text).await;
    }
    match t.req.input.clone() {
        Some(input) => {
            t.accept(&input).await;
        }
        None => {
            t.em.notice(&say!("Resuming the interrupted turn", "Đang làm tiếp lượt bị ngắt")).await;
            t.wake_held().await;
            t.tell("The previous turn was interrupted before it was finished. Go on from where it stopped; do not repeat what has succeeded already.").await;
            t.tell_plan_mode().await;
        }
    }
    if let Some(n) = t.news.take() {
        t.tell(&n).await;
    }
    let prompt = t.req.input.as_ref().map(|i| i.text.clone()).unwrap_or_default();

    // A limit written into an agent's definition is meant as it stands; the
    // general one grows with the work.
    let own_limit = t.brief.as_ref().and_then(|b| b.agent.max_rounds);
    let mut ledger = Ledger::new(own_limit.unwrap_or(t.cfg.agents.defaults.max_tool_iterations), own_limit.is_some());
    let coding = t.cfg.tools.coding.clone();
    let mut edits = crate::coding::verify::EditLog::default();
    let mut force_answer: Option<String> = None;
    // What was found when the work went in circles, while that forces an answer.
    let mut circling: Option<String> = None;
    let mut todos_written = false;
    let mut todo_poked = false;
    // A step of the last round has failed; something was done since the list
    // was written last; and the app has ticked its last item off.
    let (mut failed_last, mut done_since_list, mut ticked) = (false, false, false);
    // Something else has come up since then: an answer may be about that alone.
    let mut aside = false;
    let mut record = crate::coding::claims::Record::default();
    let mut claim_poked = false;
    // An answer that only announced the next step is asked about once; which
    // tools have run (some do what was announced), and whether any did since
    // the user wrote last.
    let mut asked_step = false;
    let mut ran: std::collections::HashSet<String> = Default::default();
    let mut worked = false;
    // What a helper had reported when it was asked about such a step.
    let mut first_report: Option<String> = None;
    // The question whether everything is done: asked once, and only for work
    // that was large enough to forget a part of it.
    let mut asked_if_done = false;
    // Steps the owner's rules stopped: a model that keeps looking for another
    // way around a rule is made to answer instead.
    let mut refusals = Refusals::default();
    // A last answer is written again: still without tools.
    let mut closed = false;
    let mut quiet: Option<Quiet> = None;
    let (mut rounds, mut file_changes) = (0u32, 0u32);
    let mut log = goals::WorkLog::default();
    let mut behind = Behind::default();
    // (What helpers have changed before this turn is no change in it.)
    t.helper_changes(None).await;
    if let Some(input) = t.req.input.clone().filter(|i| i.origin == InputOrigin::Command) {
        behind.heard(&t.state, &t.req.session_key, &input, 0, &mut record, &mut edits, &mut log);
    }
    // The model's own check that still runs over what it has edited.
    let mut checked_by: Option<LeftCheck> = None;
    // What was asked for: behind a command stands a longer text than was typed.
    let request_text = t.req.input.as_ref().map(|i| i.model_text.clone().unwrap_or_else(|| i.text.clone())).unwrap_or_default();
    log.input(true, &request_text);
    // Answers sent back because they broke one of the owner's rules, in a row;
    // the last of them, and what stands of it in the conversation.
    let mut rewrites = 0u32;
    let mut draft: Option<String> = None;
    let mut drafts: Vec<Value> = Vec::new();
    // An answer was shown, and only the app has said something since; and the
    // last step has sent words or a file to this very chat.
    let mut answered = false;
    let mut spoken_for = false;
    // The last reply was the whole answer, with notes beside it (`thrift`): the
    // turn ends as behind any other, without asking the model once more.
    let mut wrapped = false;
    // How many inputs this turn has read, and whether the first was the user's.
    let mut inputs = t.req.input.is_some() as u32;
    let by_user = t.req.input.as_ref().is_some_and(|i| i.origin == InputOrigin::User);

    loop {
        if t.stopped() {
            return ("cancelled", final_text, None);
        }
        t.refresh_rules().await;
        // Messages sent while we were working are read before the next model call.
        let arrived = take_pending(&t.state, &t.req.chat_id);
        if let Some(q) = quiet.take_if(|_| !arrived.is_empty()) {
            // Not asked yet, and now something else is to be answered, in the open.
            t.take_back(&q);
            *(if q.step { &mut asked_step } else { &mut asked_if_done }) = false;
        }
        let files = arrived.iter().any(|i| i.origin == InputOrigin::User && !i.attachments.is_empty());
        for input in arrived {
            (answered, wrapped, spoken_for) = (false, false, false);
            aside = true;
            inputs += 1;
            worked &= input.origin != InputOrigin::User;
            // The user says something new: the model may act on it, and knows what
            // has led nowhere. (The report of a command does not lift that, or one
            // that starts them again and again would never end.)
            if input.origin == InputOrigin::User && force_answer.take().is_some() {
                if let Some(found) = circling.take() {
                    t.tell(crate::coding::progress::finding(&found)).await;
                }
            }
            t.accept(&input).await;
            log.input(input.origin == InputOrigin::User, &input.text);
            if input.origin == InputOrigin::Command {
                behind.heard(&t.state, &t.req.session_key, &input, file_changes, &mut record, &mut edits, &mut log);
            }
            if input.origin == InputOrigin::Subagent {
                file_changes += t.helper_changes(input.model_text.as_deref()).await;
            }
            ledger.new_input();
        }
        let ended = std::mem::take(&mut wrapped);
        let cuts = t.cuts;
        if !ended {
            t.shrink(t.lead(), None).await;
        }

        let again = std::mem::take(&mut closed);
        let closing = !ended && (again || ledger.rounds_left() == 0 || force_answer.is_some());
        if closing && !again {
            circling = None;
            let text = force_answer.take().unwrap_or_else(|| format!(
                "You have used the {} tool rounds this request may have. Do not call tools any more. {}",
                ledger.used(),
                if t.brief.is_some() { "Write your report now from what you know, and say what is missing in it." } else { "Say what is finished, what is left, and how to go on." }
            ));
            t.wire.push(note(&text));
        }

        // --- model call ---
        let asked = Instant::now();
        let was_quiet = quiet.take();
        let spoke = std::mem::take(&mut spoken_for);
        t.chain.iter_mut().for_each(|rt| rt.may_be_silent = spoke);
        let reply = if ended { Ok(Reply::none()) } else { t.ask(closing, was_quiet.is_some() || t.unattended(), files).await };
        let mut r = match reply {
            Ok(r) => r,
            Err(e) if e.kind == ErrorKind::Cancelled || t.stopped() => {
                t.book_lost(&e, None);
                // Who does not want to wait for the better one keeps this one.
                if let Some(d) = draft.take() {
                    final_text = t.show_draft(&d).await;
                } else if let Some(said) = t.keep_unfinished(false).await {
                    final_text = said;
                }
                return ("cancelled", final_text, None);
            }
            Err(e) => {
                t.book_lost(&e, Some(asked.elapsed()));
                if was_quiet.is_some() {
                    // It was only to make sure: the answer is there already.
                    t.leave_unchecked(&edits, checked_by.as_ref()).await;
                    return ("completed", final_text, None);
                }
                let text = t.why(&e);
                // The answer is there, only putting it right has failed: it is
                // shown without what was wrong in it.
                if let Some(d) = draft.take() {
                    t.em.notice(&text).await;
                    let text = t.show_draft(&d).await;
                    t.leave_unchecked(&edits, checked_by.as_ref()).await;
                    return ("completed", text, None);
                }
                // Words that are there already stay, with the error below them.
                if let Some(said) = t.keep_unfinished(true).await {
                    final_text = said;
                }
                // A scheduled run is tried again; `cron_run` tells the user when that is
                // no use, and `automation` when the heartbeat fails.
                if !t.unattended() {
                    t.em.emit(json!({ "event": "message", "turn_phase": "answer", "text": text, "render_as": "text" }), true).await;
                }
                return ("failed", final_text, Some(text));
            }
        };
        let took = asked.elapsed();
        // The owner may have changed them while the model thought.
        t.reread_rules().await;
        if t.cuts != cuts {
            // What was read before is gone: reading it again is no circle.
            ledger.forgot();
        }
        t.fresh_ids(&mut r.resp.tool_calls);
        let prepared = turn_tools::prepare(&t.tools, &t.deferred, &mut r.resp.tool_calls, r.resp.finish_reason == "length");
        let has_tools = !r.resp.tool_calls.is_empty() && !closing;
        // "OK", or the same answer once more: the one given before stands, and
        // the question goes with its answer. (A model with a face begins that
        // with a mood as well: "[mood: calm] OK".)
        let stands = was_quiet.is_some() && !has_tools && {
            let said = crate::mood::strip(&r.resp.content).0;
            crate::coding::claims::stands(&said) || crate::coding::claims::says_again(&said, &final_text)
        };
        if let Some(q) = &was_quiet {
            if stands {
                r.resp.content.clear();
                r.saw_reasoning = false;
                t.take_back(q);
            } else {
                t.em.keep_note(q.note["content"].as_str().unwrap_or("")).await;
            }
        }
        // The second try of an answer that went back brought nothing, or no more
        // than "OK": then the first one is put right by force.
        let last_try = !has_tools && !stands && draft.as_ref().is_some_and(|d| {
            let said = crate::mood::strip(&r.resp.content).0;
            let n = said.trim().chars().count();
            n == 0 || n < 60 && n * 4 < d.chars().count() && crate::coding::claims::stands(&said)
        });
        if last_try {
            r.resp.content = draft.take().unwrap_or_default();
        } else if has_tools {
            draft = None;
        }
        // Nothing to add to an answer that was shown already, or the same one once
        // more: that one stands. (A model that says nothing then has not failed.)
        let signs = t.signs();
        let nothing = answered && !stands && !has_tools && !last_try && {
            let (said, cues) = crate::mood::strip(&r.resp.content);
            let n = said.trim().chars().count();
            !cues.iter().any(|c| signs.is_answer(c)) && (n == 0 || n < 60 && crate::coding::claims::stands(&said) || crate::coding::claims::says_again(&said, &final_text))
        };
        if nothing {
            r.resp.content.clear();
            if std::mem::take(&mut r.saw_text) {
                t.em.emit(json!({ "event": "stream_reset", "stream_ids": [r.stream_id] }), false).await;
            }
        }
        let stands = stands || nothing;
        answered &= !has_tools;
        // As the model wrote it: the rules may put an ending behind it.
        let own = if has_tools || stands { String::new() } else { crate::mood::strip(&r.resp.content).0 };
        // The owner's rules: code puts an answer right, the model writes again
        // what code cannot, and what is wrong after that is forced.
        if t.checks_rules() && !stands && !r.resp.content.trim().is_empty() {
            use crate::rules::{reply, Spot};
            let (clean, cues) = crate::mood::strip(&r.resp.content);
            (r.resp.content, r.cues) = (clean, cues);
            // A run nobody watches may end with nothing to tell (`NO_REPLY`):
            // that is no answer, and an opening in front of it would make it
            // one. What a longer report says is looked at without the mark.
            let silent = !has_tools && t.unattended() && match crate::automation::report(&r.resp.content).map(str::to_string) {
                Some(told) => {
                    r.resp.content = told;
                    false
                }
                None => true,
            };
            let g = t.guard.clone().expect("checked above");
            let (now, before) = (t.asked.clone(), t.asked_before.clone());
            let asked = reply::Asked { now: &now, before: &before, outside: !crate::rules::in_app(&t.req.session_key) };
            if silent || r.resp.content.trim().is_empty() {
                // Nothing is said: "[wait]" is a sign, not an answer.
            } else if let Some(e) = &g.broken {
                // Rules that cannot be read never count as none.
                r.resp.content = if has_tools { String::new() } else { g.fallback_text() };
                if !has_tools {
                    t.em.notice(&say!("RULES.md could not be read ({e}), so the answer was not shown", "Không đọc được RULES.md ({e}) nên câu trả lời không được hiện")).await;
                }
            } else if has_tools {
                // Words next to tool calls: put right, or as they were let
                // through, and gone when something is left in them that must
                // never be written. In a chat channel they would be sent as a
                // message of their own, which no rule about answers has looked
                // at: while there is one, none are.
                let j = reply::judge(&r.resp.content, &g.rules, asked, Spot::Aside);
                let dropped = !j.wrong.is_empty() || asked.outside && !matches!(t.showing(), crate::rules::Show::Free);
                r.resp.content = if dropped { String::new() } else { r.passed.clone().filter(|_| r.saw_text).map(|p| reply::hiding(&p, &g.rules, asked, Spot::Aside)).unwrap_or(j.text) };
                if dropped && r.saw_text {
                    t.em.emit(json!({ "event": "stream_reset", "stream_ids": [r.stream_id] }), false).await;
                }
            } else {
                let j = reply::judge(&r.resp.content, &g.rules, asked, Spot::Answer);
                if j.wrong.is_empty() {
                    rewrites = 0;
                    r.resp.content = j.text;
                } else if rewrites < g.max_rewrites && !last_try && !t.stopped() {
                    rewrites += 1;
                    // No more tools while a last answer is put right.
                    closed = closing;
                    t.publish(&mut r, false, took, true).await;
                    t.em.notice(&say!("The answer broke a rule ({}); it is being written again", "Câu trả lời chưa đúng quy tắc ({}); đang viết lại", crate::rules::names(&j.wrong))).await;
                    let mut said = r.resp.assistant_message();
                    if let Some(o) = said.as_object_mut() {
                        o.remove("tool_calls");
                    }
                    t.rejected.push(r.resp.content.clone());
                    draft = Some(r.resp.content.clone());
                    for m in [said, note(&crate::rules::rewrite_note(&j.wrong))] {
                        drafts.push(m.clone());
                        t.wire.push(m);
                    }
                    continue;
                } else {
                    // Written again and still against a rule: forced into it
                    // (a model told to keep a forbidden promise did keep it,
                    // December 2026). Work that is done is shown all the same.
                    rewrites = 0;
                    r.resp.content = t.force(&r.resp.content).await;
                }
            }
        }
        // "[wait]", "[bye]": the sign is the whole reply, and it is given.
        let sign = !has_tools && {
            let (words, cues) = crate::mood::strip(&r.resp.content);
            words.trim().is_empty() && cues.iter().chain(&r.cues).any(|c| signs.is_answer(c))
        };
        // The whole answer, and beside it only notes to keep: it is shown as one.
        let last = has_tools && !t.unattended() && t.brief.is_none() && !t.checks_rules() && prepared.iter().all(|p| p.error.is_none()) && {
            let said = crate::mood::strip(&r.resp.content).0;
            // (`asked` is only the newest message: it stands for the whole turn
            // when nothing else was said or done in it.)
            let asked = if rounds == 0 && inputs == 1 && by_user { t.asked.as_str() } else { "" };
            crate::thrift::beside(&said, asked, &prepared.iter().map(|p| (p.name.as_str(), &p.args)).collect::<Vec<_>>())
        };
        if !ended {
            t.publish(&mut r, has_tools && !last, took, false).await;
        }
        if stands || sign {
            // New messages arrived meanwhile: answer them in this turn.
            if has_pending(&t.state, &t.req.chat_id) {
                continue;
            }
            if sign || was_quiet.is_some_and(|q| !q.step) {
                t.leave_unchecked(&edits, checked_by.as_ref()).await;
                return (if t.stopped() { "cancelled" } else { "completed" }, final_text, None);
            }
        }

        if !has_tools {
            // --- an answer --- (or the one before, which stands)
            let mut text = if stands { final_text.clone() } else { r.resp.content.clone() };
            if text.trim().is_empty() && refusals.total < 3 && !closing {
                // Asked several times, and never a word: the work is not done, it has
                // failed. The model never reads what the app says about that, or it
                // would take it for an answer of its own.
                if t.stopped() {
                    return ("cancelled", final_text, None);
                }
                let why = say!("The model gave no answer, although it was asked several times. Send the message again, or choose another model.", "Model không trả lời dù đã hỏi lại vài lần. Gửi lại tin nhắn, hoặc chọn model khác.");
                t.drop_drafts(&mut drafts);
                t.leave_unchecked(&edits, checked_by.as_ref()).await;
                if !t.unattended() {
                    t.em.emit(json!({ "event": "message", "turn_phase": "answer", "text": why, "render_as": "text" }), true).await;
                }
                return ("failed", final_text, Some(why));
            }
            if text.trim().is_empty() {
                // Stopped by the owner's rules: never invite "continue", which
                // would only send the model after the forbidden step again.
                text = if refusals.total >= 3 {
                    say!(
                        "This was not done: the owner's rules forbid it, and {} attempts were stopped before they ran. Nothing the rules forbid has been changed.",
                        "Việc này không được làm: quy tắc của chủ máy cấm, và {} lần thử đã bị chặn trước khi chạy. Không có gì trái quy tắc bị thay đổi.",
                        refusals.total
                    )
                } else {
                    say!("I stopped after {} tool rounds before the task was finished. Write \"continue\" to let me go on.", "Tôi dừng sau {} lượt công cụ mà chưa xong việc. Nhắn \"làm tiếp\" để tôi làm tiếp.", ledger.used())
                };
                t.em.emit(json!({ "event": "message", "turn_phase": "answer", "text": text }), true).await;
            }
            final_text = text.clone();
            answered = true;
            draft = None;
            let rewritten = t.drop_drafts(&mut drafts);
            if !stands {
                let mut assistant = r.resp.assistant_message();
                assistant["content"] = json!(text);
                if let Some(o) = assistant.as_object_mut() {
                    o.remove("tool_calls");
                    // (Claude's thoughts belong to the conversation they had.)
                    if rewritten {
                        o.remove("thinking_blocks");
                    }
                }
                t.wire.push(assistant);
                t.em.store_message(t.stored_answer(&r, text.clone())).await;
            }
            if !t.req.temporary {
                let preview: String = text.chars().take(120).collect();
                let _ = t.state.db.lock().unwrap().set_title_and_preview(&t.req.session_key, None, Some(&preview), now_ms());
            }

            if t.stopped() {
                return ("cancelled", final_text, None);
            }
            // The rest of it never came (`Turn::ask`): that is said behind it. (Not
            // when another answer stands here than this one.)
            if let Some(e) = r.resp.broke_off.take().filter(|_| !stands && !last_try) {
                let why = t.why(&e);
                t.tell(FAILED_ANSWER).await;
                if t.brief.is_some() {
                    let report = format!("{final_text}\n\n[The report breaks off here, the rest could not be fetched: {why}]");
                    return ("completed", whole_report(first_report, report), None);
                }
                t.em.notice(&breaks_off_here()).await;
                t.em.emit(json!({ "event": "message", "turn_phase": "answer", "text": why, "render_as": "text" }), true).await;
                if t.unattended() && e.ends_there() {
                    // The report is there as far as it goes, and the next run would
                    // get no further: this one has not failed.
                    t.leave_unchecked(&edits, checked_by.as_ref()).await;
                    return ("completed", final_text, None);
                }
                return ("failed", final_text, Some(why));
            }
            // "Để mình sửa tiếp phần còn lại:" and no call: the work would end
            // there although the model means to go on. It is asked, unseen.
            if !stands && !closing && !asked_step && !has_pending(&t.state, &t.req.chat_id) {
                if let Some(q) = t.step_question(&own, &text, worked, &ran).await {
                    asked_step = true;
                    first_report = t.brief.is_some().then(|| text.clone());
                    t.wire.push(q.note.clone());
                    quiet = Some(q);
                    continue;
                }
            }
            // A subagent is done with its report: the main agent checks the work.
            if t.brief.is_some() {
                return ("completed", whole_report(first_report, final_text), None);
            }
            // (A check this turn has run since a file was changed counts for it: what an
            // earlier turn has left is older than all of this one.)
            let left = take_left_over(&t.state, &t.req.session_key).await.into_iter().flat_map(|l| l.files).map(|p| (p, SystemTime::UNIX_EPOCH));
            for (p, since) in t.state.subagents.take_edits(&t.req.session_key).await.into_iter().chain(left) {
                edits.handed_over(&p, since);
                log.edited(&p);
            }
            // (Of one that was stopped there is no report.)
            file_changes += t.helper_changes(None).await;
            // Verify gate: the turn edited code; run the project's check and the
            // tests of those files before it ends.
            let writing = t.state.subagents.writing_for(&t.req.session_key).await;
            checked_by = if writing || !coding.verify || !edits.has_edits() { None } else { t.running_check(&behind, file_changes).await };
            // (What waits to be read keeps the turn going: it checks at its end.)
            if !writing && !has_pending(&t.state, &t.req.chat_id) {
                let back = t.last_checks(&mut edits, &mut record, closing, checked_by.is_none()).await;
                if t.stopped() {
                    return ("cancelled", final_text, None);
                }
                if let Some(text) = back {
                    t.tell(&text).await;
                    ledger.grant(8);
                    continue;
                }
            }
            let has_goal = !t.req.temporary && goals::read_goal(&t.state, &t.req.session_key).is_some_and(|g| g.is_active());
            // What is wrong with the answer is said in one go: each question of
            // its own costs a request over the whole conversation.
            let mut amiss: Vec<String> = Vec::new();
            // "All tests pass", but none ran after the last change.
            if coding.verify && !claim_poked && !closing {
                if let Some(text) = crate::coding::claims::unproven(&text, &record) {
                    claim_poked = true;
                    amiss.push(text);
                }
            }
            // The plan this turn wrote still has open items: one reminder.
            if coding.todo && todos_written && !todo_poked && !closing {
                // (With a goal an answer ends only a stretch of the work. One to a
                // question that came in the middle ends none of it, whatever was
                // looked up for it: a request more costs less than the work.)
                let at_rest = amiss.is_empty() && done_since_list && !aside && !failed_last && !writing && checked_by.is_none() && !has_goal;
                if at_rest && !text.trim_end().ends_with('?') && !crate::thrift::leaves_something(&text) && !t.background().await {
                    ticked |= t.finish_last_todo().await;
                }
                let open = t.open_todos();
                if !open.is_empty() {
                    todo_poked = true;
                    amiss.push(format!(
                        "Your task list still has open items:\n{}\nFinish them now, or bring the list up to date with todo_write: mark what is done, take out what no longer applies and say why.",
                        open.join("\n")
                    ));
                }
            }
            if !amiss.is_empty() {
                t.tell(&amiss.join("\n\n")).await;
                continue;
            }
            // New messages arrived meanwhile: answer them in this turn.
            if has_pending(&t.state, &t.req.chat_id) {
                continue;
            }
            // Scheduled work does not take up what the user has on hold.
            let goal = if t.req.temporary || !t.plans() { None } else { goals::read_goal(&t.state, &t.req.session_key) };
            // The agent does not have the last word on its own goal, however the
            // turn has come to its end. (Its "OK" to the question below ends it, so
            // that is not asked where the judge looks anyway.)
            let to_judge = goal.clone().filter(|g| g.status == "complete" && !t.reviewed);
            if coding.double_check && !asked_if_done && !closing && !writing && checked_by.is_none() && !has_goal && to_judge.is_none() && file_changes >= 3 && rounds >= 6 && !request_text.trim().is_empty() && edits.needs_second_look(&request_text, todos_written && !ticked && t.list_is_done()) {
                asked_if_done = true;
                let request: String = request_text.chars().take(2_000).collect();
                let q = note(&format!(
                    "Before you end, go through the request once more, point by point:\n\n{request}\n\nIs every part of it done, and shown by something other than your own words? If something is missing, do it now. If everything holds, answer with the single word OK: the answer you gave stands. The user sees neither this question nor that OK; if your answer has to change, write it again in full."
                ));
                t.wire.push(q.clone());
                quiet = Some(Quiet { note: q, step: false });
                continue;
            }
            if let Some(mut g) = to_judge {
                t.em.notice(&say!("Checking whether the goal is reached", "Đang kiểm tra xem mục tiêu đã đạt chưa")).await;
                let checks = edits.report();
                let judged = goals::judge(&t.state, &t.chain, &g, &log.evidence(&final_text, &checks), t.cancel.clone()).await;
                if t.stopped() {
                    return ("cancelled", final_text, None);
                }
                // Once for every time it was declared complete.
                t.reviewed = true;
                let settled = goals::settle(&mut g, judged.as_ref());
                goals::write_goal(&t.state, &t.req.session_key, Some(&g));
                goals::publish(&t.state, &t.req.chat_id, Some(&g)).await;
                match settled {
                    goals::Settled::Done(None) => {}
                    goals::Settled::Done(Some(line)) => t.em.notice(&line).await,
                    goals::Settled::GoOn { model, user } => {
                        t.em.notice(&user).await;
                        t.tell(&model).await;
                        ledger.new_input();
                        continue;
                    }
                }
            }
            // What this session started still runs: its report comes as an input.
            let goal = goal.filter(Goal::is_active);
            let helpers = t.state.subagents.running_for_session(&t.req.session_key).await > 0;
            if helpers || (goal.is_some() && t.state.exec_sessions.working_for(&t.req.session_key).await) {
                t.em.emit(json!({ "event": "message", "kind": "waiting", "turn_phase": "activity", "text": say!("Waiting for background tasks", "Đang chờ việc chạy nền") }), false).await;
                if wait_for_input(&t.state, &t.req.chat_id, &t.req.session_key, goal.is_some(), &mut t.cancel).await {
                    continue;
                }
                if t.stopped() {
                    return ("cancelled", final_text, None);
                }
                // It takes longer: the report starts a turn of its own, and the goal
                // stays. When nothing runs any more there is no report to wait for.
                let runs = t.state.subagents.running_for_session(&t.req.session_key).await > 0 || t.state.exec_sessions.working_for(&t.req.session_key).await;
                if goal.is_some() && runs {
                    t.leave_unchecked(&edits, checked_by.as_ref()).await;
                    return ("completed", final_text, None);
                }
            }
            // A sustained goal keeps the work going.
            if let Some(mut g) = goal {
                if let Some(why) = goals::note_round(&mut g, log.take_progress()) {
                    goals::write_goal(&t.state, &t.req.session_key, Some(&g));
                    goals::publish(&t.state, &t.req.chat_id, Some(&g)).await;
                    t.em.notice(&why).await;
                } else {
                    g.continuations += 1;
                    goals::write_goal(&t.state, &t.req.session_key, Some(&g));
                    t.em.notice(&say!("Continuing goal: {}", "Làm tiếp mục tiêu: {}", g.label())).await;
                    let open: Vec<String> = t.open_todos().iter().map(|l| l.trim_start_matches("- ").to_string()).collect();
                    t.tell(&goals::continuation_prompt(&g, &open)).await;
                    ledger.new_input();
                    continue;
                }
            }
            t.leave_unchecked(&edits, checked_by.as_ref()).await;
            return ("completed", final_text, None);
        }

        // --- tool round ---
        // Reasoning, thinking signatures and encrypted reasoning go back to the
        // model for the rest of this turn; history keeps only text and calls.
        let assistant = r.resp.assistant_message();
        let mut stored = t.stored_answer(&r, r.resp.content.clone());
        stored.tool_calls = assistant.get("tool_calls").cloned();
        t.wire.push(assistant);
        t.em.store_message(stored).await;

        // The name each call has in the history (`call_tool` for a held-back tool).
        let wire_names: std::collections::HashMap<String, String> = r.resp.tool_calls.iter().map(|c| (c.id.clone(), c.name.clone())).collect();
        let host = TurnHost { em: &t.em, hint_len: t.cfg.agents.defaults.tool_hint_max_length as usize, brief: t.brief.as_ref(), can_ask: t.can_ask, away: t.away.into(), spoken: t.spoken, aloud: t.spoken && crate::tts::can_speak(&t.cfg.tts) && !crate::tts::wants_file(&t.asked), plans: t.plans(), presents: t.presents(), scope: &t.req.scope, cancel: &t.cancel, deferred: &t.deferred, guard: t.guard.as_ref(), rules_local: t.rules_local, rules_seen: std::sync::Mutex::new(t.rules_seen.clone()), rules_now: Default::default(), proofs: t.proofs(), workspace: &t.cfg.agents.defaults.workspace, questions: Default::default(), owner: &t.owner, matter: t.matter(), began: Default::default() };
        let done = turn_tools::run_round(&t.worker(&prompt), &host, &r.resp.tool_calls, &prepared, &t.cancel).await;
        // (The model hears of new ones before its next step, `refresh_rules`.)
        let (now, seen) = (host.now(), host.rules_seen.lock().map(|s| s.clone()).unwrap_or_default());
        let away = host.is_away();
        let began = std::mem::take(&mut *host.began.lock().unwrap());
        drop(host);
        // (Else his permissions are refused at once, and nothing says why.)
        if away && !t.away && t.brief.is_none() && !crate::tools::shell::user_waits(&t.state, &t.req.chat_id) {
            t.em.notice(&say!("Nobody answered, so PUNI does not ask again for now: what needs your permission is left undone. Write a message, and it asks again.", "Bạn chưa trả lời nên PUNI tạm không hỏi nữa: việc nào cần bạn cho phép thì để lại. Nhắn một câu là PUNI hỏi lại.")).await;
        }
        t.away = away;
        if let Some(g) = now {
            (t.guard, t.rules_seen) = ((*g).clone(), seen);
        }
        rounds += 1;
        worked = true;
        failed_last = done.iter().any(|d| d.is_error);
        // (In their order: what stands before the list in one reply belongs to
        // the item it has just ticked off.)
        for d in done.iter().filter(|d| !d.is_error) {
            match d.name.as_str() {
                "todo_write" => (done_since_list, aside) = (false, false),
                "memory" => {}
                _ => done_since_list = true,
            }
        }
        // Words or a file sent to this very chat are an answer: whoever has
        // nothing to add to them may say nothing.
        let (channel, chat) = t.req.session_key.split_once(':').unwrap_or(("websocket", &t.req.chat_id));
        let elsewhere = |d: &turn_tools::Done| [("channel", channel), ("chat_id", chat)].iter().any(|(k, own)| d.args.get(*k).and_then(Value::as_str).map(str::trim).is_some_and(|v| !v.is_empty() && v != *own));
        if let Some(d) = done.last().filter(|d| d.name == "message" && !d.is_error && !elsewhere(d)) {
            final_text = d.args.get("content").and_then(Value::as_str).unwrap_or("").trim().to_string();
            if final_text.is_empty() {
                // A file without a word: it is the answer.
                let files = d.args.get("media").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str);
                final_text = files.map(|f| f.rsplit(['/', '\\']).next().unwrap_or(f)).collect::<Vec<_>>().join(", ");
            }
            (answered, spoken_for) = (true, true);
        }
        if last && done.iter().all(|d| d.ran && !d.is_error) {
            final_text = r.resp.content.clone();
            (answered, wrapped) = (true, true);
        }
        let mut images: Vec<(String, String)> = Vec::new();
        for d in &done {
            if !d.file_edits.is_empty() || !d.touched.is_empty() {
                file_changes += 1;
            }
            if d.name == "spawn" {
                file_changes += t.helper_changes(Some(&d.output)).await;
            }
            let edited = d.file_edits.iter().filter_map(|e| e.get("path").and_then(Value::as_str)).map(PathBuf::from);
            edited.chain(d.touched.iter().cloned()).for_each(|p| record.edited_file(&p));
            if !d.is_error {
                ran.insert(d.name.clone());
                record.used(&d.name);
            }
            if let Some(well) = Some(d).filter(|d| d.name == "exec").and_then(|d| ended_well(&d.output)) {
                record.ended(d.args.get("command").and_then(Value::as_str).unwrap_or(""), well, &d.output);
            }
            let began = began.get(&d.id).copied().unwrap_or(SystemTime::UNIX_EPOCH);
            if d.name == "exec" {
                behind.started(d, &t.req.scope, file_changes, began);
            } else if d.name == "exec_session" {
                behind.ended(d.args.get("session_id").and_then(Value::as_str).unwrap_or(""), &d.output, file_changes, &mut record, &mut edits);
            }
            let wire_name = wire_names.get(&d.id).cloned().unwrap_or_else(|| d.name.clone());
            t.wire.push(turn_tools::result_message_as(d, &wire_name));
            let mut m = message("tool", d.output.clone());
            (m.tool_call_id, m.name) = (Some(d.id.clone()), Some(wire_name));
            t.em.store_message(m).await;
            images.extend(d.images.iter().map(|i| (d.name.clone(), i.clone())));
            for e in &d.file_edits {
                if let Some(p) = e.get("path").and_then(Value::as_str) {
                    edits.record_edit(Path::new(p), e.get("diff").and_then(Value::as_str).unwrap_or(""));
                    log.edited(Path::new(p));
                }
            }
            for p in &d.touched {
                edits.record_edit(p, "");
                log.edited(p);
            }
            log.call(&d.name, &d.args, &d.output, d.is_error);
            if d.name == "update_goal" && !d.is_error {
                t.reviewed = false;
            }
            if !d.is_error {
                note_coding_tool(&t.em, &t.req.scope, d, began, &mut edits, &mut todos_written).await;
            }
        }
        // Pictures that were there when the user pressed Stop: they may have been paid
        // for, and nobody sends them to him any more. (In a chat channel nothing comes
        // after Stop; the model knows of them when he asks.)
        if t.stopped() && t.em.record && t.brief.is_none() {
            let made: Vec<PathBuf> = done.iter().filter(|d| d.name == "generate_image").flat_map(|d| crate::media_ai::pictures_in(&d.output)).collect();
            if !made.is_empty() {
                let text = say!("Painted before you pressed Stop:", "Đã vẽ xong trước khi bạn bấm Dừng:");
                t.em.emit(crate::channels::local_message(&text, &made, &[]), true).await;
            }
        }
        // The decision about a plan may have ended plan mode: that is said in a
        // note of its own, as its beginning was.
        if done.iter().any(|d| d.name == "present_plan") {
            t.tell_plan_mode().await;
        }
        // Images from tools (read_file, web_fetch) go to the model as one
        // user message after the results; history keeps only the text.
        if !images.is_empty() {
            context::push_tool_images(&mut t.wire, &images);
        }
        // What the project says about the files that were just opened or changed.
        if coding.project_instructions {
            let files: Vec<PathBuf> = done.iter().filter(|d| !d.is_error || !d.file_edits.is_empty()).flat_map(|d| crate::coding::nested::files_of(&d.name, &d.args, &t.req.scope)).collect();
            if !files.is_empty() {
                let (project, told) = (PathBuf::from(&t.req.scope.project_path), crate::coding::nested::told_in(&t.wire));
                let closed = t.guard.as_ref().and_then(|g| g.closed.clone());
                if let Ok(Some(text)) = tokio::task::spawn_blocking(move || crate::coding::nested::for_files(&project, &told, &files, closed.as_deref())).await {
                    t.tell(&text).await;
                }
            }
        }
        // Going in circles: say so, then make the model answer.
        let outcomes: Vec<CallOutcome> = done
            .iter()
            .filter(|d| !turn_tools::waits(d))
            .map(|d| CallOutcome {
                name: &d.name,
                args: &d.args,
                output: &d.output,
                is_error: d.is_error,
                changed_files: !d.file_edits.is_empty() || !d.touched.is_empty(),
                waits: matches!(d.name.as_str(), "exec_session" | "list_exec_sessions"),
            })
            .collect();
        match ledger.round(&outcomes) {
            Verdict::Ok => {}
            Verdict::Nudge(text) => t.tell(&text).await,
            Verdict::Stop(text) => {
                t.em.notice(&say!("The work was going in circles; asking for an answer now", "Công việc đang lặp lại mà không có gì mới; yêu cầu trả lời ngay")).await;
                circling = Some(text.clone());
                force_answer = Some(text);
            }
        }
        if refusals.round(&t.state, &done) && force_answer.is_none() {
            force_answer = Some(format!(
                "The owner's rules have stopped {} of your steps in this turn. Stop looking for another way to do it: no command, tool or detour may do what a rule forbids. Tell the user in one or two sentences what the rules do not allow, and offer what they do.",
                refusals.total
            ));
            refusals.rounds = 0;
        }
        let touched: Vec<PathBuf> = done.iter().filter(|d| d.ran).flat_map(|d| crate::coding::nested::files_of(&d.name, &d.args, &t.req.scope)).collect();
        t.remind_rules(&touched).await;
    }
}

/// Of a helper only the last message is read. What it had reported before it was
/// asked about a last step stands in front of what came then, unless that says
/// it all again.
fn whole_report(first: Option<String>, last: String) -> String {
    match first {
        Some(f) if last.chars().count() < f.chars().count() && f.trim() != last.trim() => format!("{}\n\n{}", f.trim(), last.trim()),
        _ => last,
    }
}

/// Events, bookkeeping and the next turn, if something is waiting.
async fn finish(t: Turn, outcome: &'static str, final_text: String, failure: Option<String>) -> TurnResult {
    // (What the heartbeat has found is announced by the chat it is posted into,
    // once the gate has let it through: its own session is no chat of the user.)
    let heartbeat = t.req.input.as_ref().is_some_and(|i| i.origin == InputOrigin::Heartbeat);
    let quiet = t.unattended() && (heartbeat || failure.is_some() || crate::automation::report(&final_text).is_none());
    // A scheduled run does not work on the goal, so stopping one says nothing about it.
    let pauses_goal = outcome == "cancelled" && t.plans() && !t.req.temporary;
    // Stop or a failed request came between "it is done" and the look at that.
    let unreviewed = !t.reviewed && t.plans() && !t.req.temporary;
    let Turn { state, req, cfg, em, chain, started, total, round_usages, waiting, stop_told, .. } = t;
    let chat_id = req.chat_id.clone();
    if outcome == "cancelled" {
        // Stop means stop: what still runs does not start a new turn.
        state.exec_sessions.set_report(&req.session_key, crate::exec_sessions::Report::Hold).await;
        state.subagents.cancel_session(&state, &req.session_key).await;
        if pauses_goal {
            goals::pause(&state, &chat_id, &req.session_key, false).await;
        }
        // It stands behind what there is of the turn, and goes with it when the
        // user sends an earlier message anew.
        if !stop_told {
            em.keep_note(note(STOPPED)["content"].as_str().unwrap_or_default()).await;
        }
    }
    if unreviewed && goals::pause(&state, &chat_id, &req.session_key, true).await {
        em.notice(&say!("The goal is on hold: PUNI called it done, but the turn ended before that was checked. Write \"go on\" to have it checked.", "Mục tiêu tạm dừng: PUNI báo đã xong nhưng lượt này dừng trước khi được kiểm tra lại. Nhắn \"làm tiếp\" để PUNI kiểm tra.")).await;
    }
    // The chat gets a name of its own once it has an answer.
    if outcome == "completed" && !req.temporary {
        if let Some(input) = req.input.as_ref().filter(|i| i.origin == InputOrigin::User) {
            crate::titles::spawn(&state, &req.session_key, &input.text, &final_text);
        }
    }
    crate::coding::hooks::on_stop(&cfg.tools.coding.hooks, &req.scope.project_path, &req.session_key, outcome, &final_text);
    let latency = started.elapsed();
    let worked = latency.saturating_sub(take_waited(&req.chat_id));
    let mut end = json!({
        "event": "turn_end",
        "turn_phase": "complete",
        "latency_ms": latency.as_millis() as i64,
        // At least 1: 0 means "not known" in events of earlier versions.
        "worked_ms": (worked.as_millis() as i64).max(1),
        "outcome": outcome,
        "usage": usage_json(&total),
        "round_usages": round_usages,
        "context_window_tokens": chain[crate::runner::lead(&chain)].context_window_tokens,
    });
    if quiet {
        // Nothing to notify the user of.
        end["quiet"] = json!(true);
    }
    if let Some(msg) = &failure {
        end["failure_kind"] = json!("model");
        end["failure_message"] = json!(msg);
    }
    em.emit(end, true).await;

    let leftover = {
        let mut active = state.active_turns.write().await;
        // After Stop only what the user wrote starts a fresh turn.
        let (leftover, dropped): (Vec<TurnInput>, Vec<TurnInput>) = take_pending(&state, &chat_id).into_iter().partition(|i| outcome != "cancelled" || i.origin == InputOrigin::User);
        keep_reports(&state, &req.session_key, dropped);
        if active.get(&chat_id).is_some_and(|a| a.turn_id == req.turn_id) {
            active.remove(&chat_id);
        }
        leftover
    };
    state.send_to_chat(&chat_id, &json!({ "event": "goal_status", "chat_id": chat_id, "turn_id": req.turn_id, "status": "idle" })).await;
    state.broadcast_all(&json!({ "event": "sessions_changed" })).await;

    // Inputs that arrived after the last check start a fresh turn.
    let mut inputs = leftover.into_iter();
    if let Some(mut first) = inputs.next() {
        // (The prompt of a turn that begins with it says what a goal is.)
        let starts_goal = std::mem::take(&mut first.starts_goal);
        let rest: Vec<TurnInput> = inputs.collect();
        if !rest.is_empty() {
            // (In front of what has come just now, if anything has.)
            let mut pending = state.pending.lock().unwrap();
            let queue = pending.entry(chat_id.clone()).or_default();
            let since = std::mem::replace(queue, rest);
            queue.extend(since);
        }
        // The chat may have been given another model while this turn ran.
        let chosen = crate::chat_model::of_chat(&state, &req.session_key);
        let next = TurnRequest {
            chat_id: chat_id.clone(),
            session_key: req.session_key.clone(),
            turn_id: uuid::Uuid::new_v4().simple().to_string(),
            input: Some(first),
            scope: req.scope.clone(),
            temporary: req.temporary,
            model_preset: chosen,
            record_events: req.record_events,
            goal_start_requested: starts_goal,
        };
        let st = state.clone();
        tokio::spawn(async move {
            admit(&st, next).await;
        });
    }

    let result = TurnResult { outcome: outcome.to_string(), text: final_text, failure };
    for w in waiting {
        let _ = w.send(result.clone());
    }
    result
}

/// Commands of this turn that went on in the background, so that a test run
/// counts when its result comes later: what ran, where, how many files had been
/// changed by then, and when it began.
#[derive(Default)]
struct Behind(std::collections::HashMap<String, (String, PathBuf, u32, SystemTime)>);

impl Behind {
    fn started(&mut self, d: &Done, scope: &WorkspaceScope, changes: u32, began: SystemTime) {
        if let Some(id) = goes_on_in(&d.output).filter(|_| ended_well(&d.output).is_none()) {
            let command = d.args.get("command").and_then(Value::as_str).unwrap_or("").to_string();
            self.0.insert(id.to_string(), (command, command_folder(d, scope), changes, began));
        }
    }

    /// The report of a command has come. What an earlier turn left to it is this
    /// turn's now: it counts as checked when it went well and nothing was
    /// changed since, else the end of this turn looks at it.
    #[allow(clippy::too_many_arguments)]
    fn heard(&mut self, state: &AppState, session_key: &str, input: &TurnInput, changes: u32, record: &mut crate::coding::claims::Record, edits: &mut crate::coding::verify::EditLog, log: &mut goals::WorkLog) {
        let text = input.model_text.as_deref().unwrap_or("");
        let id = text.split("\nsession_id: ").nth(1).and_then(|r| r.split_whitespace().next()).unwrap_or("");
        for l in take_left(state, session_key, |l| l.id == id) {
            for p in &l.files {
                edits.handed_over(p, SystemTime::UNIX_EPOCH);
                record.edited_file(p);
                log.edited(p);
            }
            self.0.insert(l.id, (l.command, l.cwd, 0, l.began));
        }
        self.ended(id, text, changes, record, edits);
    }

    fn ended(&mut self, id: &str, output: &str, changes: u32, record: &mut crate::coding::claims::Record, edits: &mut crate::coding::verify::EditLog) {
        let Some(well) = ended_well(output) else { return };
        let Some((command, cwd, before, began)) = self.0.remove(id) else { return };
        if before != changes {
            return;
        }
        record.ended(&command, well, output);
        if well {
            edits.note_command(&cwd, &command, began);
        }
    }
}

/// The folder an `exec` call ran in.
fn command_folder(d: &Done, scope: &WorkspaceScope) -> PathBuf {
    let given = d.args.get("working_dir").and_then(Value::as_str).filter(|d| !d.trim().is_empty());
    given.and_then(|d| crate::workspaces::resolve_scoped_path(d, scope).ok()).unwrap_or_else(|| PathBuf::from(&scope.project_path))
}

/// Bookkeeping after a successful tool call that `began` then: plan events, and
/// shell commands that already checked the code.
async fn note_coding_tool(em: &Emitter, scope: &WorkspaceScope, d: &Done, began: SystemTime, edits: &mut crate::coding::verify::EditLog, todos_written: &mut bool) {
    match d.name.as_str() {
        "todo_write" => {
            if let Ok(items) = crate::coding::todo::parse(&d.args) {
                *todos_written = true;
                em.emit(crate::coding::todo::event(&items), true).await;
            }
        }
        "exec" => {
            let cmd = d.args.get("command").and_then(Value::as_str).unwrap_or("");
            if ended_well(&d.output) == Some(true) {
                edits.note_command(&command_folder(d, scope), cmd, began);
            }
        }
        _ => {}
    }
}

/// Lets the verify gate run its commands and show its steps in this turn.
struct CheckHost<'a> {
    t: &'a Turn,
    /// Commands that ended well, and where.
    passed: std::sync::Mutex<Vec<(String, PathBuf)>>,
    row: std::sync::Mutex<String>,
    /// The user has written meanwhile: the check runs when he has been answered.
    put_off: std::sync::atomic::AtomicBool,
}

impl CheckHost<'_> {
    /// Waits until the user presses Stop or writes something.
    async fn wanted_elsewhere(&self) {
        let mut stop = self.t.cancel.clone();
        while !self.t.stopped() {
            if crate::tools::shell::user_waits(&self.t.state, &self.t.req.chat_id) {
                self.put_off.store(true, Ordering::SeqCst);
                return;
            }
            tokio::select! {
                _ = self.t.state.pending_notify.notified() => {}
                _ = crate::providers::stopped(&mut stop) => {}
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
        }
    }
}

#[async_trait::async_trait]
impl crate::coding::verify::GateHost for CheckHost<'_> {
    async fn run(&self, root: &Path, command: &str, secs: u64) -> crate::coding::verify::CheckRun {
        // A check can take minutes, and he would wait behind it for an answer: a
        // message ends it as Stop does, and it runs again later.
        let (end, ended) = watch::channel(false);
        let early = async {
            self.wanted_elsewhere().await;
            let _ = end.send(true);
            std::future::pending::<()>().await
        };
        let mut r = tokio::select! {
            r = crate::coding::verify::run_check(&self.t.state, &self.t.cfg, root, command, secs, &ended) => r,
            _ = early => Default::default(),
        };
        if self.put_off.load(Ordering::SeqCst) {
            self.t.em.notice(&say!("The check of the code is put off: your message comes first", "Tạm gác việc kiểm tra code để trả lời bạn trước")).await;
        }
        if r.code == Some(0) {
            self.passed.lock().unwrap().push((command.to_string(), root.to_path_buf()));
        }
        // What fails goes to the model.
        if let Some(c) = self.t.guard.as_ref().and_then(|g| g.closed.as_ref()) {
            r.output = c.screened(r.output, vec![PathBuf::from(&self.t.req.scope.project_path), root.to_path_buf()], false).await;
        }
        r
    }

    async fn left(&self, command: &str, output: &str) {
        let shown: String = output.trim().chars().take(2_000).collect();
        self.t.state.add_note(&self.t.req.session_key, format!("The last turn ended with `{command}` failing, which a rule of the owner wants to pass before work is done. It is still open:\n```\n{shown}\n```"));
    }

    async fn step(&self, command: &str, status: &str) {
        // (Nothing has failed.)
        let status = if self.put_off.load(Ordering::SeqCst) && status == "error" { "done" } else { status };
        let id = {
            let mut row = self.row.lock().unwrap();
            if status == "running" {
                *row = format!("verify_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
            }
            row.clone()
        };
        // In a chat channel under rules the row names no file: their names
        // were chosen by the model, and nothing checked them.
        let quiet = self.t.guard.as_ref().is_some_and(|g| g.holds()) && !crate::rules::in_app(&self.t.req.session_key);
        let row = if quiet { "verify".to_string() } else { format!("verify(\"{command}\")") };
        self.t.em.tool_row(&id, "verify", &row, status).await;
    }

    async fn notice(&self, text: &str) {
        self.t.em.notice(text).await;
    }

    fn may_run(&self, command: &str) -> bool {
        self.t.worker("").runs_unasked("exec", &json!({ "command": command }))
    }

    fn allowed(&self, command: &str, root: &Path) -> bool {
        self.t.guard.as_ref().is_none_or(|g| crate::rules::veto(&g.rules, "exec", &json!({ "command": command, "working_dir": root.to_string_lossy() }), &self.t.req.scope).is_none())
    }

    fn stopped(&self) -> bool {
        self.t.stopped() || self.put_off.load(Ordering::SeqCst)
    }
}

/// Waits until an input is queued for this chat, nothing of the session runs
/// any more (`commands`: shell commands count too), the wait times out or the
/// turn is cancelled. Returns true when an input is waiting.
async fn wait_for_input(state: &AppState, chat_id: &str, session_key: &str, commands: bool, cancel_rx: &mut watch::Receiver<bool>) -> bool {
    let deadline = tokio::time::Instant::now() + SUBAGENT_WAIT;
    let mut idle: Option<Instant> = None;
    loop {
        if has_pending(state, chat_id) {
            return true;
        }
        let runs = state.subagents.running_for_session(session_key).await > 0 || (commands && state.exec_sessions.working_for(session_key).await);
        // A report follows the end of the work after a moment.
        let over = !runs && idle.get_or_insert_with(Instant::now).elapsed() > Duration::from_secs(3);
        if *cancel_rx.borrow() || over {
            return has_pending(state, chat_id);
        }
        let notified = state.pending_notify.notified();
        tokio::select! {
            _ = notified => {}
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            _ = tokio::time::sleep_until(deadline) => return has_pending(state, chat_id),
            _ = crate::providers::stopped(cancel_rx) => {}
        }
    }
}

/// Delivers a background input (subagent report, cron run, trigger) to a session:
/// read by the running turn, or answered in a new one.
pub async fn deliver_background(state: &Arc<AppState>, session_key: &str, input: TurnInput) -> Option<TurnResult> {
    let chat_id = crate::events::chat_id_from_key(session_key).to_string();
    let local = session_key.starts_with(crate::events::LOCAL_SESSION_PREFIX);
    let scope = state.resolve_session_scope(session_key, &chat_id).await;
    let temporary = state.temporary_chats.read().await.contains_key(&chat_id);
    // The chat was deleted or left meanwhile: nobody wants to know any more.
    if local && !temporary && matches!(input.origin, InputOrigin::Command | InputOrigin::Subagent | InputOrigin::Session) && !state.db.lock().unwrap().session_exists(session_key) {
        return None;
    }
    if local {
        let req = TurnRequest::local(&chat_id, session_key, input, scope, temporary);
        return admit_and_wait(state, req).await;
    }
    // External channel: the relay sends the turn's output to the stored target.
    crate::channels::relay::ensure_relay_for_session(state, session_key).await;
    let req = TurnRequest {
        chat_id: session_key.to_string(),
        session_key: session_key.to_string(),
        turn_id: uuid::Uuid::new_v4().simple().to_string(),
        input: Some(input),
        scope,
        temporary: false,
        model_preset: None,
        record_events: false,
        goal_start_requested: false,
    };
    admit_and_wait(state, req).await
}

#[cfg(test)]
mod queue_tests {
    use super::*;

    #[test]
    fn a_waiting_message_of_the_user_can_be_taken_back() {
        let root = std::env::temp_dir().join(format!("puni-unqueue-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&root).unwrap();
        let state = AppState::new(Config::default(), crate::db::DbStore::open(&root.join("s.sqlite3")).unwrap());
        let mine = TurnInput::user("sửa lại câu này".into(), vec!["C:\\ảnh.png".into()], vec![]);
        let cron = TurnInput::background(InputOrigin::Cron, "nhắc việc".into(), "nhắc việc".into());
        let (mine_id, cron_id) = (mine.input_id.clone(), cron.input_id.clone());
        state.pending.lock().unwrap().insert("c".into(), vec![mine, cron]);
        let mut bus = state.subscribe();
        // Not someone else's input, not twice.
        assert!(unqueue(&state, "c", &cron_id).is_none());
        // With all of it: the files are attached again when it is changed.
        let back = unqueue(&state, "c", &mine_id).unwrap();
        assert_eq!((back.text.as_str(), back.attachments), ("sửa lại câu này", vec!["C:\\ảnh.png".to_string()]));
        assert!(unqueue(&state, "c", &mine_id).is_none());
        assert_eq!(state.pending.lock().unwrap().get("c").map(Vec::len), Some(1));
        // The other screens hear of it, once.
        let told = bus.try_recv().unwrap();
        assert_eq!((told.chat_id.as_deref(), told.payload), (Some("c"), json!({ "event": "input_unqueued", "chat_id": "c", "input_id": mine_id })));
        assert!(bus.try_recv().is_err());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn waits_that_overlap_count_once() {
        let chat = format!("w-{}", uuid::Uuid::new_v4().simple());
        let from = Instant::now();
        let first = waiting(&chat);
        std::thread::sleep(Duration::from_millis(60));
        let second = waiting(&chat);
        std::thread::sleep(Duration::from_millis(60));
        drop(first);
        std::thread::sleep(Duration::from_millis(60));
        drop(second);
        let waited = take_waited(&chat);
        // The time cards were on screen, not 60 + 120 + 120 (on a busy PC
        // every sleep takes longer).
        assert!(waited >= Duration::from_millis(170) && waited <= from.elapsed(), "{waited:?}");
        assert_eq!(take_waited(&chat), Duration::ZERO);
    }
}
