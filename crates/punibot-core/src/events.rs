//! In-process event bus between the agent runtime and any front end.
//!
//! The runtime publishes the same JSON thread events it persists in
//! `rs_thread_events`, so live updates and stored history share one format.
//! Front ends turn a payload into a typed [`AgentEvent`] with [`AgentEvent::from_value`];
//! rows written by earlier punibot versions deserialize the same way.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Session-key prefix for chats started on this machine. The name is historical
/// (the WebUI talked over a WebSocket); keeping it means sessions created by
/// earlier punibot versions stay in the list.
pub const LOCAL_SESSION_PREFIX: &str = "websocket:";

pub fn local_session_key(chat_id: &str) -> String {
    format!("{LOCAL_SESSION_PREFIX}{chat_id}")
}

/// Returns the chat id part of a `channel:chat_id` session key.
pub fn chat_id_from_key(key: &str) -> &str {
    key.split_once(':').map(|(_, id)| id).unwrap_or(key)
}

/// The id a chat's turns run under and its events carry: of a local chat the part
/// behind the prefix, of a channel's the whole key (two channels may have a chat
/// 77 each).
pub fn chat_id_of(key: &str) -> &str {
    key.strip_prefix(LOCAL_SESSION_PREFIX).unwrap_or(key)
}

#[derive(Debug, Clone)]
pub struct BusEvent {
    /// `None` means the event concerns the whole app (session list, pairing, …).
    pub chat_id: Option<String>,
    pub payload: Value,
}

impl BusEvent {
    pub fn parsed(&self) -> AgentEvent {
        AgentEvent::from_value(&self.payload)
    }

    pub fn turn_id(&self) -> Option<&str> {
        self.payload.get("turn_id").and_then(Value::as_str)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ToolEventInfo {
    /// The call's id: tells apart calls that run at the same time. Events
    /// stored by earlier versions have none.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub status: String,
    /// On a stored end event: when the call began (ms since the epoch, 0
    /// in events of earlier versions; then not written).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub started_ms: i64,
    /// With the status "error": nothing went wrong, a rule of the owner
    /// stopped it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub by_rule: bool,
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

/// One question of a [`AgentEvent::QuestionResolved`] with its answer.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct AnswerInfo {
    #[serde(default)]
    pub header: String,
    #[serde(default)]
    pub question: String,
    /// The options that were picked.
    #[serde(default)]
    pub picked: Vec<String>,
    /// What the user wrote.
    #[serde(default)]
    pub own_words: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum AgentEvent {
    UserMessage {
        #[serde(default)]
        text: String,
        #[serde(default)]
        media_urls: Vec<Value>,
        #[serde(default)]
        input_id: String,
        #[serde(default)]
        turn_id: String,
        /// "user" (default), "cron" or "trigger".
        #[serde(default)]
        origin: Option<String>,
    },
    /// Text streamed for these streams is being discarded (the model call is retried).
    StreamReset {
        #[serde(default)]
        stream_ids: Vec<String>,
    },
    /// A message was queued while a turn runs; the turn will read it.
    InputQueued {
        #[serde(default)]
        input_id: String,
        #[serde(default)]
        text: String,
    },
    /// A message that waited was taken back before the turn read it, in the
    /// window or on a phone. Only on the bus, never stored.
    InputUnqueued {
        #[serde(default)]
        input_id: String,
    },
    /// The sustained goal of a chat changed (`goal` is null when there is none).
    GoalState {
        #[serde(default)]
        goal: Value,
    },
    /// A background result was posted to a chat (heartbeat).
    Notification {
        #[serde(default)]
        session_key: String,
        #[serde(default)]
        text: String,
    },
    Delta {
        #[serde(default)]
        stream_id: String,
        #[serde(default)]
        text: String,
    },
    ReasoningDelta {
        #[serde(default)]
        stream_id: String,
        #[serde(default)]
        text: String,
    },
    ReasoningEnd {
        #[serde(default)]
        stream_id: String,
        #[serde(default)]
        text: String,
        /// How long the model thought, in milliseconds (0: not known).
        #[serde(default)]
        ms: i64,
    },
    StreamEnd {
        #[serde(default)]
        stream_id: String,
        #[serde(default)]
        text: String,
        #[serde(default)]
        resuming: bool,
        /// The answer breaks off there: it was stopped, or the request failed.
        /// `resuming` as well: nobody takes it for a finished one.
        #[serde(default)]
        cut: bool,
    },
    Message {
        #[serde(default)]
        text: String,
        #[serde(default)]
        kind: Option<String>,
        #[serde(default)]
        role: Option<String>,
        #[serde(default)]
        side_channel: bool,
        #[serde(default)]
        tool_events: Vec<ToolEventInfo>,
    },
    FileEdit {
        #[serde(default)]
        edits: Vec<Value>,
    },
    ModelRequest {
        #[serde(default)]
        phase: String,
        /// Totals for the turn so far.
        #[serde(default)]
        usage: Option<Value>,
        /// This request alone.
        #[serde(default)]
        request_usage: Option<Value>,
        #[serde(default)]
        context_window_tokens: Option<u64>,
    },
    TurnEnd {
        #[serde(default)]
        outcome: String,
        #[serde(default)]
        latency_ms: i64,
        /// `latency_ms` without the time spent waiting for the user (0 in
        /// events of earlier versions).
        #[serde(default)]
        worked_ms: i64,
        #[serde(default)]
        usage: Option<Value>,
        #[serde(default)]
        failure_message: Option<String>,
    },
    GoalStatus {
        #[serde(default)]
        status: String,
    },
    SubagentTask {
        #[serde(default)]
        task: Value,
    },
    /// The agent's task list (`todo_write`), the whole list each time.
    Todos {
        #[serde(default)]
        todos: Vec<Value>,
    },
    /// A call waits for the user's permission (`coding::approval`).
    ApprovalRequest {
        #[serde(default)]
        id: String,
        #[serde(default)]
        tool: String,
        #[serde(default)]
        summary: String,
    },
    /// A permission request (`coding::approval`) was answered or ended.
    ApprovalResolved {
        #[serde(default)]
        id: String,
    },
    /// The agent asks the user to decide (`crate::ask_user`).
    QuestionRequest {
        #[serde(default)]
        id: String,
        #[serde(default)]
        questions: Vec<Value>,
    },
    /// How a question ended: "answered", "dismissed", "timeout" or "stopped".
    QuestionResolved {
        #[serde(default)]
        id: String,
        #[serde(default)]
        outcome: String,
        #[serde(default)]
        answers: Vec<AnswerInfo>,
        /// One answer in the user's own words to several questions.
        #[serde(default)]
        words: String,
    },
    /// A plan the agent shows (`crate::plan_mode`).
    Plan {
        #[serde(default)]
        id: String,
        #[serde(default)]
        title: String,
        /// Markdown.
        #[serde(default)]
        plan: String,
        #[serde(default)]
        path: String,
    },
    /// The user's decision on a plan: "start", "start_asking" or "keep_planning".
    PlanResolved {
        #[serde(default)]
        id: String,
        #[serde(default)]
        outcome: String,
        #[serde(default)]
        remarks: String,
    },
    /// Plan mode, or "ask before each change", was switched in a chat. (The
    /// event also says the chat's own approval mode, `approval`; null: it goes
    /// by the settings.)
    PlanMode {
        #[serde(default)]
        on: bool,
        #[serde(default)]
        asking: bool,
    },
    /// The thinking level of a chat was chosen (`crate::effort`); `None` is
    /// Auto, the model's own setting. Only on the bus, never stored.
    ChatEffort {
        #[serde(default)]
        effort: Option<String>,
    },
    /// A chat was given another model preset (`crate::chat_model`); `None` is
    /// the main model. Only on the bus, never stored.
    ChatModel {
        #[serde(default)]
        preset: Option<String>,
    },
    /// The model feels this at this point of its answer (`crate::mood`).
    Mood {
        #[serde(default)]
        mood: String,
        #[serde(default)]
        gesture: Option<String>,
    },
    /// The model wants this reply to be heard, though the message was typed.
    Speak,
    /// The model found the spoken message cut off: keep listening for the rest.
    VoiceWait,
    /// The user said goodbye: the spoken conversation ends after this reply.
    VoiceBye,
    SessionsChanged,
    ThemeChanged,
    PairingChanged,
    RemoteChanged,
    HistoryInvalidated,
    #[serde(other)]
    Other,
}

impl AgentEvent {
    pub fn from_value(v: &Value) -> Self {
        serde_json::from_value(v.clone()).unwrap_or(AgentEvent::Other)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stored_webui_rows_parse_into_typed_events() {
        let row = json!({
            "event": "stream_end", "chat_id": "c", "turn_id": "t", "turn_seq": 3,
            "stream_id": "s1", "text": "hi", "resuming": false, "response_sources": []
        });
        match AgentEvent::from_value(&row) {
            AgentEvent::StreamEnd { text, resuming, cut, .. } => {
                assert_eq!(text, "hi");
                assert!(!resuming && !cut);
            }
            other => panic!("unexpected {other:?}"),
        }
        let tool = json!({"event": "message", "kind": "tool_hint", "text": "read_file a.rs",
                          "tool_events": [{"name": "read_file", "status": "done"}]});
        match AgentEvent::from_value(&tool) {
            AgentEvent::Message { kind, tool_events, .. } => {
                assert_eq!(kind.as_deref(), Some("tool_hint"));
                assert_eq!(tool_events[0].status, "done");
                assert!(tool_events[0].id.is_empty());
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(matches!(
            AgentEvent::from_value(&json!({"event": "sessions_changed", "extra": 1})),
            AgentEvent::SessionsChanged
        ));
        assert!(matches!(AgentEvent::from_value(&json!({"event": "brand_new"})), AgentEvent::Other));
    }

    #[test]
    fn tool_events_carry_an_id_only_when_there_is_one() {
        let old = ToolEventInfo { name: "exec".into(), status: "done".into(), ..Default::default() };
        assert_eq!(serde_json::to_value(&old).unwrap(), json!({"name": "exec", "status": "done"}));
        let new = ToolEventInfo { id: "call_1".into(), ..old };
        let back: ToolEventInfo = serde_json::from_value(serde_json::to_value(&new).unwrap()).unwrap();
        assert_eq!(back.id, "call_1");
    }

    #[test]
    fn questions_and_plans_parse() {
        let asked = AgentEvent::from_value(&json!({"event": "question_resolved", "id": "q", "outcome": "answered", "answers": [{"header": "DB", "question": "Which?", "picked": ["SQLite"], "own_words": ""}], "words": ""}));
        assert!(matches!(asked, AgentEvent::QuestionResolved { answers, .. } if answers[0].picked == ["SQLite"]));
        assert!(matches!(AgentEvent::from_value(&json!({"event": "plan", "id": "p", "title": "T", "plan": "x"})), AgentEvent::Plan { path, .. } if path.is_empty()));
        assert!(matches!(AgentEvent::from_value(&json!({"event": "plan_mode", "on": true})), AgentEvent::PlanMode { on: true, asking: false }));
        assert!(matches!(AgentEvent::from_value(&json!({"event": "plan_mode", "on": false, "asking": true, "approval": "ask"})), AgentEvent::PlanMode { on: false, asking: true }));
    }

    #[test]
    fn a_chats_thinking_level_parses() {
        let set = AgentEvent::from_value(&json!({"event": "chat_effort", "chat_id": "c", "effort": "high"}));
        assert!(matches!(set, AgentEvent::ChatEffort { effort: Some(e) } if e == "high"));
        assert!(matches!(AgentEvent::from_value(&json!({"event": "chat_effort", "chat_id": "c", "effort": null})), AgentEvent::ChatEffort { effort: None }));
        assert!(matches!(AgentEvent::from_value(&json!({"event": "chat_effort"})), AgentEvent::ChatEffort { effort: None }));
    }

    #[test]
    fn theme_changed_event_parses() {
        assert!(matches!(
            AgentEvent::from_value(&json!({"event": "theme_changed"})),
            AgentEvent::ThemeChanged
        ));
    }
}
