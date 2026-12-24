//! Turns stored and live agent events into the items the chat view draws.

use punibot_core::db::StoredMessage;
use punibot_core::events::{AgentEvent, AnswerInfo, ToolEventInfo};
use punibot_core::plan_mode::Proposed;
use punibot_core::session_search::Passage;
use serde_json::Value;

#[derive(Debug, Clone, PartialEq)]
pub enum ToolStatus {
    Running,
    Done,
    Error,
    /// A rule of the owner stopped it.
    Stopped,
}

#[derive(Debug, Clone)]
pub enum Item {
    User {
        text: String,
        attachments: Vec<String>,
        /// When the message was sent (0 for local echoes of commands).
        created_at_ms: i64,
    },
    Assistant { stream_id: String, text: String, streaming: bool },
    /// What the model thought: when it began (ms since the epoch, 0 unknown)
    /// and how long it took (`ms`, 0 while it runs or when unknown).
    Reasoning { stream_id: String, text: String, streaming: bool, started_ms: i64, ms: i64 },
    /// A tool call. `id` tells calls apart that run at the same time (empty in
    /// events stored by earlier versions). Start and end in ms since the
    /// epoch, 0 when not known.
    Tool { id: String, name: String, hint: String, status: ToolStatus, started_ms: i64, ended_ms: i64 },
    /// A file written or edited by a tool: `path +N −M`, the path, a unified
    /// diff, and precomputed `+`/`−` line counts.
    FileEdit { summary: String, path: String, diff: String, added: usize, removed: usize },
    /// A question of the agent with the user's answer. `outcome`: "answered",
    /// "dismissed", "timeout" or "stopped"; `words`: one answer to all of it.
    Asked { answers: Vec<AnswerInfo>, words: String, outcome: String, text: String },
    /// A plan the agent presented. `outcome` is empty until the user decided.
    Plan { plan: Proposed, outcome: String, remarks: String },
    /// Reply to a command (`/status`, …).
    Notice { text: String },
    /// The end of a turn that worked a while: how long it took and when it
    /// ended (ms since the epoch); `stopped` when the user stopped it.
    TurnDone { worked_ms: i64, at_ms: i64, stopped: bool },
    /// A line from the runtime: retrying, switching model, continuing a goal, …
    Status { text: String },
    Error { text: String },
}

impl Item {
    /// The main text of the item (used to decide which fallback fonts to load).
    pub fn text(&self) -> &str {
        match self {
            Item::User { text, .. }
            | Item::Assistant { text, .. }
            | Item::Reasoning { text, .. }
            | Item::Asked { text, .. }
            | Item::Notice { text }
            | Item::Status { text }
            | Item::Error { text } => text,
            Item::Tool { hint, .. } => hint,
            Item::FileEdit { summary, .. } => summary,
            Item::Plan { plan, .. } => &plan.plan,
            Item::TurnDone { .. } => "",
        }
    }
}

/// Calls that are drawn as what they ask, not as a step of the work.
fn asks_the_user(tool: &str) -> bool {
    matches!(tool, "ask_user" | "present_plan")
}

/// The text of a message without its `[Attached file: …]` lines, and the files.
pub fn split_attachments(text: &str) -> (std::borrow::Cow<'_, str>, Vec<String>) {
    const MARK: &str = "[Attached file: ";
    if !text.contains(MARK) {
        return (std::borrow::Cow::Borrowed(text), Vec::new());
    }
    let mut files = Vec::new();
    let body: Vec<&str> = text
        .lines()
        .filter(|l| match l.trim().strip_prefix(MARK).and_then(|r| r.strip_suffix(']')) {
            Some(path) => {
                files.push(path.to_string());
                false
            }
            None => true,
        })
        .collect();
    (std::borrow::Cow::Owned(body.join("\n").trim_end().to_string()), files)
}

#[derive(Debug, Default, Clone)]
pub struct Thread {
    pub items: Vec<Item>,
    /// Bumped whenever `items`, `queued`, `interrupted`, or `context_tokens` changes.
    pub revision: u64,
    /// Tokens sent in the latest model request and the model's context window.
    pub context_tokens: Option<(i64, u64)>,
    /// Messages waiting to be read by the running turn: (input id, text).
    pub queued: Vec<(String, String)>,
    /// The stored history ends inside a turn that never finished.
    pub interrupted: bool,
    /// The agent's task list from its latest `todo_write`.
    pub todos: Vec<Todo>,
    /// The turn the last event belonged to, and the item where it began
    /// (what a turn did is counted from there).
    turn: (String, usize),
}

/// One item of the agent's task list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Todo {
    pub content: String,
    /// "pending", "in_progress" or "completed".
    pub status: String,
    pub active_form: String,
}

/// Lines added and removed, as the diff view draws them (core writes no
/// file headers, so a removed "-- comment" line is a line too).
fn diff_counts(diff: &str) -> (usize, usize) {
    crate::diffs::parse(diff).iter().fold((0, 0), |(a, r), row| match row.kind {
        crate::diffs::Kind::Added => (a + 1, r),
        crate::diffs::Kind::Removed => (a, r + 1),
        _ => (a, r),
    })
}

fn file_edit_summary(edit: &Value) -> String {
    let full = edit.get("path").or_else(|| edit.get("file_path")).and_then(Value::as_str).unwrap_or("?");
    // The file name is enough in the row; the full path is in the tooltip.
    let path = full.rsplit(['/', '\\']).find(|s| !s.is_empty()).unwrap_or(full);
    let added = edit.get("added").or_else(|| edit.get("lines_added")).and_then(Value::as_i64);
    let removed = edit.get("deleted").or_else(|| edit.get("removed")).and_then(Value::as_i64);
    match (added, removed) {
        (Some(a), Some(r)) => format!("{path}  +{a} −{r}"),
        _ => path.to_string(),
    }
}

impl Thread {
    pub fn from_events(events: &[Value]) -> Self {
        let mut t = Thread::default();
        let mut open_turn = false;
        for e in events {
            let ev = AgentEvent::from_value(e);
            match &ev {
                AgentEvent::UserMessage { .. } => open_turn = true,
                AgentEvent::TurnEnd { .. } => open_turn = false,
                _ => {}
            }
            t.apply_stored(&ev, e);
        }
        t.interrupted = open_turn;
        // Anything still marked live in stored history was interrupted.
        for item in &mut t.items {
            match item {
                Item::Assistant { streaming, .. } | Item::Reasoning { streaming, .. } => *streaming = false,
                Item::Tool { status, .. } if *status == ToolStatus::Running => *status = ToolStatus::Error,
                _ => {}
            }
        }
        t.revision = t.revision.wrapping_add(1);
        t
    }

    /// History of a chat that came in from an external channel (only plain messages are stored).
    pub fn from_messages(messages: &[StoredMessage]) -> Self {
        let mut t = Thread::default();
        for m in messages {
            match m.role.as_str() {
                "user" => t.items.push(Item::User {
                    text: m.content.clone(),
                    attachments: m.media.clone().unwrap_or_default(),
                    created_at_ms: m.created_at_ms,
                }),
                "assistant" if !m.content.trim().is_empty() => {
                    t.items.push(Item::Assistant { stream_id: String::new(), text: m.content.clone(), streaming: false })
                }
                _ => {}
            }
        }
        t.revision = t.revision.wrapping_add(1);
        t
    }

    pub fn push_user_echo(&mut self, text: String) {
        self.items.push(Item::User { text, attachments: vec![], created_at_ms: 0 });
        self.revision = self.revision.wrapping_add(1);
    }

    /// The plan at the end of the chat that the user has not decided on.
    pub fn open_plan(&self) -> Option<&Proposed> {
        self.items.iter().rev().take_while(|i| !matches!(i, Item::User { .. })).find_map(|i| match i {
            Item::Plan { plan, outcome, .. } => Some(outcome.is_empty().then_some(plan)),
            _ => None,
        })?
    }

    /// The item of a message the search found, by its words. Where they were said
    /// more than once the time decides: answers have none here, but stand after
    /// a message of the user that has one.
    pub fn item_of(&self, p: &Passage) -> Option<usize> {
        let of_user = p.role == "user";
        let part = p.text.trim_matches('…').trim();
        let (mut since, mut found) = (0, None);
        for (i, item) in self.items.iter().enumerate() {
            let text = match item {
                Item::User { text, created_at_ms, .. } => {
                    since = since.max(*created_at_ms);
                    Some(text).filter(|_| of_user)
                }
                Item::Assistant { text, .. } => Some(text).filter(|_| !of_user),
                _ => None,
            };
            // A passage has its lines joined.
            let says = text.is_some_and(|t| t.split_whitespace().collect::<Vec<_>>().join(" ").contains(part));
            if says && (found.is_none() || since <= p.at_ms) {
                found = Some(i);
            }
        }
        // What the model got can differ from what the chat shows (a skill, files).
        found.or_else(|| self.items.iter().position(|i| matches!(i, Item::User { created_at_ms, .. } if of_user && (p.at_ms - created_at_ms).abs() < 1_000)))
    }

    /// The running row a tool event is about: the call with its id, else the
    /// latest one of that name where either side has no id. A call that only
    /// starts (`starts`) is never taken for another one.
    fn tool_row(&mut self, te: &ToolEventInfo, starts: bool) -> Option<&mut Item> {
        let running = |i: &Item, hit: &dyn Fn(&str, &str) -> bool| matches!(i, Item::Tool { id, name, status: ToolStatus::Running, .. } if hit(id, name));
        let by_id = |id: &str, _: &str| !te.id.is_empty() && id == te.id;
        let by_name = |id: &str, name: &str| !starts && name == te.name && (te.id.is_empty() || id.is_empty());
        let at = self.items.iter().rposition(|i| running(i, &by_id)).or_else(|| self.items.iter().rposition(|i| running(i, &by_name)))?;
        self.items.get_mut(at)
    }

    pub fn clear_interrupted(&mut self) {
        self.interrupted = false;
        self.revision = self.revision.wrapping_add(1);
    }

    /// Thoughts still being written in this turn are over (`at`: now).
    fn close_thoughts(&mut self, at: i64) {
        for item in self.items.iter_mut().rev().take_while(|i| !matches!(i, Item::User { .. })) {
            if let Item::Reasoning { streaming, started_ms, ms, .. } = item {
                if *streaming {
                    *streaming = false;
                    if *ms == 0 && *started_ms > 0 && at > *started_ms {
                        *ms = at - *started_ms;
                    }
                }
            }
        }
    }

    fn find_stream(&mut self, id: &str, reasoning: bool) -> Option<&mut Item> {
        if id.is_empty() {
            return None;
        }
        self.items.iter_mut().rev().find(|i| match i {
            Item::Assistant { stream_id, .. } if !reasoning => stream_id == id,
            Item::Reasoning { stream_id, .. } if reasoning => stream_id == id,
            _ => false,
        })
    }

    /// A new turn begins at the first event that carries its id.
    fn note_turn(&mut self, raw: &Value) {
        if let Some(id) = raw.get("turn_id").and_then(Value::as_str).filter(|id| !id.is_empty()) {
            if self.turn.0 != id {
                self.turn = (id.to_string(), self.items.len());
            }
        }
    }

    fn apply_stored(&mut self, ev: &AgentEvent, raw: &Value) {
        self.note_turn(raw);
        self.apply_with_time(ev, raw.get("created_at_ms").and_then(Value::as_i64).unwrap_or(0));
        self.forget_quiet_end(raw);
    }

    /// Applies a live event (with its raw JSON for the timestamp); one
    /// without a time happened now.
    pub fn apply_raw(&mut self, ev: &AgentEvent, raw: &Value) {
        let at = raw.get("created_at_ms").and_then(Value::as_i64).unwrap_or_else(|| chrono::Utc::now().timestamp_millis());
        self.note_turn(raw);
        self.apply_with_time(ev, at);
        self.forget_quiet_end(raw);
    }

    /// A scheduled run that had nothing to tell ends without a "worked for" line.
    fn forget_quiet_end(&mut self, raw: &Value) {
        let quiet = raw.get("event").and_then(Value::as_str) == Some("turn_end") && raw.get("quiet").and_then(Value::as_bool) == Some(true);
        if quiet && matches!(self.items.last(), Some(Item::TurnDone { .. })) {
            self.items.pop();
        }
    }

    #[cfg(test)]
    pub fn apply(&mut self, ev: &AgentEvent) {
        self.apply_with_time(ev, 0);
    }

    fn apply_with_time(&mut self, ev: &AgentEvent, created_at_ms: i64) {
        self.revision = self.revision.wrapping_add(1);
        match ev {
            AgentEvent::UserMessage { text, media_urls, input_id, .. } => {
                let attachments = media_urls
                    .iter()
                    .filter_map(|m| m.get("name").or_else(|| m.get("path")).and_then(Value::as_str).map(ToString::to_string))
                    .collect();
                self.queued.retain(|(id, _)| id != input_id);
                self.interrupted = false;
                // A typed command that became a message was shown already.
                if let Some(i) = self.items.iter().rposition(|x| matches!(x, Item::User { text: t, created_at_ms: 0, .. } if t.trim() == text.trim())) {
                    self.items.remove(i);
                }
                self.items.push(Item::User { text: text.clone(), attachments, created_at_ms });
            }
            AgentEvent::InputQueued { input_id, text } => {
                if !self.queued.iter().any(|(id, _)| id == input_id) {
                    self.queued.push((input_id.clone(), text.clone()));
                }
            }
            AgentEvent::StreamReset { stream_ids } => {
                // Emptied in place, so a retry fills the same rows in the same
                // order; a thought the retry does not have stays empty and
                // goes at the end of the turn (an empty one is not drawn).
                for item in &mut self.items {
                    match item {
                        Item::Assistant { stream_id, text, .. } if stream_ids.contains(stream_id) => text.clear(),
                        Item::Reasoning { stream_id, text, streaming, started_ms, ms } if stream_ids.contains(stream_id) => {
                            text.clear();
                            *streaming = false;
                            (*started_ms, *ms) = (0, 0);
                        }
                        _ => {}
                    }
                }
            }
            AgentEvent::Delta { stream_id, text } => {
                // The first words of an answer (also of a retry that refills an
                // emptied one) close the thought before them.
                let refill = matches!(self.find_stream(stream_id, false), Some(Item::Assistant { text, .. }) if text.is_empty());
                if refill {
                    self.close_thoughts(created_at_ms);
                }
                if let Some(Item::Assistant { text: t, .. }) = self.find_stream(stream_id, false) {
                    t.push_str(text);
                } else {
                    // The answer begins: the thought before it is over (its
                    // `reasoning_end` comes only with the whole reply).
                    self.close_thoughts(created_at_ms);
                    self.items.push(Item::Assistant { stream_id: stream_id.clone(), text: text.clone(), streaming: true });
                }
            }
            AgentEvent::ReasoningDelta { stream_id, text } => {
                if let Some(Item::Reasoning { text: t, streaming, started_ms, .. }) = self.find_stream(stream_id, true) {
                    if t.is_empty() {
                        // A retry thinks anew.
                        *started_ms = created_at_ms;
                    }
                    t.push_str(text);
                    *streaming = true;
                } else {
                    self.items.push(Item::Reasoning { stream_id: stream_id.clone(), text: text.clone(), streaming: true, started_ms: created_at_ms, ms: 0 });
                }
            }
            AgentEvent::ReasoningEnd { stream_id, text, ms } => {
                if let Some(Item::Reasoning { text: t, streaming, started_ms, ms: took, .. }) = self.find_stream(stream_id, true) {
                    if !text.is_empty() {
                        *t = text.clone();
                    }
                    *streaming = false;
                    // Core measures it; else the time between the first thought and now.
                    *took = if *ms > 0 { *ms } else if *started_ms > 0 && created_at_ms > *started_ms { created_at_ms - *started_ms } else { 0 };
                } else if !text.trim().is_empty() {
                    self.items.push(Item::Reasoning { stream_id: stream_id.clone(), text: text.clone(), streaming: false, started_ms: 0, ms: *ms });
                }
            }
            AgentEvent::StreamEnd { stream_id, text, .. } => {
                if let Some(Item::Assistant { text: t, streaming, .. }) = self.find_stream(stream_id, false) {
                    if !text.is_empty() {
                        *t = text.clone();
                    }
                    *streaming = false;
                } else if !text.trim().is_empty() {
                    self.items.push(Item::Assistant { stream_id: stream_id.clone(), text: text.clone(), streaming: false });
                }
            }
            AgentEvent::Message { text, kind, tool_events, side_channel, role } => match kind.as_deref() {
                Some("tool_hint") => {
                    for te in tool_events.iter().filter(|te| !asks_the_user(&te.name)) {
                        let status = match te.status.as_str() {
                            "running" => ToolStatus::Running,
                            "error" if te.by_rule => ToolStatus::Stopped,
                            "error" => ToolStatus::Error,
                            _ => ToolStatus::Done,
                        };
                        match self.tool_row(te, status == ToolStatus::Running) {
                            Some(Item::Tool { status: s, hint, ended_ms, .. }) => {
                                if status != ToolStatus::Running {
                                    *ended_ms = created_at_ms;
                                }
                                *s = status;
                                *hint = text.clone();
                            }
                            _ => {
                                // Only the end of a call is stored: it says when the call began.
                                let (started_ms, ended_ms) = match status {
                                    ToolStatus::Running => (created_at_ms, 0),
                                    _ if te.started_ms > 0 => (te.started_ms, created_at_ms),
                                    _ => (created_at_ms, created_at_ms),
                                };
                                self.items.push(Item::Tool { id: te.id.clone(), name: te.name.clone(), hint: text.clone(), status, started_ms, ended_ms })
                            }
                        }
                    }
                }
                // Live progress of a long tool (a coding CLI at work): update its row.
                Some("tool_progress") => {
                    for te in tool_events {
                        if let Some(Item::Tool { hint, .. }) = self.tool_row(te, false) {
                            *hint = text.clone();
                        }
                    }
                }
                Some("notice") | Some("waiting") => {
                    if !text.trim().is_empty() {
                        self.items.push(Item::Status { text: text.clone() });
                    }
                }
                _ => {
                    if text.starts_with("Error:") {
                        self.items.push(Item::Error { text: text.trim_start_matches("Error:").trim().to_string() });
                    } else if *side_channel {
                        if !text.trim().is_empty() {
                            self.items.push(Item::Notice { text: text.clone() });
                        }
                    } else if role.as_deref() != Some("user") {
                        self.items.push(Item::Assistant { stream_id: String::new(), text: text.clone(), streaming: false });
                    }
                }
            },
            AgentEvent::Todos { todos } => {
                self.todos = todos
                    .iter()
                    .filter_map(|t| {
                        let content = t.get("content").and_then(Value::as_str)?.to_string();
                        Some(Todo {
                            content,
                            status: t.get("status").and_then(Value::as_str).unwrap_or("pending").to_string(),
                            active_form: t.get("activeForm").and_then(Value::as_str).unwrap_or("").to_string(),
                        })
                    })
                    .collect();
            }
            AgentEvent::QuestionResolved { answers, words, outcome, .. } => {
                let mut text = words.clone();
                for a in answers {
                    text.push_str(&format!("{}\n{} {}\n", a.question, a.picked.join(", "), a.own_words));
                }
                self.items.push(Item::Asked { answers: answers.clone(), words: words.clone(), outcome: outcome.clone(), text });
            }
            AgentEvent::Plan { id, title, plan, path } => {
                let plan = Proposed { id: id.clone(), title: title.clone(), plan: plan.clone(), path: path.clone() };
                self.items.push(Item::Plan { plan, outcome: String::new(), remarks: String::new() });
            }
            AgentEvent::PlanResolved { id, outcome: how, remarks: said } => {
                let card = self.items.iter_mut().rev().find(|i| matches!(i, Item::Plan { plan, .. } if plan.id == *id));
                if let Some(Item::Plan { outcome, remarks, .. }) = card {
                    (*outcome, *remarks) = (how.clone(), said.clone());
                }
            }
            AgentEvent::FileEdit { edits } => {
                for e in edits {
                    let diff = e.get("diff").and_then(Value::as_str).unwrap_or("").to_string();
                    // Core counts the lines (and its diff may be cut short);
                    // else count the rows the diff view draws.
                    let count = |keys: [&str; 2]| keys.iter().find_map(|k| e.get(*k).and_then(Value::as_u64)).map(|n| n as usize);
                    let (added, removed) = match (count(["added", "lines_added"]), count(["deleted", "removed"])) {
                        (Some(a), Some(r)) => (a, r),
                        _ => diff_counts(&diff),
                    };
                    self.items.push(Item::FileEdit {
                        summary: file_edit_summary(e),
                        path: e.get("path").or_else(|| e.get("file_path")).and_then(Value::as_str).unwrap_or("").to_string(),
                        diff,
                        added,
                        removed,
                    });
                }
            }
            AgentEvent::ModelRequest { phase, usage, request_usage, context_window_tokens } => {
                if phase == "completed" {
                    // The latest request's prompt is what fills the window; the
                    // turn totals add up every round. Old events only have totals.
                    let used = request_usage.as_ref().or(usage.as_ref()).and_then(|u| u.get("prompt_tokens")).and_then(Value::as_i64);
                    if let (Some(used), Some(win)) = (used, context_window_tokens) {
                        self.context_tokens = Some((used, *win));
                    }
                }
            }
            AgentEvent::TurnEnd { outcome, failure_message, latency_ms, worked_ms, .. } => {
                for item in &mut self.items {
                    match item {
                        Item::Assistant { streaming, .. } | Item::Reasoning { streaming, .. } => *streaming = false,
                        Item::Tool { status, ended_ms, .. } if *status == ToolStatus::Running => {
                            *status = ToolStatus::Error;
                            *ended_ms = created_at_ms;
                        }
                        _ => {}
                    }
                }
                // A turn that worked (tools, or a long think) ends with a
                // quiet line saying how long it took; a quick answer needs none.
                // Only this turn: from the item where its first event came
                // (events of old versions have no turn id: back to the last
                // message of the user or the last end).
                let worked_on = |i: &Item| matches!(i, Item::Tool { .. } | Item::FileEdit { .. });
                let did_work = if !self.turn.0.is_empty() {
                    self.items[self.turn.1.min(self.items.len())..].iter().any(worked_on)
                } else {
                    self.items.iter().rev().take_while(|i| !matches!(i, Item::User { .. } | Item::TurnDone { .. })).any(worked_on)
                };
                // The time it waited for the user is not work (older events lack it).
                let worked = if *worked_ms > 0 { *worked_ms } else { *latency_ms };
                if worked > 0 && (did_work || worked >= 15_000) && matches!(outcome.as_str(), "completed" | "cancelled") {
                    self.items.push(Item::TurnDone { worked_ms: worked, at_ms: created_at_ms, stopped: outcome == "cancelled" });
                }
                // A retried stream may leave an empty bubble or thought behind.
                self.items.retain(|i| !matches!(i, Item::Assistant { text, .. } | Item::Reasoning { text, .. } if text.trim().is_empty()));
                if outcome == "cancelled" {
                    self.queued.clear();
                }
                if outcome == "failed" {
                    if let Some(msg) = failure_message {
                        let already = matches!(self.items.last(), Some(Item::Error { text }) if msg.contains(text.as_str()));
                        if !already {
                            self.items.push(Item::Error { text: msg.clone() });
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ev(v: Value) -> AgentEvent {
        AgentEvent::from_value(&v)
    }

    #[test]
    fn a_turn_that_worked_says_how_long_and_steps_keep_their_times() {
        let hint = |status: &str, at: i64| json!({"event": "message", "kind": "tool_hint", "text": "exec(\"cargo test\")", "tool_events": [{"id": "c1", "name": "exec", "status": status, "started_ms": 2_000}], "created_at_ms": at});
        // Core stores only the end of a call, with when it began.
        let stored = Thread::from_events(&[
            json!({"event": "user_message", "text": "chạy test", "created_at_ms": 1_000}),
            hint("done", 5_500),
            json!({"event": "reasoning_delta", "stream_id": "r", "text": "xem", "created_at_ms": 6_000}),
            json!({"event": "reasoning_end", "stream_id": "r", "text": "xem kết quả", "ms": 2_400, "created_at_ms": 8_400}),
            json!({"event": "stream_end", "stream_id": "s", "text": "Xong.", "created_at_ms": 9_000}),
            json!({"event": "turn_end", "outcome": "completed", "latency_ms": 68_000, "worked_ms": 8_000, "created_at_ms": 9_000}),
        ]);
        assert!(matches!(&stored.items[1], Item::Tool { started_ms: 2_000, ended_ms: 5_500, status: ToolStatus::Done, .. }));
        assert!(matches!(&stored.items[2], Item::Reasoning { ms: 2_400, .. }));
        assert!(matches!(stored.items.last(), Some(Item::TurnDone { worked_ms: 8_000, at_ms: 9_000, stopped: false })));
        // A quick answer without tools, and a quiet scheduled run, end without it.
        let quick = Thread::from_events(&[json!({"event": "user_message", "text": "chào"}), json!({"event": "turn_end", "outcome": "completed", "latency_ms": 1_200})]);
        assert!(!quick.items.iter().any(|i| matches!(i, Item::TurnDone { .. })));
        let quiet = Thread::from_events(&[json!({"event": "user_message", "text": "x"}), hint("done", 2_000), json!({"event": "turn_end", "outcome": "completed", "latency_ms": 30_000, "quiet": true})]);
        assert!(!quiet.items.iter().any(|i| matches!(i, Item::TurnDone { .. })));
    }

    #[test]
    fn a_thought_ends_with_the_first_word_and_a_reset_drops_it() {
        let mut t = Thread::default();
        t.apply_raw(&ev(json!({"event": "user_message", "text": "x"})), &json!({"created_at_ms": 1_000}));
        t.apply_raw(&ev(json!({"event": "reasoning_delta", "stream_id": "r1", "text": "nghĩ"})), &json!({"created_at_ms": 2_000}));
        // Live: the answer's first word closes the thought and gives it a length.
        t.apply_raw(&ev(json!({"event": "delta", "stream_id": "s1", "text": "Đây"})), &json!({"created_at_ms": 5_000}));
        assert!(matches!(&t.items[1], Item::Reasoning { streaming: false, ms: 3_000, .. }));
        // A retry wipes the failed attempt's thought instead of leaving an empty row.
        t.apply_raw(&ev(json!({"event": "reasoning_delta", "stream_id": "r2", "text": "lại"})), &json!({"created_at_ms": 6_000}));
        t.apply_raw(&ev(json!({"event": "stream_reset", "stream_ids": ["s1", "r2"]})), &json!({"created_at_ms": 7_000}));
        assert!(matches!(t.items.iter().find(|i| matches!(i, Item::Reasoning { stream_id, .. } if stream_id == "r2")), Some(Item::Reasoning { text, streaming: false, .. }) if text.is_empty()));
        // The retry refills the same rows, in order, and its first word closes its thought.
        t.apply_raw(&ev(json!({"event": "reasoning_delta", "stream_id": "r2", "text": "nghĩ lại"})), &json!({"created_at_ms": 8_000}));
        t.apply_raw(&ev(json!({"event": "delta", "stream_id": "s1", "text": "Xong"})), &json!({"created_at_ms": 9_500}));
        assert!(matches!(t.items.iter().find(|i| matches!(i, Item::Reasoning { stream_id, .. } if stream_id == "r2")), Some(Item::Reasoning { streaming: false, ms: 1_500, .. })));
        // A thought that stays empty goes at the end of the turn.
        t.apply_raw(&ev(json!({"event": "stream_reset", "stream_ids": ["s1", "r2"]})), &json!({}));
        t.apply_raw(&ev(json!({"event": "turn_end", "outcome": "completed"})), &json!({}));
        assert!(!t.items.iter().any(|i| matches!(i, Item::Reasoning { text, .. } if text.is_empty())));
    }

    #[test]
    fn a_turn_started_by_a_report_counts_only_its_own_work() {
        let done = |at: i64, turn: &str| json!({"event": "message", "kind": "tool_hint", "text": "exec", "tool_events": [{"id": "c", "name": "exec", "status": "done"}], "created_at_ms": at, "turn_id": turn});
        let t = Thread::from_events(&[
            json!({"event": "user_message", "text": "build", "turn_id": "t1"}),
            done(2_000, "t1"),
            // It fails: no line for it.
            json!({"event": "turn_end", "outcome": "failed", "latency_ms": 20_000, "worked_ms": 20_000, "turn_id": "t1"}),
            // A background command's report starts a turn without a message of the user.
            json!({"event": "message", "kind": "notice", "text": "build xong", "turn_id": "t2"}),
            json!({"event": "turn_end", "outcome": "completed", "latency_ms": 3_000, "worked_ms": 3_000, "turn_id": "t2"}),
            // A message read in the middle of a turn belongs to it.
            json!({"event": "user_message", "text": "a", "turn_id": "t3"}),
            done(4_000, "t3"),
            json!({"event": "user_message", "text": "b (read mid-turn)", "turn_id": "t3"}),
            json!({"event": "turn_end", "outcome": "completed", "latency_ms": 9_000, "worked_ms": 9_000, "turn_id": "t3"}),
        ]);
        assert_eq!(t.items.iter().filter(|i| matches!(i, Item::TurnDone { .. })).count(), 1);
        assert!(matches!(t.items.last(), Some(Item::TurnDone { worked_ms: 9_000, .. })));
    }

    #[test]
    fn todos_and_tool_progress() {
        let mut t = Thread::default();
        t.apply(&ev(json!({"event": "message", "kind": "tool_hint", "text": "coding_agent(\"claude\")", "tool_events": [{"name": "coding_agent", "status": "running"}]})));
        t.apply(&ev(json!({"event": "message", "kind": "tool_progress", "text": "Claude Code: Edit a.rs", "tool_events": [{"name": "coding_agent", "status": "running"}]})));
        assert_eq!(t.items.len(), 1);
        assert!(matches!(&t.items[0], Item::Tool { hint, .. } if hint == "Claude Code: Edit a.rs"));
        t.apply(&ev(json!({"event": "todos", "todos": [{"content": "A", "status": "completed"}, {"content": "B", "status": "in_progress", "activeForm": "Doing B"}]})));
        assert_eq!(t.todos.len(), 2);
        assert_eq!(t.todos[1].active_form, "Doing B");
    }

    #[test]
    fn a_found_message_has_its_place_in_the_thread() {
        let said = |role: &str, text: &str, at: i64| {
            let kind = if role == "user" { "user_message" } else { "stream_end" };
            json!({"event": kind, "text": text, "stream_id": format!("s{at}"), "created_at_ms": at})
        };
        let t = Thread::from_events(&[
            said("user", "Viết hợp đồng\nthuê nhà", 10_000),
            said("assistant", "Đây là  **hợp đồng** thuê nhà.\n\n- Điều 1", 12_000),
            said("user", "tiếp đi", 20_000),
            json!({"event": "file_edit", "edits": [{"path": "hợp đồng.md"}], "created_at_ms": 21_000}),
            said("assistant", "Xong.", 22_000),
            said("user", "tiếp đi", 30_000),
            said("assistant", "Xong.", 32_000),
        ]);
        let at = |role: &str, text: &str, at_ms: i64| t.item_of(&Passage { index: 0, role: role.into(), at_ms, text: text.into(), marks: vec![] });
        assert_eq!(at("user", "Viết hợp đồng thuê nhà", 10_001), Some(0));
        assert_eq!(at("assistant", "…là **hợp đồng** thuê nhà. - Điều…", 12_001), Some(1));
        // Said twice: the one of that time.
        assert_eq!((at("user", "tiếp đi", 20_001), at("user", "tiếp đi", 30_001)), (Some(2), Some(5)));
        assert_eq!((at("assistant", "Xong.", 22_001), at("assistant", "Xong.", 32_001)), (Some(4), Some(6)));
        // The model got something else than the chat shows.
        assert_eq!(at("user", "tiếp đi [Attached file: C:\\a.txt]", 20_002), Some(2));
        // Older than what the thread holds.
        assert_eq!((at("user", "lời cũ", 1_000), at("assistant", "lời cũ", 10_001)), (None, None));
    }

    fn tool(id: &str, name: &str, status: &str, text: &str) -> AgentEvent {
        ev(json!({"event": "message", "kind": "tool_hint", "text": text, "tool_events": [{"id": id, "name": name, "status": status}]}))
    }

    fn rows(t: &Thread) -> Vec<(String, ToolStatus)> {
        t.items.iter().filter_map(|i| match i { Item::Tool { hint, status, .. } => Some((hint.clone(), status.clone())), _ => None }).collect()
    }

    #[test]
    fn calls_that_run_together_find_their_own_rows() {
        use ToolStatus::*;
        let mut t = Thread::default();
        for (id, text) in [("1", "read a"), ("2", "read b"), ("3", "read c")] {
            t.apply(&tool(id, "read_file", "running", text));
        }
        // They end in another order than they began.
        t.apply(&tool("2", "read_file", "error", "read b"));
        t.apply(&tool("1", "read_file", "done", "read a"));
        assert_eq!(rows(&t), [("read a".into(), Done), ("read b".into(), Error), ("read c".into(), Running)]);
        t.apply(&ev(json!({"event": "message", "kind": "tool_progress", "text": "read c 50%", "tool_events": [{"id": "3", "name": "read_file", "status": "running"}]})));
        // Progress that arrives late does not touch a finished row.
        t.apply(&ev(json!({"event": "message", "kind": "tool_progress", "text": "late", "tool_events": [{"id": "1", "name": "read_file", "status": "running"}]})));
        assert_eq!(rows(&t)[2], ("read c 50%".into(), Running));
        assert_eq!(rows(&t)[0].0, "read a");
        // Told twice that it runs: still one row.
        t.apply(&tool("3", "read_file", "running", "read c again"));
        assert_eq!(t.items.len(), 3);
    }

    #[test]
    fn a_step_a_rule_stopped_is_no_failure() {
        let mut t = Thread::default();
        t.apply(&tool("1", "exec", "running", "git push"));
        t.apply(&ev(json!({"event": "message", "kind": "tool_hint", "text": "git push", "tool_events": [{"id": "1", "name": "exec", "status": "error", "by_rule": true}]})));
        assert_eq!(rows(&t), [("git push".into(), ToolStatus::Stopped)]);
        // As it is read from the history: only the end is stored.
        let stored = json!({"event": "message", "kind": "tool_hint", "text": "npm i", "tool_events": [{"id": "2", "name": "exec", "status": "error", "started_ms": 5, "by_rule": true}]});
        t.apply(&ev(stored));
        assert_eq!(rows(&t)[1].1, ToolStatus::Stopped);
    }

    #[test]
    fn tool_events_without_ids_match_by_name() {
        use ToolStatus::*;
        let mut t = Thread::default();
        t.apply(&tool("", "exec", "running", "a"));
        t.apply(&tool("", "exec", "running", "b"));
        t.apply(&tool("", "exec", "done", "b"));
        assert_eq!(rows(&t), [("a".into(), Running), ("b".into(), Done)]);
        // Only the end carries an id, or only the beginning.
        t.apply(&tool("9", "exec", "done", "a"));
        assert_eq!(rows(&t)[0].1, Done);
        t.apply(&tool("10", "exec", "running", "c"));
        t.apply(&tool("", "exec", "error", "c"));
        assert_eq!((rows(&t).len(), rows(&t)[2].1.clone()), (3, Error));
        // The same call started again after it ended: a new row.
        t.apply(&tool("9", "exec", "running", "again"));
        t.apply(&tool("9", "exec", "done", "again"));
        assert_eq!(rows(&t)[3], ("again".into(), Done));
        // An id that belongs to another call is not taken for this one.
        t.apply(&tool("11", "exec", "running", "d"));
        t.apply(&tool("12", "exec", "done", "e"));
        assert_eq!(rows(&t)[4..], [("d".into(), Running), ("e".into(), Done)]);
        // Stored history holds the ends only.
        let t = Thread::from_events(&[json!({"event": "message", "kind": "tool_hint", "text": "x", "tool_events": [{"name": "exec", "status": "done"}]})]);
        assert_eq!(rows(&t), [("x".into(), Done)]);
    }

    #[test]
    fn questions_and_plans_stay_in_the_chat() {
        let plan = json!({"event": "plan", "id": "p1", "title": "T", "plan": "- one", "path": "C:/x.md"});
        let mut t = Thread::from_events(&[
            json!({"event": "user_message", "text": "q"}),
            json!({"event": "message", "kind": "tool_hint", "text": "ask_user", "tool_events": [{"id": "a", "name": "ask_user", "status": "done"}]}),
            json!({"event": "question_resolved", "id": "q1", "outcome": "answered", "answers": [{"question": "Which?", "picked": ["SQLite"], "own_words": "v3"}], "words": ""}),
            plan.clone(),
        ]);
        assert!(t.interrupted, "the app was closed while the plan waited");
        assert_eq!(t.items.len(), 3, "the call itself has no row: {:?}", t.items);
        assert!(matches!(&t.items[1], Item::Asked { answers, outcome, .. } if answers[0].picked == ["SQLite"] && outcome == "answered"));
        assert!(t.items[1].text().contains("SQLite v3"));
        assert_eq!(t.open_plan().map(|p| p.id.as_str()), Some("p1"));
        t.apply(&ev(json!({"event": "plan_resolved", "id": "p1", "outcome": "keep_planning", "remarks": "shorter"})));
        assert!(matches!(&t.items[2], Item::Plan { outcome, remarks, .. } if outcome == "keep_planning" && remarks == "shorter"));
        assert!(t.open_plan().is_none());
        // A newer plan is open again, until the user talks about something else.
        t.apply(&ev(json!({"event": "plan", "id": "p2", "title": "T", "plan": "- two"})));
        assert_eq!(t.open_plan().map(|p| p.id.as_str()), Some("p2"));
        t.apply(&ev(json!({"event": "user_message", "text": "never mind"})));
        assert!(t.open_plan().is_none());
    }

    #[test]
    fn attached_files_are_not_text() {
        let (body, files) = split_attachments("Truyện cười đây\n[Attached file: C:\\Users\\PC\\.punibot\\a b.mp3]\n[Attached file: D:\\x.png]");
        assert_eq!(body, "Truyện cười đây");
        assert_eq!(files, ["C:\\Users\\PC\\.punibot\\a b.mp3", "D:\\x.png"]);
        let (body, files) = split_attachments("Không có tệp [x] nào.\n");
        assert_eq!((body.as_ref(), files.len()), ("Không có tệp [x] nào.\n", 0));
    }

    #[test]
    fn live_stream_then_tool_then_answer() {
        let mut t = Thread::default();
        t.apply(&ev(json!({"event": "user_message", "text": "hi"})));
        t.apply(&ev(json!({"event": "delta", "stream_id": "s1", "text": "Let me "})));
        t.apply(&ev(json!({"event": "delta", "stream_id": "s1", "text": "look"})));
        t.apply(&ev(json!({"event": "stream_end", "stream_id": "s1", "text": "Let me look", "resuming": true})));
        t.apply(&ev(json!({"event": "message", "kind": "tool_hint", "text": "list_dir .", "tool_events": [{"name": "list_dir", "status": "running"}]})));
        t.apply(&ev(json!({"event": "message", "kind": "tool_hint", "text": "list_dir .", "tool_events": [{"name": "list_dir", "status": "done"}]})));
        t.apply(&ev(json!({"event": "delta", "stream_id": "s2", "text": "Done"})));
        t.apply(&ev(json!({"event": "turn_end", "outcome": "completed"})));
        assert_eq!(t.items.len(), 4);
        assert!(matches!(&t.items[1], Item::Assistant { text, streaming: false, .. } if text == "Let me look"));
        assert!(matches!(&t.items[2], Item::Tool { status: ToolStatus::Done, .. }));
        assert!(matches!(&t.items[3], Item::Assistant { text, streaming: false, .. } if text == "Done"));
    }

    #[test]
    fn stored_history_rebuilds_without_deltas() {
        let events = vec![
            json!({"event": "user_message", "text": "q", "created_at_ms": 5, "media_urls": [{"name": "a.png", "path": "C:/a.png"}]}),
            json!({"event": "reasoning_end", "stream_id": "r", "text": "thinking"}),
            json!({"event": "message", "kind": "tool_hint", "text": "read_file x", "tool_events": [{"name": "read_file", "status": "error"}]}),
            json!({"event": "stream_end", "stream_id": "s", "text": "answer"}),
            json!({"event": "turn_end", "outcome": "failed", "failure_message": "HTTP 500"}),
        ];
        let t = Thread::from_events(&events);
        assert!(matches!(&t.items[0], Item::User { attachments, created_at_ms: 5, .. } if attachments == &vec!["a.png".to_string()]));
        assert!(matches!(&t.items[1], Item::Reasoning { .. }));
        assert!(matches!(&t.items[2], Item::Tool { status: ToolStatus::Error, .. }));
        assert!(matches!(&t.items[3], Item::Assistant { text, .. } if text == "answer"));
        assert!(matches!(&t.items[4], Item::Error { text } if text == "HTTP 500"));
        assert!(!t.interrupted);
    }

    #[test]
    fn retries_queue_and_interruption() {
        let mut t = Thread::default();
        t.apply(&ev(json!({"event": "user_message", "text": "hi", "input_id": "a"})));
        t.apply(&ev(json!({"event": "delta", "stream_id": "s1", "text": "partial"})));
        t.apply(&ev(json!({"event": "stream_reset", "stream_ids": ["s1", "r1"]})));
        t.apply(&ev(json!({"event": "message", "kind": "notice", "text": "Rate limited — retrying in 1 s"})));
        t.apply(&ev(json!({"event": "input_queued", "input_id": "b", "text": "more"})));
        assert_eq!(t.queued.len(), 1);
        t.apply(&ev(json!({"event": "delta", "stream_id": "s1", "text": "full"})));
        t.apply(&ev(json!({"event": "user_message", "text": "more", "input_id": "b"})));
        assert!(t.queued.is_empty());
        assert!(matches!(&t.items[1], Item::Assistant { text, .. } if text == "full"));
        assert!(matches!(&t.items[2], Item::Status { .. }));

        let stored = Thread::from_events(&[json!({"event": "user_message", "text": "x"}), json!({"event": "delta", "stream_id": "s", "text": "y"})]);
        assert!(stored.interrupted);
    }
}

/// A made-up thread for looking at the chat view without a model
/// (`PUNIBOT_DEV_DEMO=1`, debug builds only).
#[cfg(debug_assertions)]
pub fn demo() -> Thread {
    let tool = |name: &str, hint: &str, status: ToolStatus| Item::Tool { id: String::new(), name: name.into(), hint: hint.into(), status, started_ms: 0, ended_ms: 0 };
    Thread {
        items: vec![
            Item::User { text: "Ổ C còn ít chỗ quá, dọn giúp mình thư mục target của Rust nhé.".into(), attachments: vec![], created_at_ms: 1 },
            Item::Reasoning { stream_id: "r1".into(), text: "Xem target chiếm bao nhiêu trước khi xoá.".into(), streaming: false, started_ms: 0, ms: 6_400 },
            Item::Tool { id: String::new(), name: "exec".into(), hint: "du -sh target/*".into(), status: ToolStatus::Done, started_ms: 1_000, ended_ms: 4_200 },
            tool("exec", "cargo clean", ToolStatus::Done),
            tool("read_file", "CLAUDE.md", ToolStatus::Done),
            Item::FileEdit {
                summary: "CLAUDE.md +1 −1".into(),
                path: r"C:\Users\PC\Downloads\agent\CLAUDE.md".into(),
                diff: "@@ -12 +12 @@\n-run cargo clean when disk is low\n+run `cargo clean` when the disk gets low (~20 GB of test binaries)".into(),
                added: 1,
                removed: 1,
            },
            Item::Assistant {
                stream_id: "a1".into(),
                text: "Đã dọn xong. `target/` chiếm **22,1 GB** (debug 20 GB, release 1,5 GB); sau `cargo clean` ổ C còn trống **45,4 GB**.\n\nLần build sau sẽ chậm hơn vì phải biên dịch lại từ đầu.".into(),
                streaming: false,
            },
            Item::TurnDone { worked_ms: 134_000, at_ms: chrono::Utc::now().timestamp_millis() - 3_600_000, stopped: false },
            Item::Assistant { stream_id: "a2".into(), text: "Lời chúc của bạn đây.\n[Attached file: C:\\Windows\\Media\\notify.wav]\n[Attached file: C:\\khong-co\\cu.mp3]".into(), streaming: false },
            Item::User { text: "Tìm giúp mình tin công nghệ nổi bật hôm nay".into(), attachments: vec![], created_at_ms: 2 },
            tool("web_search", "web_search(\"tin công nghệ hôm nay\")", ToolStatus::Done),
            tool("web_fetch", "https://vnexpress.net/so-hoa", ToolStatus::Error),
            Item::Status { text: "Thử lại với nguồn khác…".into() },
            Item::Tool {
                id: String::new(),
                name: "web_fetch".into(),
                hint: "https://genk.vn".into(),
                status: ToolStatus::Running,
                started_ms: chrono::Utc::now().timestamp_millis() - 4_000,
                ended_ms: 0,
            },
        ],
        revision: 1,
        context_tokens: Some((41_000, 128_000)),
        queued: vec![],
        interrupted: false,
        todos: vec![
            Todo { content: "Đo dung lượng target/".into(), status: "completed".into(), active_form: String::new() },
            Todo { content: "Chạy cargo clean".into(), status: "completed".into(), active_form: String::new() },
            Todo { content: "Tìm tin công nghệ".into(), status: "in_progress".into(), active_form: "Đang tìm tin công nghệ".into() },
            Todo { content: "Tóm tắt 5 tin nổi bật".into(), status: "pending".into(), active_form: String::new() },
        ],
        turn: Default::default(),
    }
}
