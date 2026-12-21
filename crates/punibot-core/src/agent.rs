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
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};

use crate::config::{Config, ResolvedModelRuntime};
use crate::context::{self, Archive, Compact, Keep, Live, Meter};
use crate::db::StoredMessage;
use crate::goals::{self, Goal};
use crate::model_limits;
use crate::prompt::note;
use crate::providers::{ErrorKind, LlmResponse, LlmUsage, ProviderError, StreamChunk};
use crate::runner::{call_with_recovery, model_chain_for};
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
    /// Spoken into the microphone: the answer is heard.
    pub spoken: bool,
    /// Told how the turn that read this input ended. Dropped without a word
    /// when Stop throws the input away.
    pub ended: Option<mpsc::UnboundedSender<TurnResult>>,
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
            spoken: false,
            ended: None,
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
            spoken: false,
            ended: None,
        }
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
            state.pending.lock().unwrap().entry(req.chat_id.clone()).or_default().push(input.clone());
            drop(active);
            state.pending_notify.notify_waiters();
            if input.origin == InputOrigin::User {
                state
                    .send_to_chat(
                        &req.chat_id,
                        &json!({ "event": "input_queued", "chat_id": req.chat_id, "input_id": input.input_id, "text": input.text }),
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
/// (to change it, or not to send it at all): its text, or `None` when the
/// turn read it already.
pub fn unqueue(state: &AppState, chat_id: &str, input_id: &str) -> Option<String> {
    let mut pending = state.pending.lock().unwrap();
    let queue = pending.get_mut(chat_id)?;
    let at = queue.iter().position(|i| i.input_id == input_id && i.origin == InputOrigin::User)?;
    let input = queue.remove(at);
    if queue.is_empty() {
        pending.remove(chat_id);
    }
    Some(input.text)
}

fn take_pending(state: &AppState, chat_id: &str) -> Vec<TurnInput> {
    state.pending.lock().unwrap().remove(chat_id).unwrap_or_default()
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
        let mut row = json!({ "id": id, "name": name, "status": status });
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
        }
    }
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

fn message(role: &str, content: String) -> StoredMessage {
    StoredMessage { role: role.into(), content, tool_calls: None, tool_call_id: None, name: None, media: None, created_at_ms: now_ms() }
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

/// Runs one turn to the end. The caller must have registered it with [`register`].
/// Boxed because a turn can start the next one (inputs that arrived at its end).
pub fn run_turn(
    state: Arc<AppState>,
    req: TurnRequest,
    cancel_rx: watch::Receiver<bool>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = TurnResult> + Send>> {
    Box::pin(run_turn_inner(state, req, cancel_rx))
}

/// Work nobody has just asked for.
fn is_scheduled(origin: InputOrigin) -> bool {
    matches!(origin, InputOrigin::Cron | InputOrigin::Trigger | InputOrigin::Heartbeat)
}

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
    /// Estimated tokens of the system prompt and the tools.
    fixed: usize,
    wire: Vec<Value>,
    archive: Archive,
    meter: Meter,
    /// The mascot is on screen: the model decides what she feels.
    face: bool,
    /// The user is there and can answer questions.
    can_ask: bool,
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
    /// How long the model thought before its latest reply (`reasoning_end.ms`).
    thought: Duration,
    /// The owner's rules for this chat (`crate::rules`).
    guard: Option<crate::rules::Guard>,
    /// When the rule files and settings were last changed, as this turn read
    /// them: a rule saved while it works counts from its next step.
    rules_seen: Vec<Option<std::time::SystemTime>>,
    /// Whether the rules of the app's chats hold (a helper takes its chat's).
    rules_local: bool,
    /// Context was condensed, compacted, or squeezed since the last anchored model call.
    rules_compacted: bool,
    /// Drafts the rules sent back and the notes about them: never shown, and
    /// never summed up into what is kept of the conversation.
    rejected: Vec<String>,
    /// Tools not offered with every request: found with `tool_search`, called
    /// by name or through `call_tool` (`tools::offer`).
    deferred: Vec<Value>,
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
}

impl Turn {
    fn stopped(&self) -> bool {
        *self.cancel.borrow()
    }

    fn size(&self) -> usize {
        self.meter.size(self.fixed, &self.wire)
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

    /// A scheduled run: nobody watches it, and it may end with nothing to tell.
    fn unattended(&self) -> bool {
        self.brief.is_none() && !self.joined && self.req.input.as_ref().is_some_and(|i| i.origin == InputOrigin::Cron)
    }

    /// Who a usage row belongs to.
    fn source(&self) -> &'static str {
        if self.brief.is_some() || self.req.input.as_ref().is_some_and(|i| i.origin != InputOrigin::User) {
            "background"
        } else {
            "user"
        }
    }

    /// Records an input in the history and adds it to the request.
    async fn accept(&mut self, input: &TurnInput) {
        if input.origin == InputOrigin::User && self.brief.is_none() {
            self.joined = true;
            self.spoken = input.spoken;
            self.can_ask = self.req.session_key.starts_with(crate::events::LOCAL_SESSION_PREFIX);
        }
        self.waiting.extend(input.ended.clone());
        match input.origin {
            InputOrigin::User | InputOrigin::Cron | InputOrigin::Trigger | InputOrigin::Heartbeat | InputOrigin::Session => {
                let mut ev = json!({
                    "event": "user_message",
                    "text": input.text,
                    "turn_phase": "user",
                    "input_id": input.input_id,
                    "origin": input.origin.as_str(),
                });
                if !input.media_urls.is_empty() {
                    ev["media_urls"] = Value::Array(input.media_urls.clone());
                }
                self.em.emit(ev, true).await;
            }
            InputOrigin::Subagent | InputOrigin::Command => self.em.notice(&input.text).await,
        }
        crate::workspaces::allow_reading(&input.attachments);
        let mut msg = message("user", input.model_content());
        msg.media = (!input.attachments.is_empty()).then(|| input.attachments.clone());
        let mut wire = context::wire_message(&msg, self.face, true);
        if input.spoken {
            // How to talk matters for this answer only: it is not stored.
            let note = crate::tts::voice_note(&self.cfg.tts);
            match wire.get_mut("content") {
                Some(Value::String(s)) => s.push_str(&format!("\n\n{note}")),
                Some(Value::Array(parts)) => parts.push(json!({ "type": "text", "text": note })),
                _ => {}
            }
        }
        self.em.store_message(msg).await;
        if !self.req.temporary && self.brief.is_none() {
            // Relevant vault facts apply to this turn only: appended to `wire`, never stored.
            if let Some(note) = crate::memory::vault::recall_note(Path::new(&self.cfg.agents.defaults.workspace), &input.text) {
                match wire.get_mut("content") {
                    Some(Value::String(s)) => s.push_str(&format!("\n\n{note}")),
                    Some(Value::Array(parts)) => parts.push(json!({ "type": "text", "text": note })),
                    _ => {}
                }
            }
        }
        self.wire.push(wire);
        self.tell_plan_mode();
    }

    /// Plan mode is the user's business: scheduled work in the chat goes on.
    fn plans(&self) -> bool {
        self.brief.is_none() && (self.joined || !self.req.input.as_ref().is_some_and(|i| is_scheduled(i.origin)))
    }

    /// A plan can be shown for a decision in this turn.
    fn presents(&self) -> bool {
        self.tools.iter().chain(&self.deferred).any(|t| t.pointer("/function/name").and_then(Value::as_str) == Some("present_plan"))
    }

    /// Edits whose check had to wait because a helper still changes files: the
    /// turn that gets its report checks both.
    async fn leave_unchecked(&self, edits: &crate::coding::verify::EditLog) {
        if self.brief.is_none() && self.cfg.tools.coding.verify && edits.has_edits() {
            let files = edits.open_files(&self.cfg.tools.coding, Path::new(&self.req.scope.project_path));
            if !files.is_empty() {
                self.state.subagents.leave_edits(&self.req.session_key, files).await;
            }
        }
    }

    fn tell_plan_mode(&mut self) {
        if self.plans() {
            if let Some(text) = crate::plan_mode::turn_note(&self.state, &self.req.session_key, self.presents()) {
                self.wire.push(note(text));
            }
        }
    }

    /// Makes the conversation shorter when it is getting too long for the
    /// model at `at` in the chain. `must`: the provider has refused it.
    async fn shrink(&mut self, at: usize, must: bool) {
        let rt = self.chain[at.min(self.chain.len() - 1)].clone();
        let b = context::budget(&rt);
        let size = self.size();
        if size <= b.condense_at && !must {
            return;
        }
        // Old tool work first, without a model. Every rewrite costs the
        // provider's cache, so it has to be worth it.
        if must || size > self.condensed_to + b.input / 8 {
            let mut shorter = self.wire.clone();
            if let Some(c) = crate::context_condense::condense(&mut shorter) {
                let gain = c.before - c.after;
                if must || gain > (size / 12).max(2_000) {
                    context::drop_bound_reasoning(&mut shorter);
                    self.wire = shorter;
                    self.meter.rewritten();
                    self.rules_compacted = true;
                    crate::tools::file_state::context_cut(self.reader());
                    self.em.notice(&say!("Condensed older tool steps ({} → {} tokens)", "Đã rút gọn các bước cũ ({} → {} token)", c.before, c.after)).await;
                }
            }
            self.condensed_to = self.size();
        }
        if (self.size() > b.compact_at || must) && self.compact_failures < MAX_COMPACT_FAILURES && !self.stopped() {
            self.compact(&rt, b.input, must).await;
        }
        if self.size() > b.input {
            let dropped = context::squeeze(&mut self.wire, self.fixed, b.input * 9 / 10, &mut self.meter);
            if dropped > 0 {
                self.rules_compacted = true;
                crate::tools::file_state::context_cut(self.reader());
                self.em.notice(&say!("Left out {dropped} older messages to fit the model's context", "Đã bỏ {dropped} tin nhắn cũ để vừa ngữ cảnh của model")).await;
            }
        }
    }

    /// Lets the model replace the older part by a checkpoint.
    async fn compact(&mut self, rt: &ResolvedModelRuntime, input: usize, must: bool) {
        self.em.notice(&say!("Summing up the older part of the conversation", "Đang tóm tắt phần cũ của cuộc trò chuyện")).await;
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
        let done = context::compact(
            &self.state,
            rt,
            Compact {
                session_key: &self.req.session_key,
                temporary: self.temporary_chat(),
                keep: Keep::Tail((input / 6).clamp(2_000, 30_000)),
                live: (!must).then_some(Live { system: &self.system, tools: &self.tools, messages: &kept, size }),
                focus: "",
                cancel: self.cancel.clone(),
            },
        )
        .await;
        match done {
            Ok(Some(archive)) => {
                let (history, _) = context::load(&self.state, &self.req.session_key, self.temporary_chat()).await;
                let notes = context::last_notes(&self.wire);
                self.wire = context::wire_from(&history, &archive, self.face);
                self.archive = archive;
                self.meter.rewritten();
                self.rules_compacted = true;
                self.compact_failures = 0;
                crate::tools::file_state::context_cut(self.reader());
                // The list lives in the app, not in the messages.
                let open = self.open_todos();
                if !open.is_empty() {
                    self.wire.push(note(&format!("Your task list as it stands:\n{}", open.join("\n"))));
                }
                if let Some(path) = crate::plan_mode::accepted_plan(&self.state, &self.req.session_key) {
                    self.wire.push(note(&format!("The plan the user accepted is kept in {path}.")));
                }
                // What was just told is not in the history.
                let told_plan = notes.iter().any(|n| n["content"].as_str().is_some_and(|s| s.contains("# Plan mode")));
                self.wire.extend(notes);
                if !told_plan {
                    self.tell_plan_mode();
                }
                if self.spoken {
                    self.wire.push(note(&crate::tts::voice_note(&self.cfg.tts)));
                }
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
    /// settings changed since this turn read them. The system prompt stays as
    /// it was (for the provider's cache); the reminder and every check follow
    /// the new rules.
    async fn refresh_rules(&mut self) {
        let project = PathBuf::from(&self.req.scope.project_path);
        let now = crate::rules::stamp(&project);
        if now == self.rules_seen {
            return;
        }
        self.rules_seen = now;
        let cfg = self.state.config.read().await.clone();
        let g = crate::rules::Settings::load(&cfg).guard_for(self.rules_local, Some(&project));
        self.guard = if self.brief.is_some() { g.map(|g| g.for_helper()) } else { g };
    }

    /// Answers of this turn are compared with the owner's rules before
    /// anyone sees them. A helper's report is not: the answer made of it is.
    fn checks_rules(&self) -> bool {
        self.brief.is_none() && self.guard.as_ref().is_some_and(|g| g.broken.is_some() || !g.rules.is_empty() && (g.check || crate::rules::has_code_checks(&g.rules)))
    }

    /// Code checks first (no model needed), then the separate check.
    async fn check_rules(&self, content: &str) -> crate::rules::Outcome {
        let Some(g) = self.guard.as_ref() else { return crate::rules::Outcome::Follows };
        if let Some(e) = &g.broken {
            return crate::rules::Outcome::Unchecked(say!("RULES.md could not be read: {e}", "không đọc được RULES.md: {e}"));
        }
        let (text, _) = crate::mood::strip(content);
        let found = crate::rules::code_violations(&text, &g.rules);
        if !found.is_empty() {
            return crate::rules::Outcome::Breaks(found);
        }
        if !g.check {
            return crate::rules::Outcome::Follows;
        }
        let chain = g.checker(&self.cfg, &self.chain);
        crate::rules::check(&self.state, &chain, &g.rules, &self.wire, &text, self.cancel.clone()).await
    }

    fn open_todos(&self) -> Vec<String> {
        if self.req.temporary {
            return Vec::new();
        }
        crate::coding::todo::read(&self.state, &self.req.session_key).into_iter().filter(|t| t.status != "completed").map(|t| format!("- [{}] {}", t.status, t.content)).collect()
    }

    /// Asks the model, shortening the conversation when it turns out to be too
    /// long. `closing`: no more tools, only an answer. `quiet`: nothing of the
    /// reply is shown while it arrives.
    async fn ask(&mut self, closing: bool, quiet: bool) -> Result<Reply, ProviderError> {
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
        let (res, saw_text, saw_reasoning) = loop {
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
            // Answers that are checked against the rules are shown once they
            // passed: nothing of them is streamed (thoughts still are).
            let hold = self.checks_rules();
            let fwd = tokio::spawn(async move {
                let (mut saw_text, mut saw_reasoning) = (false, false);
                // How long the model thought: from its first thought to its
                // first word (or the end of the reply).
                let (mut thought_from, mut thought_to) = (None::<Instant>, None::<Instant>);
                let mut filter = crate::mood::Filter::default();
                while let Some(chunk) = chunk_rx.recv().await {
                    match chunk {
                        StreamChunk::Notice(t) => em.notice(&t).await,
                        _ if quiet => {}
                        StreamChunk::ReasoningDelta(t) => {
                            saw_reasoning = true;
                            thought_from.get_or_insert_with(Instant::now);
                            em.emit(json!({ "event": "reasoning_delta", "turn_phase": "reasoning", "stream_id": rsid, "text": t }), false).await;
                        }
                        StreamChunk::TextDelta(_) if hold => {}
                        StreamChunk::TextDelta(t) => {
                            saw_text = true;
                            if thought_from.is_some() {
                                thought_to.get_or_insert_with(Instant::now);
                            }
                            emit_pieces(&em, &sid, filter.push(&t)).await;
                        }
                        StreamChunk::Reset => {
                            // The thinking time starts again; whether a thought is
                            // kept is decided by the reply that comes through
                            // (Gemini Web resets at the end of every reply).
                            (thought_from, thought_to) = (None, None);
                            filter = crate::mood::Filter::default();
                            em.emit(json!({ "event": "stream_reset", "stream_ids": [sid, rsid] }), false).await;
                        }
                    }
                }
                emit_pieces(&em, &sid, filter.finish()).await;
                let thought = thought_from.map(|from| thought_to.unwrap_or_else(Instant::now).duration_since(from));
                (saw_text, saw_reasoning, thought)
            });
            // The rules' reminder behind every message somebody wrote, and the
            // turn-boundary rule anchor: on the way to the model only, never in
            // the history.
            let reminded;
            let wire: &[Value] = match self.guard.as_ref().and_then(|g| g.reminder.as_deref()) {
                Some(r) => {
                    reminded = crate::rules::with_reminders(&self.wire, r);
                    &reminded
                }
                None => &self.wire,
            };
            let anchored;
            let mut did_anchor = false;
            let wire: &[Value] = match self.guard.as_ref().filter(|g| g.reanchor) {
                Some(g) => {
                    anchored = crate::rules::with_turn_anchor(wire, &g.rules, self.rules_compacted);
                    did_anchor = true;
                    &anchored
                }
                None => wire,
            };
            let res = call_with_recovery(
                &self.state.http,
                &self.state.model_health,
                &chain,
                &self.cfg.agents.defaults.provider_retry_mode,
                &self.system,
                wire,
                &self.tools,
                chunk_tx,
                self.cancel.clone(),
            )
            .await;
            if did_anchor && res.is_ok() {
                self.rules_compacted = false;
            }
            let (saw_text, saw_reasoning, thought) = fwd.await.unwrap_or((false, false, None));
            if let Some(d) = thought {
                self.thought = d;
            }
            let err = match res {
                Err(e) if tries < 3 && !self.stopped() => e,
                r => break (r, saw_text, saw_reasoning),
            };
            tries += 1;
            let helped = match err.kind {
                ErrorKind::Overflow => {
                    let known = err.limit.is_some();
                    for rt in &mut self.chain {
                        model_limits::refresh(rt);
                    }
                    if !known {
                        self.meter.grow();
                    }
                    self.shrink(err.at, true).await;
                    // Whatever is left to do is done without asking.
                    let target = context::budget(&self.chain[err.at.min(self.chain.len() - 1)]).input.min(size * 8 / 10);
                    if self.size() > target {
                        if context::squeeze(&mut self.wire, self.fixed, target, &mut self.meter) > 0 {
                            self.rules_compacted = true;
                        }
                    }
                    self.size() < size * 95 / 100
                }
                // Usually the pictures.
                ErrorKind::TooLarge => {
                    self.meter.rewritten();
                    context::drop_old_images(&mut self.wire, if tries == 1 { 1 } else { 0 })
                }
                _ => false,
            };
            if !helped {
                break (Err(err), saw_text, saw_reasoning);
            }
        };
        self.sequence += 1;
        match res {
            Ok((resp, used)) => {
                // Compared before the count becomes the new measure.
                let cut_warning = model_limits::cut_by_server(&self.chain[used], self.size(), resp.usage.prompt_tokens);
                if cut_warning.is_none() {
                    self.meter.record(self.fixed, &self.wire, &resp.usage);
                }
                Ok(Reply { resp, used, stream_id, r_stream_id, request_id, saw_text, saw_reasoning, cut_warning })
            }
            Err(e) => {
                let phase = if e.kind == ErrorKind::Cancelled || self.stopped() { "cancelled" } else { "failed" };
                self.em.emit(json!({ "event": "model_request", "turn_phase": "activity", "request_id": request_id, "run_id": self.run_id, "phase": phase }), false).await;
                Err(e)
            }
        }
    }

    /// Books the usage of a reply and shows what was not shown yet.
    /// `hidden`: an answer the rules' check turned down, never shown.
    async fn publish(&mut self, r: &mut Reply, resuming: bool, took: Duration, hidden: bool) {
        let used = self.chain[r.used].clone();
        // Moods are events, not text: what is shown, stored and sent back has none.
        let (clean, cues) = crate::mood::strip(&r.resp.content);
        if !cues.is_empty() {
            r.resp.content = clean;
            if !r.saw_text && !hidden {
                emit_pieces(&self.em, &r.stream_id, cues.into_iter().map(crate::mood::Piece::Cue).collect()).await;
            }
        }
        let mut paid = r.resp.usage.clone();
        paid.add(&r.resp.spent);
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
            can_ask: self.can_ask,
            temporary: self.req.temporary && b.is_none(),
            wakes: b.is_none(),
            // At most a third of the request, in characters.
            round_chars: (context::input_budget(&self.chain[0]) * 4 / 3).clamp(12_000, 240_000),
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
    /// Plan mode counts for this turn, and whether it can show a plan.
    plans: bool,
    presents: bool,
    scope: &'a WorkspaceScope,
    cancel: &'a watch::Receiver<bool>,
    /// The tools this turn holds back, for `tool_search`.
    deferred: &'a [Value],
    /// The owner's rules, with what the checks need.
    guard: Option<&'a crate::rules::Guard>,
    cfg: &'a Config,
    chain: &'a [ResolvedModelRuntime],
    wire: &'a [Value],
}

impl TurnHost<'_> {
    /// What a step shows: its name and first argument, or its name alone where
    /// that argument may be words nobody checked (a chat channel under rules,
    /// a step the rules refused, a forbidden phrase in it).
    fn hint(&self, name: &str, args: &Value, refused: bool) -> String {
        let full = format_tool_hint(name, &args.to_string(), self.hint_len);
        let Some(g) = self.guard else { return full };
        let channel = !crate::rules::in_app(&self.em.session_key) && g.holds();
        if refused || channel || !crate::rules::forbidden_in(&full, &g.rules_for(name, args)).is_empty() {
            return name.to_string();
        }
        full
    }
}

#[async_trait::async_trait]
impl Host for TurnHost<'_> {
    async fn started(&self, id: &str, name: &str, args: &Value) {
        self.em.tool_row(id, name, &self.hint(name, args, false), "running").await;
    }

    async fn finished(&self, d: &Done) {
        if !d.file_edits.is_empty() {
            self.em.emit(json!({ "event": "file_edit", "turn_phase": "activity", "edits": d.file_edits }), true).await;
        }
        let refused = !d.ran && d.output.starts_with(crate::rules::REFUSED);
        self.em.tool_row(&d.id, &d.name, &self.hint(&d.name, &d.args, refused), if d.is_error { "error" } else { "done" }).await;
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
            "ask_user" | "present_plan" if self.brief.is_none() => {
                let (state, chat, cancel) = (&self.em.state, &self.em.chat_id, self.cancel.clone());
                let r = if name == "ask_user" { crate::ask_user::run(state, chat, args, cancel).await } else { crate::plan_mode::present(state, chat, args, cancel).await };
                Some(r.map_or_else(|e| crate::tools::err(&e), crate::tools::ok))
            }
            "spawn" if self.brief.is_none() => {
                let c = Spawn { session_key: &self.em.session_key, chat_id: &self.em.chat_id, turn_id: &self.em.turn_id, scope: self.scope, can_ask: self.can_ask, planning: self.planning(), plans: self.plans, cancel: Some(self.cancel), args };
                Some(match self.em.state.subagents.spawn(&self.em.state, c).await {
                    Ok(report) => crate::tools::ok(report),
                    Err(e) if e.starts_with('[') => ToolExecutionResult::error(e),
                    Err(e) => crate::tools::err(&e),
                })
            }
            _ => None,
        }
    }

    async fn vetoes(&self, calls: &[(&str, &Value)]) -> Vec<Option<String>> {
        let Some(g) = self.guard else { return Vec::new() };
        let state = &self.em.state;
        // The rules could not be read: nothing that acts runs.
        if let Some(e) = &g.broken {
            let v = crate::rules::Violation {
                rule: say!("The owner's rules", "Quy tắc của chủ máy"),
                quote: String::new(),
                problem: format!("the owner's rule file could not be read ({e})"),
                fix: "do nothing that changes something or sends something out; tell the user to fix RULES.md in Settings → Rules".into(),
            };
            let found: Vec<Option<String>> = calls.iter().map(|(n, a)| crate::rules::acts(state, n, a).then(|| crate::rules::unchecked(&v.problem))).collect();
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
        // What a rule forbids outright, in code: nothing of it runs. Text sent
        // into a chat channel follows the channels' rules too.
        let mut found: Vec<Option<crate::rules::Violation>> = calls.iter().map(|(n, a)| crate::rules::veto(&g.rules_for(n, a), n, a, self.scope)).collect();
        let mut unchecked: Vec<Option<String>> = vec![None; calls.len()];
        // The rest that changes something or sends something out: one check for the round.
        if g.check_actions {
            let pending: Vec<usize> = (0..calls.len()).filter(|&i| found[i].is_none() && crate::rules::acts(state, calls[i].0, calls[i].1)).collect();
            let into_channel = pending.iter().any(|&i| g.rules_for(calls[i].0, calls[i].1).len() > g.rules.len());
            let rules = if into_channel { g.rules.iter().chain(&g.channel_rules).cloned().collect() } else { g.rules.clone() };
            if !pending.is_empty() && !rules.is_empty() {
                let list: Vec<(String, Value)> = pending.iter().map(|&i| (calls[i].0.to_string(), calls[i].1.clone())).collect();
                let chain = g.checker(self.cfg, self.chain);
                match crate::rules::check_actions(state, &chain, &rules, self.wire, &list, &self.scope.project_path, self.cancel.clone()).await {
                    Ok(blocked) => {
                        for (k, v) in blocked {
                            found[pending[k]] = Some(v);
                        }
                    }
                    // No verdict: nothing runs unchecked, as no answer is shown unchecked.
                    Err(e) => {
                        for &i in &pending {
                            unchecked[i] = Some(crate::rules::unchecked(&e));
                        }
                        self.em.notice(&say!("The next step could not be checked against the rules ({e}), so it did not run", "Không kiểm tra được bước tiếp theo theo quy tắc ({e}) nên bước đó không chạy")).await;
                    }
                }
            }
        }
        let blocked: Vec<crate::rules::Violation> = found.iter().flatten().cloned().collect();
        if !blocked.is_empty() {
            self.em.notice(&say!("A step was stopped because it breaks a rule ({})", "Đã chặn một bước vì trái quy tắc ({})", crate::rules::names(&blocked))).await;
        }
        found.into_iter().zip(unchecked).map(|(v, u)| v.map(|v| crate::rules::refusal(&v)).or(u)).collect()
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
/// came while nothing ran, files that changed since they were read.
fn opening_note(state: &AppState, session_key: &str) -> Option<String> {
    let mut parts = state.take_notes(session_key);
    let changed = crate::tools::file_state::changed_elsewhere(session_key);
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
    let chat_preset = state.db.lock().unwrap().get_metadata(&brief.session_key).get("model_preset").and_then(Value::as_str).map(str::to_string);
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
    let guard = crate::rules::Settings::load(&cfg).guard_for(local_rules, Some(Path::new(&req.scope.project_path))).map(|g| g.for_helper());
    let system = crate::prompt::for_agent(&cfg, &req.scope, &brief.agent, &crate::prompt::model_name(&primary), guard.as_ref().map(|g| g.prompt()).as_deref());
    let fixed = context::estimate_tokens(&system) + tools.iter().map(|t| context::estimate_tokens(&t.to_string())).sum::<usize>();
    crate::tools::file_state::new_turn(&id);
    let (history, archive) = context::load(&state, &req.session_key, Some(&id)).await;
    let mut t = Turn {
        meter: Meter::new(&primary),
        wire: context::wire_from(&history, &archive, false),
        can_ask: brief.can_ask,
        joined: false,
        spoken: false,
        waiting: Vec::new(),
        brief: Some(brief),
        state,
        cfg,
        em,
        chain,
        system,
        tools,
        fixed,
        archive,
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
        guard,
        rules_seen: Vec::new(),
        rules_local: local_rules,
        rules_compacted: false,
        rejected: Vec::new(),
        // A helper's tools are few already: all of them are offered.
        deferred: Vec::new(),
        req,
    };
    let (outcome, text, failure) = work(&mut t).await;
    (TurnResult { outcome: outcome.into(), text, failure }, usage_json(&t.total))
}

/// Model, history, prompt and tools of the turn.
async fn begin(state: Arc<AppState>, req: TurnRequest, em: Emitter, cancel: watch::Receiver<bool>) -> Turn {
    // Waits left over from a turn that ended some other way do not count here.
    let _ = take_waited(&req.chat_id);
    let cfg = state.config.read().await.clone();
    let session_preset = if req.temporary {
        None
    } else {
        remember_project(&req.scope.project_path);
        let db = state.db.lock().unwrap();
        let _ = db.ensure_session(&req.session_key, Some(&req.scope), req.model_preset.as_deref());
        // The model the user picked for this chat stays with it: its helpers,
        // titles and context view go by this.
        if let Some(p) = req.model_preset.as_deref().filter(|p| cfg.agents.defaults.model_presets.contains_key(*p)) {
            if db.get_metadata(&req.session_key).get("model_preset").and_then(Value::as_str) != Some(p) {
                let _ = db.update_metadata(&req.session_key, |m| {
                    m.insert("model_preset".into(), json!(p));
                });
            }
        }
        if let Some(input) = req.input.as_ref().filter(|i| i.origin == InputOrigin::User) {
            let snippet: String = input.text.chars().take(60).collect();
            // One row, not the whole list of sessions on every turn.
            let has_title = db.title_of(&req.session_key).map(|t| !t.trim().is_empty());
            let title = if has_title == Some(true) { None } else { Some(snippet.as_str()) };
            let _ = db.set_title_and_preview(&req.session_key, title, Some(&snippet), now_ms());
        }
        db.get_metadata(&req.session_key).get("model_preset").and_then(Value::as_str).map(ToString::to_string)
    };
    // The chat's own thinking level (temporary chats too); read once per turn,
    // so a change counts from the next one.
    let chat_effort = crate::effort::of_chat(&state, &req.session_key);
    let mut chain = model_chain_for(&cfg, req.model_preset.as_deref().or(session_preset.as_deref()), chat_effort.as_deref());
    // What the model can take: asked, not guessed.
    model_limits::probe_local(&state.http, &chain[0]).await;
    model_limits::learn_in_background(&state.http, &chain[0]);
    // One key for the whole install, not one per chat: the system prompt and
    // the tools are the same in every chat, so a new chat finds them cached
    // (OpenAI routes by key and prefix). It says nothing about the chat.
    let cache_key = format!("puni-{:016x}", crate::tools::file_state::hash(crate::config::data_dir().to_string_lossy().as_bytes()));
    for rt in &mut chain {
        model_limits::refresh(rt);
        rt.cache_key = cache_key.clone();
    }
    let primary = chain[0].clone();

    // Idle compaction: summarize old history once a session has been quiet for a while.
    if !req.temporary && cfg.agents.defaults.session_ttl_minutes > 0 {
        let last = state.db.lock().unwrap().get_messages(&req.session_key).ok().and_then(|m| m.last().map(|m| m.created_at_ms));
        let idle_ms = cfg.agents.defaults.session_ttl_minutes as i64 * 60_000;
        if last.is_some_and(|t| now_ms() - t > idle_ms) {
            let keep = Keep::Tail((context::input_budget(&primary) / 8).clamp(2_000, 12_000));
            let _ = context::compact_session(&state, &req.session_key, &primary, keep, "").await;
        }
    }

    // Rules for parts of the project are told again in every turn: notes are not kept.
    crate::tools::file_state::new_turn(&req.session_key);
    let local = req.session_key.starts_with(crate::events::LOCAL_SESSION_PREFIX);
    // The mascot's feelings come from the model, in local chats.
    let face = crate::mood::active() && local;
    let voice = crate::tts::can_speak(&cfg.tts) && local;
    let origin = req.input.as_ref().map_or(InputOrigin::User, |i| i.origin);
    // A plan can also be finished after a helper has reported, or be spoken about.
    let planning = local && matches!(origin, InputOrigin::User | InputOrigin::Subagent | InputOrigin::Command) && req.chat_id != crate::island::chat_id() && crate::plan_mode::is_on(&state, &req.session_key);
    let can_ask = local && (origin == InputOrigin::User || planning);
    let temp = req.temporary.then_some(req.chat_id.as_str());
    let (history, archive) = context::load(&state, &req.session_key, temp).await;
    for m in &history {
        crate::workspaces::allow_reading(m.media.as_deref().unwrap_or_default());
    }
    let wire = context::wire_from(&history, &archive, face);

    let mut tools = tool_definitions_for_scope(&state, &cfg, Some(&req.scope)).await;
    // In a spoken conversation the answer is the voice: a tool that makes audio
    // files is only in the way, unless a file is what was asked for.
    if voice && req.input.as_ref().is_some_and(|i| i.spoken && !crate::tts::wants_file(&i.text)) {
        tools.retain(|t| t.pointer("/function/name").and_then(Value::as_str) != Some("text_to_speech"));
    }
    if !req.temporary {
        tools.extend(goals::tool_definitions());
    }
    // Always both, also outside plan mode: the list of tools stays the same.
    let asks = can_ask && crate::ask_user::offered(&req.session_key, true, req.input.as_ref().is_some_and(|i| i.spoken));
    if asks {
        tools.extend([crate::ask_user::tool_definition(), crate::plan_mode::tool_definition()]);
    } else if planning {
        tools.push(crate::plan_mode::tool_definition());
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
    if let Some(f) = crate::rules::project_files(Path::new(&req.scope.project_path)).into_iter().find(|f| !f.trusted) {
        if crate::rules::first_mention(&req.session_key, &f) {
            let how = say!("approve it in Settings → Rules to make it count", "vào Cài đặt → Quy tắc để duyệt thì nó mới có hiệu lực");
            let what = if f.changed { say!("changed since it was approved", "đã thay đổi sau khi được duyệt") } else { say!("is not approved yet", "chưa được duyệt") };
            em.notice(&format!("{} {} {what}; {how}.", say!("The rule file", "Tệp quy tắc"), f.path.display())).await;
        }
    }
    let mut must: Vec<&'static str> = Vec::new();
    if planning {
        must.extend(["present_plan", "ask_user"]);
    }
    if req.goal_start_requested || goal.as_ref().is_some_and(Goal::is_active) {
        must.extend(["create_goal", "update_goal"]);
    }
    if req.input.as_ref().is_some_and(|i| {
        let model = i.model_text.as_deref().unwrap_or("");
        i.text.trim_start().starts_with("[Theme]")
            || model.trim_start().starts_with("[Theme]")
            || i.text.contains("ui_theme")
            || model.contains("ui_theme")
    }) {
        must.push("ui_theme");
    }
    if req.input.as_ref().is_some_and(|i| {
        let model = i.model_text.as_deref().unwrap_or("");
        i.text.trim_start().starts_with("[Crew]")
            || model.trim_start().starts_with("[Crew]")
            || i.text.contains("/crew")
            || model.contains("/crew")
            || i.text.contains("crew")
            || model.contains("crew")
    }) {
        must.push("crew");
    }
    let opts = crate::prompt::Options {
        include_memory: !req.temporary,
        // Scheduled work has its own task; the goal waits for the user.
        goal_guidance: goals::runtime_guidance(goal.as_ref().filter(|_| !is_scheduled(origin)), req.goal_start_requested),
        face,
        voice,
        can_ask: asks,
        mcp: crate::prompt::mcp_note(&state).await,
        model: crate::prompt::model_name(&primary),
        lean: None,
        must: must.clone(),
        rules: guard.as_ref().map(|g| g.prompt()),
    };
    let input = context::input_budget(&primary);
    // What every request carries; the rest waits behind tool_search.
    let mcp_held = crate::tools::mcp_deferred(&state).await;
    let mut offer = crate::tools::offer(tools, crate::tools::is_code_project(&req.scope.project_path), &must, mcp_held);
    // MCP tools behind tool_search run as themselves, called by name or through call_tool.
    if mcp_held {
        offer.deferred.extend(state.mcp.openai_tool_definitions().await);
    }
    let crate::prompt::Fixed { parts, tools, tokens: fixed } = crate::prompt::fit(&cfg, &req.scope, opts, offer.core, input);
    let system = crate::prompt::join(&parts);

    let mut t = Turn {
        meter: Meter::new(&primary),
        brief: None,
        state,
        cfg,
        em,
        chain,
        system,
        tools,
        fixed,
        wire,
        archive,
        face,
        can_ask,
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
        guard,
        rules_seen: Vec::new(),
        rules_local: crate::rules::in_app(&req.session_key),
        rules_compacted: false,
        rejected: Vec::new(),
        deferred: offer.deferred,
        req,
    };
    // After a pause the provider's cache is cold and all of this is paid for
    // again anyway: the moment to leave out old tool work for nothing.
    let cold = history.last().is_some_and(|m| now_ms() - m.created_at_ms > 6 * 60_000);
    if cold && t.size() > (input * 35 / 100).min(60_000) {
        if crate::context_condense::condense(&mut t.wire).is_some() {
            crate::tools::file_state::context_cut(&t.req.session_key);
            t.meter.rewritten();
            t.rules_compacted = true;
        }
        t.condensed_to = t.size();
    }
    t
}

/// The loop: ask, run tools, ask again, until there is nothing left to do.
/// Returns the outcome, the last answer and the error, if it failed.
async fn work(t: &mut Turn) -> (&'static str, String, Option<String>) {
    let mut final_text = String::new();
    if let Some(text) = opening_note(&t.state, &t.req.session_key) {
        t.wire.push(note(&text));
    }
    match t.req.input.clone() {
        Some(input) => t.accept(&input).await,
        None => {
            t.em.notice(&say!("Resuming the interrupted turn", "Đang làm tiếp lượt bị ngắt")).await;
            t.wire.push(note("The previous turn was interrupted before it was finished. Go on from where it stopped; do not repeat what has succeeded already."));
            t.tell_plan_mode();
        }
    }
    let prompt = t.req.input.as_ref().map(|i| i.text.clone()).unwrap_or_default();

    // A limit written into an agent's definition is meant as it stands; the
    // general one grows with the work.
    let own_limit = t.brief.as_ref().and_then(|b| b.agent.max_rounds);
    let mut ledger = Ledger::new(own_limit.unwrap_or(t.cfg.agents.defaults.max_tool_iterations), own_limit.is_some());
    let coding = t.cfg.tools.coding.clone();
    let mut edits = crate::coding::verify::EditLog::default();
    let mut force_answer: Option<String> = None;
    let mut todos_written = false;
    let mut todo_poked = false;
    let mut record = crate::coding::claims::Record::default();
    let mut claim_poked = false;
    // The question whether everything is done: asked once, and only for work
    // that was large enough to forget a part of it.
    let mut asked_if_done = false;
    // Steps the owner's rules stopped in this turn: a model that keeps looking
    // for another way around a rule is made to answer instead.
    let mut refused_by_rules = 0usize;
    let mut quiet = false;
    let (mut rounds, mut file_changes) = (0u32, 0u32);
    let mut log = goals::WorkLog::default();
    let mut behind = Behind::default();
    // What was asked for: behind a command stands a longer text than was typed.
    let request_text = t.req.input.as_ref().map(|i| i.model_text.clone().unwrap_or_else(|| i.text.clone())).unwrap_or_default();
    log.input(true, &request_text);
    // Reviewed once for every time it was declared complete.
    let mut reviewed = true;
    // Answers sent back because they broke one of the owner's rules, in a row.
    let mut rewrites = 0u32;

    loop {
        if t.stopped() {
            return ("cancelled", final_text, None);
        }
        t.refresh_rules().await;
        // Messages sent while we were working are read before the next model call.
        for input in take_pending(&t.state, &t.req.chat_id) {
            t.accept(&input).await;
            log.input(input.origin == InputOrigin::User, &input.text);
            if input.origin == InputOrigin::Command {
                let text = input.model_text.as_deref().unwrap_or("");
                let id = text.split("\nsession_id: ").nth(1).and_then(|r| r.split_whitespace().next()).unwrap_or("");
                behind.ended(id, text, file_changes, &mut record, &mut edits);
            }
            ledger.new_input();
        }
        t.shrink(0, false).await;

        let closing = ledger.rounds_left() == 0 || force_answer.is_some();
        if closing {
            let text = force_answer.take().unwrap_or_else(|| format!(
                "You have used the {} tool rounds this request may have. Do not call tools any more. {}",
                ledger.used(),
                if t.brief.is_some() { "Write your report now from what you know, and say what is missing in it." } else { "Say what is finished, what is left, and how to go on." }
            ));
            t.wire.push(note(&text));
        }

        // --- model call ---
        let asked = Instant::now();
        let was_quiet = std::mem::take(&mut quiet);
        let mut r = match t.ask(closing, was_quiet || t.unattended()).await {
            Ok(r) => r,
            Err(e) if e.kind == ErrorKind::Cancelled || t.stopped() => return ("cancelled", final_text, None),
            Err(e) => {
                let rt = t.chain[e.at.min(t.chain.len() - 1)].clone();
                if t.books_usage() {
                    let _ = t.state.db.lock().unwrap().record_usage(&rt.provider_name, &rt.model, t.source(), 0, 0, 0, 0, true, asked.elapsed().as_millis() as i64);
                }
                let label = crate::registry::find_provider_spec(&rt.provider_name).map(|s| s.label.to_string()).unwrap_or_else(|| rt.provider_name.clone());
                let text = e.for_user(&label, &rt.model);
                // A scheduled run is tried again; `cron_run` tells the user when that is no use.
                if !t.unattended() {
                    t.em.emit(json!({ "event": "message", "turn_phase": "answer", "text": text, "render_as": "text" }), true).await;
                }
                return ("failed", final_text, Some(text));
            }
        };
        // The model's own time, without the rules' check that may follow.
        let took = asked.elapsed();
        let prepared = turn_tools::prepare(&t.tools, &t.deferred, &mut r.resp.tool_calls, r.resp.finish_reason == "length");
        let has_tools = !r.resp.tool_calls.is_empty() && !closing;
        // "OK": everything is done, and the answer given before stands.
        let stands = was_quiet && !has_tools && (r.resp.content.trim().is_empty() || r.resp.content.trim().trim_matches(['.', '*', '`', '"']).eq_ignore_ascii_case("ok"));
        if stands {
            r.resp.content.clear();
            r.saw_reasoning = false;
        }
        // The owner's rules: an answer is compared with them before anyone sees it.
        if !has_tools && !stands && t.checks_rules() && !r.resp.content.trim().is_empty() {
            match t.check_rules(&r.resp.content).await {
                // Stopped meanwhile: what was not checked is not shown.
                _ if t.stopped() => {
                    t.publish(&mut r, false, took, true).await;
                    return ("cancelled", final_text, None);
                }
                crate::rules::Outcome::Follows => rewrites = 0,
                crate::rules::Outcome::Breaks(v) if rewrites < t.guard.as_ref().map_or(0, |g| g.max_rewrites) => {
                    rewrites += 1;
                    t.publish(&mut r, false, took, true).await;
                    t.em.notice(&say!("The answer broke a rule ({}); it is being written again", "Câu trả lời chưa đúng quy tắc ({}); đang viết lại", crate::rules::names(&v))).await;
                    let mut draft = r.resp.assistant_message();
                    if let Some(o) = draft.as_object_mut() {
                        o.remove("tool_calls");
                    }
                    let told = note(&crate::rules::rewrite_note_for(&v, t.guard.as_ref().map(|g| g.rules.as_slice()).unwrap_or(&[])));
                    t.rejected.push(r.resp.content.clone());
                    t.wire.push(draft);
                    t.wire.push(told);
                    continue;
                }
                // Written again and still against a rule: it is never shown
                // (a model told to keep a forbidden promise did keep it, December 2026).
                crate::rules::Outcome::Breaks(v) => {
                    rewrites = 0;
                    r.resp.content = t.guard.as_ref().map(|g| g.fallback_text()).unwrap_or_default();
                    // The rules' names only: the checker's words may quote the draft.
                    t.em.notice(&say!("The answer still broke a rule and was replaced ({})", "Câu trả lời vẫn sai quy tắc nên đã được thay ({})", crate::rules::names(&v))).await;
                }
                // No verdict, even after asking again: an answer nobody could
                // check is not shown or sent, in the app or a channel. The
                // owner wanted the rules to hold every time (December 19, 2026).
                crate::rules::Outcome::Unchecked(e) => {
                    r.resp.content = t.guard.as_ref().map(|g| g.fallback_text()).unwrap_or_default();
                    t.em.notice(&say!(
                        "The answer could not be checked against the rules ({e}), so it was not shown. Another checking model can be chosen in Settings → Rules.",
                        "Không kiểm tra được câu trả lời theo quy tắc ({e}) nên không hiện ra. Có thể chọn model kiểm tra khác trong Cài đặt → Quy tắc."
                    ))
                    .await;
                }
            }
        }
        // Words that come with tool calls are shown and sent to channels too:
        // a forbidden phrase in them never is, and a customer sees only
        // answers that were checked.
        if has_tools && t.checks_rules() && !r.resp.content.trim().is_empty() {
            if let Some(g) = t.guard.as_ref() {
                let (words, _) = crate::mood::strip(&r.resp.content);
                if g.broken.is_some() || !crate::rules::forbidden_in(&words, &g.rules).is_empty() || (g.check && !crate::rules::in_app(&t.req.session_key)) {
                    r.resp.content.clear();
                }
            }
        }
        t.publish(&mut r, has_tools, took, false).await;
        if stands {
            if !has_pending(&t.state, &t.req.chat_id) {
                t.leave_unchecked(&edits).await;
                return (if t.stopped() { "cancelled" } else { "completed" }, final_text, None);
            }
            continue;
        }

        if !has_tools {
            // --- an answer ---
            let mut text = r.resp.content.clone();
            if text.trim().is_empty() {
                // Stopped by the owner's rules: never invite "continue", which
                // would only send the model after the forbidden step again.
                text = if refused_by_rules >= 3 {
                    say!(
                        "This was not done: the owner's rules forbid it, and {} attempts were stopped before they ran. Nothing the rules forbid has been changed.",
                        "Việc này không được làm: quy tắc của chủ máy cấm, và {} lần thử đã bị chặn trước khi chạy. Không có gì trái quy tắc bị thay đổi.",
                        refused_by_rules
                    )
                } else if closing {
                    say!("I stopped after {} tool rounds before the task was finished. Write \"continue\" to let me go on.", "Tôi dừng sau {} lượt công cụ mà chưa xong việc. Nhắn \"làm tiếp\" để tôi làm tiếp.", ledger.used())
                } else {
                    say!("The model gave no answer, although it was asked several times. Send the message again, or choose another model.", "Model không trả lời dù đã hỏi lại vài lần. Gửi lại tin nhắn, hoặc chọn model khác.")
                };
                t.em.emit(json!({ "event": "message", "turn_phase": "answer", "text": text }), true).await;
            }
            final_text = text.clone();
            let mut assistant = r.resp.assistant_message();
            assistant["content"] = json!(text);
            if let Some(o) = assistant.as_object_mut() {
                o.remove("tool_calls");
            }
            t.wire.push(assistant);
            t.em.store_message(message("assistant", text.clone())).await;
            if !t.req.temporary {
                let preview: String = text.chars().take(120).collect();
                let _ = t.state.db.lock().unwrap().set_title_and_preview(&t.req.session_key, None, Some(&preview), now_ms());
            }

            if t.stopped() {
                return ("cancelled", final_text, None);
            }
            // A subagent is done with its report: the main agent checks the work.
            if t.brief.is_some() {
                return ("completed", final_text, None);
            }
            for p in t.state.subagents.take_edits(&t.req.session_key).await {
                edits.record_edit(&p, "");
                log.edited(&p);
            }
            // Verify gate: the turn edited code; run the project's check and the
            // tests of those files before it ends.
            let writing = t.state.subagents.writing_for(&t.req.session_key).await;
            if coding.verify && edits.has_edits() && !closing && !writing {
                let host = CheckHost { t, passed: Default::default(), row: Default::default() };
                let failed = crate::coding::verify::gate(&mut edits, &coding, Path::new(&t.req.scope.project_path), &host).await;
                for c in host.passed.into_inner().unwrap() {
                    record.built();
                    record.command(&c);
                }
                if t.stopped() {
                    return ("cancelled", final_text, None);
                }
                if let Some(text) = failed {
                    t.wire.push(note(&text));
                    ledger.grant(8);
                    continue;
                }
            }
            // "All tests pass", but none ran after the last change.
            if coding.verify && !claim_poked && !closing {
                if let Some(text) = crate::coding::claims::unproven(&text, &record) {
                    claim_poked = true;
                    t.wire.push(note(&text));
                    continue;
                }
            }
            // The plan this turn wrote still has open items: one reminder.
            if coding.todo && todos_written && !todo_poked && !closing {
                let open = t.open_todos();
                if !open.is_empty() {
                    todo_poked = true;
                    t.wire.push(note(&format!(
                        "Your task list still has open items:\n{}\nFinish them now, or bring the list up to date with todo_write: mark what is done, take out what no longer applies and say why.",
                        open.join("\n")
                    )));
                    continue;
                }
            }
            // New messages arrived meanwhile: answer them in this turn.
            if has_pending(&t.state, &t.req.chat_id) {
                continue;
            }
            let has_goal = !t.req.temporary && goals::read_goal(&t.state, &t.req.session_key).is_some_and(|g| g.is_active());
            if coding.double_check && !asked_if_done && !closing && !writing && !has_goal && file_changes >= 3 && rounds >= 6 && !request_text.trim().is_empty() {
                asked_if_done = true;
                quiet = true;
                let request: String = request_text.chars().take(2_000).collect();
                t.wire.push(note(&format!(
                    "Before you end, go through the request once more, point by point:\n\n{request}\n\nIs every part of it done, and shown by something other than your own words? Does it hold for other inputs than the one you tried? If something is missing, do it now. If everything holds, answer with the single word OK: the answer you gave stands."
                )));
                continue;
            }
            // Scheduled work does not take up what the user has on hold.
            let goal = if t.req.temporary || !t.plans() { None } else { goals::read_goal(&t.state, &t.req.session_key) };
            // The agent does not have the last word on its own goal.
            if let Some(mut g) = goal.clone().filter(|g| g.status == "complete" && !reviewed && !closing) {
                reviewed = true;
                t.em.notice(&say!("Checking whether the goal is reached", "Đang kiểm tra xem mục tiêu đã đạt chưa")).await;
                let checks = edits.report();
                let judged = goals::judge(&t.state, &t.chain, &g, &log.evidence(&final_text, &checks), t.cancel.clone()).await;
                if t.stopped() {
                    return ("cancelled", final_text, None);
                }
                let settled = goals::settle(&mut g, judged.as_ref());
                goals::write_goal(&t.state, &t.req.session_key, Some(&g));
                goals::publish(&t.state, &t.req.chat_id, Some(&g)).await;
                match settled {
                    goals::Settled::Done(None) => {}
                    goals::Settled::Done(Some(line)) => t.em.notice(&line).await,
                    goals::Settled::GoOn { model, user } => {
                        t.em.notice(&user).await;
                        t.wire.push(note(&model));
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
                    t.leave_unchecked(&edits).await;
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
                    t.wire.push(note(&goals::continuation_prompt(&g, &open)));
                    ledger.new_input();
                    continue;
                }
            }
            t.leave_unchecked(&edits).await;
            return ("completed", final_text, None);
        }

        // --- tool round ---
        // Reasoning, thinking signatures and encrypted reasoning go back to the
        // model for the rest of this turn; history keeps only text and calls.
        let assistant = r.resp.assistant_message();
        let mut stored = message("assistant", r.resp.content.clone());
        stored.tool_calls = assistant.get("tool_calls").cloned();
        t.wire.push(assistant);
        t.em.store_message(stored).await;

        // The name each call has in the history (`call_tool` for a held-back tool).
        let wire_names: std::collections::HashMap<String, String> = r.resp.tool_calls.iter().map(|c| (c.id.clone(), c.name.clone())).collect();
        let host = TurnHost { em: &t.em, hint_len: t.cfg.agents.defaults.tool_hint_max_length as usize, brief: t.brief.as_ref(), can_ask: t.can_ask, plans: t.plans(), presents: t.presents(), scope: &t.req.scope, cancel: &t.cancel, deferred: &t.deferred, guard: t.guard.as_ref(), cfg: &t.cfg, chain: &t.chain, wire: &t.wire };
        let done = turn_tools::run_round(&t.worker(&prompt), &host, &r.resp.tool_calls, &prepared, &t.cancel).await;
        rounds += 1;
        let mut images: Vec<(String, String)> = Vec::new();
        for d in &done {
            if !d.file_edits.is_empty() || !d.touched.is_empty() {
                record.edited();
                file_changes += 1;
            }
            if d.name == "exec" && !d.is_error && d.output.contains("Exit code: 0") {
                record.command(d.args.get("command").and_then(Value::as_str).unwrap_or(""));
            }
            if d.name == "exec" {
                behind.started(d, &t.req.scope, file_changes);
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
                reviewed = false;
            }
            if !d.is_error {
                note_coding_tool(&t.em, &t.req.scope, d, &mut edits, &mut todos_written).await;
            }
        }
        // Images from tools (read_file, web_fetch) go to the model as one
        // user message after the results; history keeps only the text.
        if !images.is_empty() {
            context::push_tool_images(&mut t.wire, &images);
        }
        // What the project says about the files that were just opened or changed.
        if coding.project_instructions {
            let files: Vec<PathBuf> = done.iter().filter(|d| !d.is_error).flat_map(|d| crate::coding::nested::files_of(&d.name, &d.args, &t.req.scope)).collect();
            if !files.is_empty() {
                let (project, reader) = (PathBuf::from(&t.req.scope.project_path), t.reader().to_string());
                if let Ok(Some(text)) = tokio::task::spawn_blocking(move || crate::coding::nested::for_files(&project, &reader, &files)).await {
                    t.wire.push(note(&text));
                }
            }
        }
        // Going in circles: say so, then make the model answer.
        let outcomes: Vec<CallOutcome> = done
            .iter()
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
            Verdict::Nudge(text) => t.wire.push(note(&text)),
            Verdict::Stop(text) => {
                t.em.notice(&say!("The work was going in circles; asking for an answer now", "Công việc đang lặp lại mà không có gì mới; yêu cầu trả lời ngay")).await;
                force_answer = Some(text);
            }
        }
        refused_by_rules += done.iter().filter(|d| !d.ran && d.output.starts_with(crate::rules::REFUSED)).count();
        if refused_by_rules >= 3 && force_answer.is_none() {
            force_answer = Some(format!(
                "The owner's rules have stopped {refused_by_rules} of your steps in this turn. Stop looking for another way to do it: no command, tool or detour may do what a rule forbids. Tell the user in one or two sentences what the rules do not allow, and offer what they do."
            ));
        }
    }
}

/// Events, bookkeeping and the next turn, if something is waiting.
async fn finish(t: Turn, outcome: &'static str, final_text: String, failure: Option<String>) -> TurnResult {
    let quiet = t.unattended() && (failure.is_some() || crate::automation::report(&final_text).is_none());
    let Turn { state, req, cfg, em, chain, started, total, round_usages, waiting, .. } = t;
    let chat_id = req.chat_id.clone();
    if outcome == "cancelled" {
        // Stop means stop: what still runs does not start a new turn.
        state.exec_sessions.set_report(&req.session_key, crate::exec_sessions::Report::Hold).await;
        state.subagents.cancel_session(&state, &req.session_key).await;
        state.add_note(&req.session_key, "The user stopped the previous turn before it was finished. Do not simply go on with it: see what they want now.".into());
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
        "context_window_tokens": chain[0].context_window_tokens,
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
        let leftover = take_pending(&state, &chat_id);
        if active.get(&chat_id).is_some_and(|a| a.turn_id == req.turn_id) {
            active.remove(&chat_id);
        }
        leftover
    };
    state.send_to_chat(&chat_id, &json!({ "event": "goal_status", "chat_id": chat_id, "turn_id": req.turn_id, "status": "idle" })).await;
    state.broadcast_all(&json!({ "event": "sessions_changed" })).await;

    // Inputs that arrived after the last check start a fresh turn. After Stop
    // only what the user wrote does.
    let mut inputs = leftover.into_iter().filter(|i| outcome != "cancelled" || i.origin == InputOrigin::User);
    if let Some(first) = inputs.next() {
        let rest: Vec<TurnInput> = inputs.collect();
        if !rest.is_empty() {
            state.pending.lock().unwrap().insert(chat_id.clone(), rest);
        }
        let next = TurnRequest {
            chat_id: chat_id.clone(),
            session_key: req.session_key.clone(),
            turn_id: uuid::Uuid::new_v4().simple().to_string(),
            input: Some(first),
            scope: req.scope.clone(),
            temporary: req.temporary,
            model_preset: req.model_preset.clone(),
            record_events: req.record_events,
            goal_start_requested: false,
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
/// counts when its result comes later: what ran, where, and how many files had
/// been changed by then.
#[derive(Default)]
struct Behind(std::collections::HashMap<String, (String, PathBuf, u32)>);

impl Behind {
    fn started(&mut self, d: &Done, scope: &WorkspaceScope, changes: u32) {
        // The last one: the command's own output may say anything.
        if let Some(id) = d.output.rsplit_once("Process running. session_id: ").and_then(|(_, r)| r.split_whitespace().next()) {
            let command = d.args.get("command").and_then(Value::as_str).unwrap_or("").to_string();
            self.0.insert(id.to_string(), (command, command_folder(d, scope), changes));
        }
    }

    fn ended(&mut self, id: &str, output: &str, changes: u32, record: &mut crate::coding::claims::Record, edits: &mut crate::coding::verify::EditLog) {
        if !output.contains("Exit code: ") {
            return;
        }
        let Some((command, cwd, before)) = self.0.remove(id) else { return };
        if output.contains("Exit code: 0") && before == changes {
            record.command(&command);
            edits.note_command(&cwd, &command);
        }
    }
}

/// The folder an `exec` call ran in.
fn command_folder(d: &Done, scope: &WorkspaceScope) -> PathBuf {
    let given = d.args.get("working_dir").and_then(Value::as_str).filter(|d| !d.trim().is_empty());
    given.and_then(|d| crate::workspaces::resolve_scoped_path(d, scope).ok()).unwrap_or_else(|| PathBuf::from(&scope.project_path))
}

/// Bookkeeping after a successful tool call: plan events, and shell commands
/// that already checked the code.
async fn note_coding_tool(em: &Emitter, scope: &WorkspaceScope, d: &Done, edits: &mut crate::coding::verify::EditLog, todos_written: &mut bool) {
    match d.name.as_str() {
        "todo_write" => {
            if let Ok(items) = crate::coding::todo::parse(&d.args) {
                *todos_written = true;
                em.emit(crate::coding::todo::event(&items), true).await;
            }
        }
        "exec" => {
            let cmd = d.args.get("command").and_then(Value::as_str).unwrap_or("");
            if d.output.contains("Exit code: 0") {
                edits.note_command(&command_folder(d, scope), cmd);
            }
        }
        _ => {}
    }
}

/// Lets the verify gate run its commands and show its steps in this turn.
struct CheckHost<'a> {
    t: &'a Turn,
    /// Commands that ended well.
    passed: std::sync::Mutex<Vec<String>>,
    row: std::sync::Mutex<String>,
}

#[async_trait::async_trait]
impl crate::coding::verify::GateHost for CheckHost<'_> {
    async fn run(&self, root: &Path, command: &str, secs: u64) -> crate::coding::verify::CheckRun {
        let r = crate::coding::verify::run_check(&self.t.state, &self.t.cfg, root, command, secs, &self.t.cancel).await;
        if r.code == Some(0) {
            self.passed.lock().unwrap().push(command.to_string());
        }
        r
    }

    async fn step(&self, command: &str, status: &str) {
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
        self.t.stopped()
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
        let mine = TurnInput::user("sửa lại câu này".into(), vec![], vec![]);
        let cron = TurnInput::background(InputOrigin::Cron, "nhắc việc".into(), "nhắc việc".into());
        let (mine_id, cron_id) = (mine.input_id.clone(), cron.input_id.clone());
        state.pending.lock().unwrap().insert("c".into(), vec![mine, cron]);
        // Not someone else's input, not twice.
        assert_eq!(unqueue(&state, "c", &cron_id), None);
        assert_eq!(unqueue(&state, "c", &mine_id).as_deref(), Some("sửa lại câu này"));
        assert_eq!(unqueue(&state, "c", &mine_id), None);
        assert_eq!(state.pending.lock().unwrap().get("c").map(Vec::len), Some(1));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn waits_that_overlap_count_once() {
        let chat = format!("w-{}", uuid::Uuid::new_v4().simple());
        let first = waiting(&chat);
        std::thread::sleep(Duration::from_millis(60));
        let second = waiting(&chat);
        std::thread::sleep(Duration::from_millis(60));
        drop(first);
        std::thread::sleep(Duration::from_millis(60));
        drop(second);
        let waited = take_waited(&chat);
        // 180 ms of cards on screen, not 60 + 120 + 120.
        assert!(waited >= Duration::from_millis(170) && waited < Duration::from_millis(280), "{waited:?}");
        assert_eq!(take_waited(&chat), Duration::ZERO);
    }
}
