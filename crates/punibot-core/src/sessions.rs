//! Session list and lifecycle operations used by the desktop app.

use serde_json::{json, Value};
use std::time::Duration;

use crate::events::{chat_id_from_key, local_session_key, LOCAL_SESSION_PREFIX};
use crate::state::{AppState, TemporaryChat, WorkspaceScope};

#[derive(Debug, Clone)]
pub struct SessionSummary {
    pub key: String,
    pub chat_id: String,
    pub title: String,
    pub preview: String,
    pub activity_ms: i64,
    pub archived: bool,
    pub pinned: bool,
    pub running: bool,
    pub project_path: Option<String>,
}

impl SessionSummary {
    pub fn display_title(&self) -> String {
        let t = self.title.trim();
        if !t.is_empty() {
            return t.to_string();
        }
        let p = self.preview.trim();
        if !p.is_empty() {
            return p.chars().take(48).collect();
        }
        say!("New chat", "Chat mới")
    }
}

/// Sessions from every source (local chats and external channels), pinned first,
/// then by most recent activity.
pub async fn list(state: &AppState, archived: bool) -> Vec<SessionSummary> {
    let rows = state.db.lock().unwrap().list_sessions(Some(archived)).unwrap_or_default();
    // Internal sessions (heartbeat, …) are not chats.
    let rows: Vec<_> = rows.into_iter().filter(|r| !r.key.starts_with("system:")).collect();
    let active = state.active_turns.read().await;
    let mut out: Vec<SessionSummary> = rows
        .into_iter()
        .map(|r| {
            let chat_id = chat_id_from_key(&r.key).to_string();
            let activity_ms = r.conversation_activity_ms.unwrap_or_else(|| {
                chrono::DateTime::parse_from_rfc3339(&r.updated_at).map(|d| d.timestamp_millis()).unwrap_or(0)
            });
            SessionSummary {
                running: active.contains_key(&chat_id),
                project_path: r
                    .workspace_scope
                    .as_ref()
                    .and_then(|s| s.get("project_path"))
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                key: r.key,
                chat_id,
                title: r.title,
                preview: r.preview,
                activity_ms,
                archived: r.archived,
                pinned: r.pinned,
            }
        })
        .collect();
    out.sort_by(|a, b| b.pinned.cmp(&a.pinned).then(b.activity_ms.cmp(&a.activity_ms)));
    out
}

/// Creates a chat id. The session row is written when the first message is sent.
pub async fn new_chat(state: &AppState, scope: Option<WorkspaceScope>) -> String {
    let chat_id = uuid::Uuid::new_v4().to_string();
    let scope = match scope {
        Some(s) => s,
        None => WorkspaceScope::from_default(&*state.config.read().await),
    };
    state.draft_scopes.write().await.insert(chat_id.clone(), scope);
    chat_id
}

/// A chat kept only in memory. It always runs in restricted mode.
pub async fn new_temporary_chat(state: &AppState) -> String {
    let chat_id = uuid::Uuid::new_v4().to_string();
    let path = state.config.read().await.agents.defaults.workspace.clone();
    state.temporary_chats.write().await.insert(
        chat_id.clone(),
        TemporaryChat { scope: WorkspaceScope::new(&path, true), model_messages: Vec::new(), archive: Default::default(), thread_events: Vec::new() },
    );
    chat_id
}

/// The user has left a temporary chat: nothing of it goes on where nobody can
/// see or stop it.
pub async fn discard_temporary_chat(state: &AppState, chat_id: &str) {
    crate::commands::end_conversation(state, chat_id, &local_session_key(chat_id), Duration::ZERO).await;
    state.temporary_chats.write().await.remove(chat_id);
    crate::coding::approval::forget(state, &local_session_key(chat_id));
    crate::plan_mode::forget(&local_session_key(chat_id));
}

pub async fn is_temporary(state: &AppState, chat_id: &str) -> bool {
    state.temporary_chats.read().await.contains_key(chat_id)
}

pub async fn scope_for(state: &AppState, chat_id: &str) -> WorkspaceScope {
    state.resolve_session_scope(&local_session_key(chat_id), chat_id).await
}

pub async fn set_scope(state: &AppState, chat_id: &str, scope: WorkspaceScope) {
    if let Some(tc) = state.temporary_chats.write().await.get_mut(chat_id) {
        // Temporary chats may change folder but never leave restricted mode.
        tc.scope = WorkspaceScope::new(&scope.project_path, true);
        return;
    }
    state.draft_scopes.write().await.insert(chat_id.to_string(), scope.clone());
    let key = local_session_key(chat_id);
    let db = state.db.lock().unwrap();
    if db.session_exists(&key) {
        let _ = db.update_metadata(&key, |m| {
            m.insert("workspace_scope".to_string(), scope.to_payload());
        });
    }
}

pub async fn rename(state: &AppState, key: &str, title: &str) {
    {
        let db = state.db.lock().unwrap();
        let _ = db.rename_session(key, title.trim());
        // `titles` leaves it alone from now on.
        let _ = db.update_metadata(key, |m| crate::titles::named_by_user(m, title));
    }
    state.broadcast_all(&json!({ "event": "sessions_changed" })).await;
}

pub async fn set_archived(state: &AppState, key: &str, archived: bool) {
    let _ = state.db.lock().unwrap().set_archived(&[key.to_string()], archived);
    state.broadcast_all(&json!({ "event": "sessions_changed" })).await;
}

pub async fn set_pinned(state: &AppState, key: &str, pinned: bool) {
    let _ = state.db.lock().unwrap().update_metadata(key, |m| {
        m.insert("pinned".to_string(), json!(pinned));
    });
    state.broadcast_all(&json!({ "event": "sessions_changed" })).await;
}

pub async fn delete(state: &AppState, key: &str) {
    let chat_id = chat_id_from_key(key);
    // Turns of channel chats run under the whole key.
    let runs_as = if key.starts_with(LOCAL_SESSION_PREFIX) { chat_id } else { key };
    crate::commands::end_conversation(state, runs_as, key, Duration::ZERO).await;
    state.draft_scopes.write().await.remove(chat_id);
    let _ = state.db.lock().unwrap().delete_session(key);
    state.broadcast_all(&json!({ "event": "sessions_changed" })).await;
}

/// Chats whose title or messages have the words of `query`: hits in the title
/// first, then those with the best passages. Accents and order do not matter.
pub async fn search(state: &std::sync::Arc<AppState>, query: &str, limit: usize) -> Vec<crate::session_search::Hit> {
    if query.trim().chars().count() < 2 {
        return Vec::new();
    }
    let (st, q) = (state.clone(), crate::session_search::Query { text: query.to_string(), limit, ..Default::default() });
    tokio::task::spawn_blocking(move || crate::session_search::find(&st.db, &q)).await.map(|f| f.hits).unwrap_or_default()
}

/// Stored thread events for a session, oldest first (at most `limit`).
pub async fn thread_events(state: &AppState, key: &str, limit: usize) -> Vec<Value> {
    if let Some(tc) = state.temporary_chats.read().await.get(chat_id_from_key(key)) {
        return tc.thread_events.clone();
    }
    let db = state.db.lock().unwrap();
    db.get_thread_events(key, limit).map(|(events, _, _)| events).unwrap_or_default()
}

/// Model-facing messages of a session. External channel chats only store these,
/// not thread events.
pub async fn messages(state: &AppState, key: &str) -> Vec<crate::db::StoredMessage> {
    state.db.lock().unwrap().get_messages(key).unwrap_or_default()
}

pub async fn is_running(state: &AppState, chat_id: &str) -> bool {
    state.active_turns.read().await.contains_key(chat_id)
}

/// Copies a chat into a new one, keeping only what was created before
/// `until_ms` (everything when `None`). Returns the new chat id.
pub async fn fork(state: &AppState, key: &str, until_ms: Option<i64>) -> Option<String> {
    let chat_id = uuid::Uuid::new_v4().to_string();
    let new_key = crate::events::local_session_key(&chat_id);
    let ok = {
        let db = state.db.lock().unwrap();
        let base = db.list_sessions(None).ok()?.into_iter().find(|r| r.key == key).map(|r| r.title).unwrap_or_default();
        let title = format!("{} (fork)", if base.trim().is_empty() { "Chat" } else { base.trim() });
        let ok = db.fork_session(key, &new_key, 0, Some(&title)).ok()?;
        if let Some(t) = until_ms {
            let _ = db.truncate_from_time(&new_key, t);
        }
        let _ = db.update_metadata(&new_key, |m| {
            for k in ["archived_summary", "archived_upto", "archived_at_ms", "goal", "pinned"] {
                m.remove(k);
            }
        });
        let _ = db.set_title_and_preview(&new_key, None, None, chrono::Utc::now().timestamp_millis());
        ok
    };
    state.broadcast_all(&serde_json::json!({ "event": "sessions_changed" })).await;
    ok.then_some(chat_id)
}

/// Removes a message (sent at `created_at_ms`) and everything after it, so it
/// can be edited and sent again.
pub async fn truncate_from(state: &AppState, key: &str, created_at_ms: i64) {
    let chat_id = chat_id_from_key(key).to_string();
    crate::commands::stop_turn(state, &chat_id).await;
    {
        let db = state.db.lock().unwrap();
        let _ = db.truncate_from_time(key, created_at_ms);
        let _ = db.update_metadata(key, |m| {
            for k in ["archived_summary", "archived_upto", "archived_at_ms"] {
                m.remove(k);
            }
        });
    }
    // Files and skills it had in front of it may be gone with those messages.
    crate::tools::file_state::forget(key);
    state.send_to_chat(&chat_id, &serde_json::json!({ "event": "history_invalidated", "chat_id": chat_id })).await;
}

/// The goal of a chat, for the GUI.
pub fn goal(state: &AppState, key: &str) -> Option<crate::goals::Goal> {
    crate::goals::read_goal(state, key)
}

/// The model preset a chat was given (picked in it, or when it began).
pub fn model_preset(state: &AppState, key: &str) -> Option<String> {
    state.db.lock().ok()?.get_metadata(key).get("model_preset").and_then(serde_json::Value::as_str).map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ask_user::tests::state_with_chat;
    use crate::tools::file_state::{self, Known};

    /// Read on a message that is edited and sent again: the model has to get
    /// the file once more, and may not overwrite it unseen.
    #[tokio::test]
    async fn what_was_read_is_forgotten_with_the_messages() {
        let (state, chat, root) = state_with_chat();
        let key = local_session_key(&chat);
        let file = root.join("a.rs");
        std::fs::write(&file, "fn a() {}").unwrap();
        let content = file_state::hash(b"fn a() {}");
        file_state::was_read(&key, &file, "1-1", content);
        assert!(!file_state::shown_before(&key, "skill:x", "text"));
        assert!(file_state::already_shown(&key, &file, "1-1", content));
        truncate_from(&state, &key, 0).await;
        assert!(!file_state::already_shown(&key, &file, "1-1", content));
        assert!(!file_state::shown_before(&key, "skill:x", "text"));
        assert_eq!(file_state::known(&key, &file, content), Known::Never);
        let _ = std::fs::remove_dir_all(root);
    }
}
