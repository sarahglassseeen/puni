//! The model of one chat: the preset the user picked there, in the menu under
//! the composer, with `/model` or on the phone. It is kept in the session's
//! metadata as `model_preset`; a chat without one runs on the main model.
//!
//! A front end sends the preset with every message, so it has to hear when the
//! chat was given another one somewhere else: else the next message would bring
//! the old one back. Like `effort` the choice is stored through `plan_mode`'s
//! helpers, so it also works before the chat's first message and in temporary
//! chats.

use serde_json::{json, Value};

use crate::events::{chat_id_of, BusEvent};
use crate::state::AppState;

/// Session metadata: the name of a preset.
const KEY: &str = "model_preset";

/// The preset chosen for this chat; `None`: it runs on the main model. Locks
/// the database: never call it while holding `state.db`.
pub fn of_chat(state: &AppState, session_key: &str) -> Option<String> {
    crate::plan_mode::read(state, session_key).get(KEY).and_then(Value::as_str).map(str::to_string)
}

/// A message came with this preset: the chat keeps it for its helpers and for
/// turns that begin without a front end (the report of a command). Nobody is
/// told: whoever sent the message knows it.
pub(crate) fn keep(state: &AppState, session_key: &str, preset: &str) {
    if of_chat(state, session_key).as_deref() != Some(preset) {
        crate::plan_mode::change(state, session_key, |m| {
            m.insert(KEY.into(), json!(preset));
        });
    }
}

/// Gives a chat a preset (`None`: the main model again) and tells the front end
/// with a `chat_model` event (not stored). It counts from the chat's next turn.
pub fn set(state: &AppState, session_key: &str, preset: Option<&str>) {
    crate::plan_mode::change(state, session_key, |m| match preset {
        Some(name) => {
            m.insert(KEY.into(), json!(name));
        }
        None => {
            m.remove(KEY);
        }
    });
    let chat = chat_id_of(session_key).to_string();
    let payload = json!({ "event": "chat_model", "chat_id": chat, "preset": preset });
    let _ = state.events.send(BusEvent { chat_id: Some(chat), payload });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ask_user::tests::state_with_chat;
    use crate::events::{local_session_key, AgentEvent};

    #[test]
    fn a_choice_is_kept_and_told_also_before_the_first_message() {
        let (state, chat, root) = state_with_chat();
        let mut bus = state.subscribe();
        for key in [local_session_key(&chat), local_session_key("not-sent-yet")] {
            assert_eq!(of_chat(&state, &key), None);
            set(&state, &key, Some("nhanh"));
            assert_eq!(of_chat(&state, &key).as_deref(), Some("nhanh"));
            let told = bus.try_recv().unwrap();
            assert_eq!(told.chat_id.as_deref(), Some(chat_id_of(&key)));
            assert!(matches!(told.parsed(), AgentEvent::ChatModel { preset: Some(p) } if p == "nhanh"));
            set(&state, &key, None);
            assert_eq!(of_chat(&state, &key), None);
            assert!(matches!(bus.try_recv().unwrap().parsed(), AgentEvent::ChatModel { preset: None }));
        }
        let _ = std::fs::remove_dir_all(root);
    }
}
