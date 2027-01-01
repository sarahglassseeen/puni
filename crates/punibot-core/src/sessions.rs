//! Session list and lifecycle operations used by the desktop app.

use serde_json::{json, Value};
use std::time::Duration;

use crate::events::{chat_id_from_key, chat_id_of, local_session_key};
use crate::state::{AppState, TemporaryChat, WorkspaceScope};

#[derive(Debug, Clone)]
pub struct SessionSummary {
    pub key: String,
    /// The id its events carry ([`chat_id_of`]).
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
            return short_name(p, 48);
        }
        say!("New chat", "Chat mới")
    }
}

/// The beginning of `text` in one line, at most `most` characters: cut between
/// two words and with "…" when something is missing.
pub fn short_name(text: &str, most: usize) -> String {
    let mut line = String::new();
    let mut n = 0;
    // (No further than needed: the text may be a whole document.)
    for w in text.split_whitespace() {
        n += w.chars().count() + usize::from(!line.is_empty());
        if !line.is_empty() {
            line.push(' ');
        }
        line.extend(w.chars().take(most + 1));
        if n > most {
            break;
        }
    }
    if n <= most {
        return line;
    }
    let head: String = line.chars().take(most.saturating_sub(1)).collect();
    // The next letter tells whether the last word is whole.
    let whole = line[head.len()..].starts_with(' ');
    let cut = if whole { head.as_str() } else { head.rfind(' ').filter(|i| head[..*i].chars().count() > most / 2).map_or(head.as_str(), |i| &head[..i]) };
    format!("{}…", cut.trim_end_matches([',', ';', ':', '-', '.', ' ']))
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
            let chat_id = chat_id_of(&r.key).to_string();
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

/// The chats a turn runs in, by the chat id [`list`] gives them. Also those
/// that stand in no list: temporary and archived ones, and a new one whose row
/// is not written yet.
pub async fn running(state: &AppState) -> std::collections::HashSet<String> {
    state.active_turns.read().await.keys().cloned().collect()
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
    let path = WorkspaceScope::from_default(&*state.config.read().await).project_path;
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
    put_scope(state, &local_session_key(chat_id), scope).await;
}

/// Gives a chat another folder, another permission, or both. What is not named
/// stays as the chat has it now: whoever asks may still show something older (the
/// other was changed on the phone meanwhile), and must not write that back.
/// Returns what the chat has then.
pub async fn change_scope(state: &AppState, key: &str, folder: Option<&str>, restrict: Option<bool>) -> WorkspaceScope {
    static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _one = ONE.lock().await;
    let now = state.resolve_session_scope(key, chat_id_of(key)).await;
    put_scope(state, key, WorkspaceScope::new(folder.unwrap_or(&now.project_path), restrict.unwrap_or(now.restrict_to_workspace))).await;
    state.resolve_session_scope(key, chat_id_of(key)).await
}

async fn put_scope(state: &AppState, key: &str, scope: WorkspaceScope) {
    let chat_id = chat_id_of(key);
    // Temporary chats may change folder but never leave restricted mode.
    let temporary = state.temporary_chats.write().await.get_mut(chat_id).map(|tc| tc.scope = WorkspaceScope::new(&scope.project_path, true)).is_some();
    if !temporary {
        state.draft_scopes.write().await.insert(chat_id.to_string(), scope.clone());
        let db = state.db.lock().unwrap();
        if db.session_exists(key) {
            let _ = db.update_metadata(key, |m| {
                m.insert("workspace_scope".to_string(), scope.to_payload());
            });
        }
    }
    // The window and the phones show the folder and the permission of a chat.
    state.broadcast_all(&json!({ "event": "sessions_changed" })).await;
}

/// What did not come about, in words for the owner. `e`: what the database said.
pub(crate) fn not_saved(what: &str, e: impl std::fmt::Display) -> String {
    let folder = crate::config::data_dir();
    let drive = folder.components().next().map(|c| c.as_os_str().to_string_lossy().into_owned()).unwrap_or_default();
    say!(
        "{what} ({e}). Mostly the drive is full: free some space on {drive} and try again.",
        "{what} ({e}). Thường là do ổ đĩa đầy: hãy dọn bớt chỗ trên ổ {drive} rồi thử lại."
    )
}

/// `Err`: the chat keeps its name, and why, for the owner.
pub async fn rename(state: &AppState, key: &str, title: &str) -> Result<(), String> {
    let done = {
        let db = state.db.lock().unwrap();
        // `titles` leaves it alone from now on.
        db.rename_session(key, title.trim()).and_then(|()| db.update_metadata(key, |m| crate::titles::named_by_user(m, title)))
    };
    done.map_err(|e| not_saved(&say!("The chat could not be renamed", "Chưa đổi được tên cuộc trò chuyện"), e))?;
    state.broadcast_all(&json!({ "event": "sessions_changed" })).await;
    Ok(())
}

/// `Err`: the chat stays where it is, and why, for the owner.
pub async fn set_archived(state: &AppState, key: &str, archived: bool) -> Result<(), String> {
    let done = state.db.lock().unwrap().set_archived(&[key.to_string()], archived);
    done.map_err(|e| {
        let what = if archived { say!("The chat could not be archived", "Chưa lưu trữ được cuộc trò chuyện") } else { say!("The chat could not be taken out of the archive", "Chưa bỏ lưu trữ được cuộc trò chuyện") };
        not_saved(&what, e)
    })?;
    state.broadcast_all(&json!({ "event": "sessions_changed" })).await;
    Ok(())
}

pub async fn set_pinned(state: &AppState, key: &str, pinned: bool) {
    let _ = state.db.lock().unwrap().update_metadata(key, |m| {
        m.insert("pinned".to_string(), json!(pinned));
    });
    state.broadcast_all(&json!({ "event": "sessions_changed" })).await;
}

/// `Err`: the chat is still there with all that was said in it, only what ran in it
/// has ended; and why, for the owner.
pub async fn delete(state: &AppState, key: &str) -> Result<(), String> {
    let chat_id = chat_id_of(key);
    crate::commands::end_conversation(state, chat_id, key, Duration::ZERO).await;
    let done = state.db.lock().unwrap().delete_session(key);
    done.map_err(|e| not_saved(&say!("The chat could not be deleted, so it is still there", "Chưa xoá được cuộc trò chuyện nên nó vẫn còn đó"), e))?;
    state.draft_scopes.write().await.remove(chat_id);
    state.broadcast_all(&json!({ "event": "sessions_changed" })).await;
    Ok(())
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

/// What the user wrote in a chat while it works that the turn has not read
/// yet: (input id, text). The reports of helpers and commands are not theirs.
pub fn queued(state: &AppState, chat_id: &str) -> Vec<(String, String)> {
    let pending = state.pending.lock().unwrap();
    let Some(inputs) = pending.get(chat_id) else { return Vec::new() };
    inputs.iter().filter(|i| i.origin == crate::agent::InputOrigin::User).map(|i| (i.input_id.clone(), i.as_typed())).collect()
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
        // All of it or nothing: half a copy would stay in the list. And in one
        // go, for the window and every running turn wait for it.
        let copied = db.atomically(|| {
            if !db.fork_session(key, &new_key, until_ms, Some(&title)).map_err(|e| e.to_string())? {
                return Ok(false);
            }
            let all = db.get_messages(key).map_err(|e| e.to_string())?;
            let until = until_ms.unwrap_or(i64::MAX);
            let stand = all.iter().position(|m| m.created_at_ms >= until).unwrap_or(all.len());
            let todos = db.last_todos(&new_key);
            db.update_metadata(&new_key, |m| {
                // A chat of its own: it has its own handle, and does not follow
                // the conversation the first one was imported from.
                for k in ["goal", "pinned", "imported_from", "session_handle"] {
                    m.remove(k);
                }
                forget_gone(m, &all, stand, until, todos.clone());
            })
            .map_err(|e| e.to_string())?;
            db.set_title_and_preview(&new_key, None, None, chrono::Utc::now().timestamp_millis()).map_err(|e| e.to_string())?;
            Ok(true)
        });
        copied.unwrap_or(false)
    };
    state.broadcast_all(&serde_json::json!({ "event": "sessions_changed" })).await;
    ok.then_some(chat_id)
}

/// A stored call: the tool, its arguments, and what came of it (`None`: nobody wrote that down).
type Call<'a> = (String, Value, Option<&'a str>);

fn calls_in(messages: &[crate::db::StoredMessage]) -> Vec<Call<'_>> {
    let results: std::collections::HashMap<&str, &str> = messages.iter().filter_map(|m| Some((m.tool_call_id.as_deref()?, m.content.as_str()))).collect();
    let with_result = |c: &Value| {
        let (name, args) = crate::tools::stored_call(c);
        (name, args, c["id"].as_str().and_then(|id| results.get(id).copied()))
    };
    messages.iter().filter_map(|m| m.tool_calls.as_ref()?.as_array()).flatten().map(with_result).collect()
}

/// Whether a call gave a goal the words it had from then on.
fn words_a_goal((name, args, result): &Call<'_>) -> bool {
    (name == "create_goal" || name == "update_goal" && args["action"] == "replace") && result.is_none_or(|r| r.starts_with("Goal "))
}

/// Takes out of a chat's metadata what belongs to messages it does not have
/// (any more). Of the messages `all` the first `stand` are there as they were,
/// the others, from `cut_ms` on, are not; `todos` is the task list as it was before them.
fn forget_gone(m: &mut serde_json::Map<String, Value>, all: &[crate::db::StoredMessage], stand: usize, cut_ms: i64, todos: Option<Value>) {
    let (kept, gone) = all.split_at(stand);
    let number = |k: &str| m.get(k).and_then(Value::as_i64);
    // A checkpoint stays as long as it knows nothing of them: one that was
    // written in the middle of a turn was made from all that had been said.
    // (Older versions may not have kept when.)
    if !(number("archived_at_ms").is_some_and(|at| at < cut_ms) && number("archived_upto").is_some_and(|n| n <= stand as i64)) {
        for k in crate::context::ARCHIVED {
            m.remove(k);
        }
    }
    if gone.is_empty() {
        return;
    }
    match todos {
        Some(list) => m.insert("todos".into(), list),
        None => m.remove("todos"),
    };
    let calls = calls_in(gone);
    if calls.iter().any(|(name, ..)| name == "present_plan") {
        m.remove("plan_file");
    }
    // `resume` would go on with work of another agent that is not in the chat:
    // its session goes with the call that began it. One that was only gone on
    // with there stays, for the messages that are left still speak of it.
    let runs = |calls: &[Call<'_>]| -> Vec<(&'static str, Option<bool>)> {
        calls.iter().filter(|(name, ..)| name == "coding_agent").filter_map(|(_, args, result)| crate::coding::cli_agents::session_of(args, *result)).collect()
    };
    let there = runs(&calls);
    if !there.is_empty() {
        let before = runs(&calls_in(kept));
        let of = |runs: &[(&'static str, Option<bool>)], cli: &str| runs.iter().filter(|r| r.0 == cli).map(|r| r.1).collect::<Vec<_>>();
        m.retain(|k, _| {
            let Some(cli) = k.strip_prefix("cli_session_") else { return true };
            let (before, there) = (of(&before, cli), of(&there, cli));
            there.is_empty() || before.iter().any(Option::is_some) && !there.contains(&Some(true))
        });
    }
    let Some(goal) = m.get_mut("goal") else { return };
    if goal["created_at_ms"].as_i64().unwrap_or(0) >= cut_ms {
        m.remove("goal");
    } else if calls.iter().any(|c| c.0 == "update_goal" && words_a_goal(c)) {
        // An older goal that got other words there, which nobody wants any more:
        // it has those from before again, and waits until it is taken up.
        let Some((_, args, _)) = calls_in(kept).into_iter().rev().find(words_a_goal) else {
            m.remove("goal");
            return;
        };
        let words = |k: &str| args[k].as_str().unwrap_or("").trim();
        goal["objective"] = json!(words("objective"));
        goal["ui_summary"] = json!(words("ui_summary").chars().take(120).collect::<String>());
        goal["missing"] = json!([]);
        goal["status"] = json!("blocked");
        goal["recap"] = json!(say!("The message that changed this goal was edited or removed: it is the one from before again.", "Tin nhắn đã đổi mục tiêu này vừa được sửa hoặc bỏ đi, nên mục tiêu trở lại như trước đó."));
    }
}

/// What came of [`truncate_from`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Truncated {
    Done,
    /// A turn runs in the chat: nothing was touched.
    Busy,
    /// The message is not in the chat any more: nothing was touched.
    Gone,
    /// The database could not be read or written: nothing was touched.
    Failed,
}

/// Removes a message of the user (`text`, sent at `created_at_ms`) and
/// everything after it, so that an edited one can take its place. The caller
/// reads the chat again: told of it by an event, the app would do so when the
/// new message is there already, and show that one twice.
pub async fn truncate_from(state: &AppState, key: &str, created_at_ms: i64, text: &str) -> Truncated {
    // Held to the end, so that no turn begins in between: work that goes on
    // would write behind what was cut off.
    let turns = state.active_turns.read().await;
    if turns.contains_key(chat_id_of(key)) {
        return Truncated::Busy;
    }
    let changed_goal = {
        let db = state.db.lock().unwrap();
        let before = db.get_messages(key).unwrap_or_default();
        match db.truncate_from_message(key, created_at_ms, text) {
            Ok(true) => {}
            Ok(false) => return Truncated::Gone,
            Err(_) => return Truncated::Failed,
        }
        let stand = db.count_messages(key).unwrap_or(0).min(before.len());
        let todos = db.last_todos(key);
        let goal = || db.get_metadata(key).get("goal").cloned();
        let had = goal();
        let _ = db.update_metadata(key, |m| forget_gone(m, &before, stand, created_at_ms, todos.clone()));
        goal() != had
    };
    // Files and skills it had in front of it may be gone with those messages.
    crate::tools::file_state::forget(key);
    // Nor does anybody wait for a build one of them has started.
    crate::commands::forget_work_since(state, key, created_at_ms).await;
    if changed_goal {
        crate::goals::publish(state, chat_id_of(key), goal(state, key).as_ref()).await;
    }
    Truncated::Done
}

/// Whether a message of the user is still in the chat, as [`truncate_from`]
/// would look for it.
pub fn has_message(state: &AppState, key: &str, created_at_ms: i64, text: &str) -> bool {
    state.db.lock().unwrap().has_message(key, created_at_ms, text)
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
    #[test]
    fn names_end_between_words() {
        use super::short_name;
        assert_eq!(short_name("Sửa  lỗi\nđăng nhập", 60), "Sửa lỗi đăng nhập");
        let long = "sửa 14 lỗi còn lại cũng như làm sao tối ưu được không tiêu tốn requests đi nhé";
        assert_eq!(short_name(long, 60), "sửa 14 lỗi còn lại cũng như làm sao tối ưu được không tiêu…");
        for most in 5..90 {
            let name = short_name(long, most);
            assert!(name.chars().count() <= most, "{most}: {name}");
            let part = name.trim_end_matches('…');
            assert!(long.starts_with(part) && (most < 12 || long[part.len()..].starts_with(' ') || part == long), "{most}: {name}");
        }
        // One endless word is cut where the room ends.
        assert_eq!(short_name(&"x".repeat(500), 10), format!("{}…", "x".repeat(9)));
        assert_eq!(short_name("", 10), "");
    }

    use super::*;
    use crate::ask_user::tests::state_with_chat;
    use crate::tools::file_state::{self, Known};

    /// A chat at work is known although no list has it: the Stop button and
    /// "Thinking" go by this.
    #[tokio::test]
    async fn a_chat_that_works_is_known_without_a_row() {
        let (state, archived, root) = state_with_chat();
        state.db.lock().unwrap().ensure_session("telegram:77", None, None).unwrap();
        set_archived(&state, &local_session_key(&archived), true).await.unwrap();
        let temporary = new_temporary_chat(&state).await;
        let fresh = new_chat(&state, None).await;
        for id in [&archived, &temporary, &fresh, &"telegram:77".to_string()] {
            let (cancel, _) = tokio::sync::watch::channel(false);
            state.active_turns.write().await.insert(id.clone(), crate::state::ActiveTurn { turn_id: "t".into(), started_at: 0.0, cancel });
        }
        let listed: Vec<(String, bool)> = list(&state, false).await.into_iter().map(|s| (s.chat_id, s.running)).collect();
        assert_eq!(listed, [("telegram:77".to_string(), true)], "a chat of a channel runs under its whole key");
        let mut at_work: Vec<String> = running(&state).await.into_iter().collect();
        let mut expected = vec![archived, temporary, fresh.clone(), "telegram:77".to_string()];
        at_work.sort();
        expected.sort();
        assert_eq!(at_work, expected);
        state.active_turns.write().await.remove(&fresh);
        assert!(!running(&state).await.contains(&fresh));
        let _ = std::fs::remove_dir_all(root);
    }

    /// A message that waits is on the screen in every chat that is opened, and
    /// can be taken back; what a helper reports is no message of the user.
    #[tokio::test]
    async fn what_waits_in_a_chat_is_what_the_user_wrote() {
        use crate::agent::{unqueue, InputOrigin, TurnInput};
        let (state, chat, root) = state_with_chat();
        assert!(queued(&state, &chat).is_empty());
        let (mine, report) = (TurnInput::user("kể thêm nhé".into(), vec![], vec![]), TurnInput::background(InputOrigin::Subagent, "xong".into(), "xong".into()));
        let id = mine.input_id.clone();
        state.pending.lock().unwrap().insert(chat.clone(), vec![report, mine]);
        assert_eq!(queued(&state, &chat), [(id.clone(), "kể thêm nhé".to_string())]);
        assert!(unqueue(&state, &chat, &id).is_some());
        assert!(queued(&state, &chat).is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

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
        said(&state, &key, "đọc a.rs", 5);
        assert_eq!(truncate_from(&state, &key, 5, "đọc a.rs").await, Truncated::Done);
        assert!(!file_state::already_shown(&key, &file, "1-1", content));
        assert!(!file_state::shown_before(&key, "skill:x", "text"));
        assert_eq!(file_state::known(&key, &file, content), Known::Never);
        let _ = std::fs::remove_dir_all(root);
    }

    /// A message of the user, as a turn stores it.
    fn said(state: &AppState, key: &str, text: &str, at_ms: i64) {
        let db = state.db.lock().unwrap();
        db.append_thread_event(key, Some("t"), 1, &json!({ "event": "user_message", "text": text, "created_at_ms": at_ms }), at_ms).unwrap();
        write(&db, key, "user", text, at_ms);
    }

    fn write(db: &crate::db::DbStore, key: &str, role: &str, text: &str, at_ms: i64) {
        let m = crate::db::StoredMessage { role: role.into(), content: text.into(), tool_calls: None, tool_call_id: None, name: None, media: None, created_at_ms: at_ms, unseen: None };
        db.append_message(key, &m).unwrap();
    }

    /// An edited message takes the place of the one that was picked, and of no
    /// other: not while a turn works, and not when the chat was read anew from
    /// another app meanwhile and has something else at that time.
    #[tokio::test]
    async fn only_the_message_that_was_picked_makes_room() {
        let (state, chat, root) = state_with_chat();
        let key = local_session_key(&chat);
        said(&state, &key, "chào", 10);
        {
            let db = state.db.lock().unwrap();
            write(&db, &key, "assistant", "Chào bạn.", 11);
            // An imported turn ends at the time of the next message.
            db.append_thread_event(&key, Some("t"), 2, &json!({ "event": "turn_end", "outcome": "completed", "created_at_ms": 12 }), 12).unwrap();
        }
        // Read in one go with the next one.
        said(&state, &key, "một câu thôi", 12);
        said(&state, &key, "dịch câu này", 12);
        write(&state.db.lock().unwrap(), &key, "assistant", "Đây ạ.", 13);
        let texts = async || messages(&state, &key).await.into_iter().map(|m| m.content).collect::<Vec<_>>();

        assert!(has_message(&state, &key, 12, "dịch câu này") && !has_message(&state, &key, 12, "dịch câu khác") && !has_message(&state, &key, 13, "dịch câu này"));
        assert_eq!(truncate_from(&state, &key, 12, "dịch câu khác").await, Truncated::Gone);
        let (cancel, stopped) = tokio::sync::watch::channel(false);
        state.active_turns.write().await.insert(chat.clone(), crate::state::ActiveTurn { turn_id: "t".into(), started_at: 0.0, cancel });
        assert_eq!(truncate_from(&state, &key, 12, "dịch câu này").await, Truncated::Busy);
        assert!(!*stopped.borrow(), "the work goes on");
        assert_eq!((texts().await.len(), thread_events(&state, &key, 50).await.len()), (5, 4));

        state.active_turns.write().await.clear();
        assert_eq!(truncate_from(&state, &key, 12, "dịch câu này").await, Truncated::Done);
        assert_eq!(texts().await, ["chào", "Chào bạn.", "một câu thôi"]);
        let left = thread_events(&state, &key, 50).await;
        assert!(left.len() == 3 && left[1]["event"] == "turn_end" && left[2]["text"] == "một câu thôi", "{left:?}");
        assert_eq!(truncate_from(&state, &key, 12, "dịch câu này").await, Truncated::Gone);
        let _ = std::fs::remove_dir_all(root);
    }

    /// The disk is full, or another program holds the file: the chat and what
    /// the model gets of it stay whole, and nobody says that the message is gone.
    #[tokio::test]
    async fn a_database_that_refuses_loses_nothing() {
        let (state, chat, root) = state_with_chat();
        let key = local_session_key(&chat);
        said(&state, &key, "một", 10);
        said(&state, &key, "hai", 20);
        let sql = |s: &str| state.db.lock().unwrap().conn.execute_batch(s).unwrap();
        for table in ["rs_messages", "rs_thread_events"] {
            sql(&format!("CREATE TRIGGER no BEFORE DELETE ON {table} BEGIN SELECT RAISE(ABORT, 'database or disk is full'); END"));
            assert_eq!(truncate_from(&state, &key, 20, "hai").await, Truncated::Failed, "{table}");
            assert_eq!((messages(&state, &key).await.len(), thread_events(&state, &key, 50).await.len()), (2, 2), "{table}");
            sql("DROP TRIGGER no");
        }
        assert_eq!(truncate_from(&state, &key, 20, "hai").await, Truncated::Done);
        assert_eq!((messages(&state, &key).await.len(), thread_events(&state, &key, 50).await.len()), (1, 1));
        sql("DROP TABLE rs_thread_events");
        assert!(has_message(&state, &key, 10, "một"));
        assert_eq!(truncate_from(&state, &key, 10, "một").await, Truncated::Failed);
        assert_eq!(messages(&state, &key).await.len(), 1);
        let _ = std::fs::remove_dir_all(root);
    }

    /// The same with the list of chats and with `/new`: whoever asked for it hears why,
    /// and the chat is as it was.
    #[tokio::test]
    async fn what_was_not_saved_is_told() {
        let (state, chat, root) = state_with_chat();
        let key = local_session_key(&chat);
        // (Nothing of the user's: the journal would ask a model about it.)
        write(&state.db.lock().unwrap(), &key, "assistant", "Đã xong.", 10);
        state.db.lock().unwrap().append_thread_event(&key, Some("t"), 1, &json!({ "event": "stream_end", "text": "Đã xong." }), 10).unwrap();
        rename(&state, &key, " Việc nhà ").await.unwrap();
        set(&state, &key, json!({ "todos": [1], "goal": { "objective": "g" } }));
        let now = async || {
            let listed = list(&state, false).await.into_iter().map(|s| (s.title, s.preview)).collect::<Vec<_>>();
            (listed, messages(&state, &key).await.len(), thread_events(&state, &key, 9).await.len(), metadata(&state, &key).to_string())
        };
        state.db.lock().unwrap().set_title_and_preview(&key, None, Some("Đã xong."), 10).unwrap();
        let before = now().await;
        let sql = |s: &str| state.db.lock().unwrap().conn.execute_batch(s).unwrap();
        // Whichever step of it the drive has no room for.
        for step in ["UPDATE ON rs_sessions", "DELETE ON rs_messages", "DELETE ON rs_thread_events"] {
            sql(&format!("CREATE TRIGGER no BEFORE {step} BEGIN SELECT RAISE(ABORT, 'database or disk is full'); END"));
            let why = crate::commands::reset_session(&state, &chat, &key, false).await.unwrap_err();
            assert!(why.contains("(database or disk is full)") && !why.contains('{'), "{why}");
            assert_eq!(now().await, before, "{step}");
            sql("DROP TRIGGER no");
        }
        for table in ["UPDATE", "DELETE"].map(|what| format!("{what} ON rs_sessions")) {
            sql(&format!("CREATE TRIGGER no_{} BEFORE {table} BEGIN SELECT RAISE(ABORT, 'database or disk is full'); END", &table[..6]));
        }
        for done in [rename(&state, &key, "Việc khác").await, set_archived(&state, &key, true).await, delete(&state, &key).await] {
            assert!(done.unwrap_err().contains("(database or disk is full)"));
        }
        assert_eq!(now().await, before);
        sql("DROP TRIGGER no_UPDATE; DROP TRIGGER no_DELETE");

        // With room again each of them does what it did.
        crate::commands::reset_session(&state, &chat, &key, false).await.unwrap();
        let (listed, said, events, meta) = now().await;
        assert_eq!((listed, said, events), (vec![("Việc nhà".to_string(), String::new())], 0, 0));
        assert!(!meta.contains("todos") && !meta.contains("goal"), "{meta}");
        set_archived(&state, &key, true).await.unwrap();
        assert!(list(&state, false).await.is_empty() && list(&state, true).await.len() == 1);
        delete(&state, &key).await.unwrap();
        assert!(list(&state, true).await.is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    fn metadata(state: &AppState, key: &str) -> Value {
        state.db.lock().unwrap().get_metadata(key)
    }

    fn set(state: &AppState, key: &str, fields: Value) {
        let fields = fields.as_object().unwrap().clone();
        state.db.lock().unwrap().update_metadata(key, |m| m.extend(fields.clone())).unwrap();
    }

    /// Ten questions and answers, one every ten milliseconds, the first at 10.
    fn talk(state: &AppState, key: &str) {
        for i in 1..=10 {
            said(state, key, &format!("câu {i}"), i * 10);
            write(&state.db.lock().unwrap(), key, "assistant", &format!("đáp {i}"), i * 10 + 1);
        }
    }

    fn chat_of(state: &AppState) -> String {
        let key = local_session_key(&uuid::Uuid::new_v4().to_string());
        state.db.lock().unwrap().ensure_session(&key, None, None).unwrap();
        talk(state, &key);
        key
    }

    /// `/compact`, one more question, and the pencil on that: what was summed up
    /// is not sent (and paid for) in full again.
    #[tokio::test]
    async fn a_checkpoint_outlives_an_edit_behind_it() {
        let (state, _, root) = state_with_chat();
        // The checkpoint stands for six messages and knows what was said until `at`.
        let begin = |upto: usize, at: Value| {
            let key = chat_of(&state);
            set(&state, &key, json!({ "archived_summary": "S", "archived_upto": upto, "archived_at_ms": at }));
            key
        };
        let first = async |key: &str| {
            let (history, archive) = crate::context::load(&state, key, None).await;
            let wire = crate::context::wire_from(&history, &archive, false, None);
            (wire.len(), wire[0]["content"].as_str().unwrap().contains("[Checkpoint of the conversation"))
        };
        let key = begin(6, json!(85));
        assert_eq!(truncate_from(&state, &key, 90, "câu 9").await, Truncated::Done);
        assert_eq!(metadata(&state, &key)["archived_upto"], 6);
        assert_eq!(first(&key).await, (11, true));
        // An edit of what it stands for, or of what it was told, or nobody knows.
        for (upto, at, edited) in [(6, json!(31), 30), (6, json!(85), 80), (6, json!(80), 80), (6, Value::Null, 90)] {
            let key = begin(upto, at.clone());
            assert_eq!(truncate_from(&state, &key, edited, &format!("câu {}", edited / 10)).await, Truncated::Done);
            assert!(crate::context::ARCHIVED.iter().all(|k| metadata(&state, &key).get(*k).is_none()), "{at} {edited}");
            assert_eq!(first(&key).await, ((edited as usize / 10 - 1) * 2, false));
        }
        // A copy follows the same rule; a whole one has all of it.
        let key = begin(6, json!(85));
        for (until, sent) in [(None, (15, true)), (Some(90), (11, true)), (Some(80), (14, false)), (Some(30), (4, false))] {
            let copy = local_session_key(&fork(&state, &key, until).await.unwrap());
            assert_eq!(first(&copy).await, sent, "{until:?}");
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// A call of the assistant, with its result when there is one.
    fn called(state: &AppState, key: &str, name: &str, args: &Value, result: Option<&str>, at_ms: i64) {
        let id = format!("{name}{at_ms}");
        let call = json!([{ "id": id, "type": "function", "function": { "name": name, "arguments": args.to_string() } }]);
        let mut m = crate::db::StoredMessage { role: "assistant".into(), content: String::new(), tool_calls: Some(call), tool_call_id: None, name: None, media: None, created_at_ms: at_ms, unseen: None };
        let db = state.db.lock().unwrap();
        db.append_message(key, &m).unwrap();
        if let Some(text) = result {
            (m.role, m.content, m.tool_calls, m.tool_call_id, m.name) = ("tool".into(), text.into(), None, Some(id), Some(name.into()));
            db.append_message(key, &m).unwrap();
        }
    }

    /// The pencil on the message that asked for a goal: PUNI does not go back to
    /// a task nobody asks for any more.
    #[tokio::test]
    async fn work_goes_with_the_message_that_asked_for_it() {
        let (state, _, root) = state_with_chat();
        let calls = |key: &str, name: &str, args: Value, at_ms: i64| called(&state, key, name, &args, None, at_ms);
        let list = |key: &str, items: Value, at_ms: i64| {
            state.db.lock().unwrap().append_thread_event(key, Some("t"), 3, &json!({ "event": "todos", "todos": items, "created_at_ms": at_ms }), at_ms).unwrap();
            set(&state, key, json!({ "todos": items }));
        };
        let goal_at = |at: i64, status: &str| json!({ "objective": "làm báo cáo A", "status": status, "created_at_ms": at, "updated_at_ms": 999 });
        let key = chat_of(&state);
        list(&key, json!([{ "content": "Việc cũ", "status": "completed" }]), 105);
        set(&state, &key, json!({ "cli_session_claude": "c-1" }));
        said(&state, &key, "làm báo cáo A", 200);
        list(&key, json!([{ "content": "Thu số liệu", "status": "in_progress" }]), 210);
        set(&state, &key, json!({ "goal": goal_at(205, "active"), "plan_file": { "path": "p.md" } }));
        calls(&key, "present_plan", json!({ "plan": "…" }), 220);
        calls(&key, "coding_agent", json!({ "agent": "claude", "task": "…" }), 221);

        let copy = local_session_key(&fork(&state, &key, None).await.unwrap());
        let m = metadata(&state, &copy);
        assert!(m.get("goal").is_none() && m["todos"][0]["content"] == "Thu số liệu" && m["plan_file"]["path"] == "p.md" && m["cli_session_claude"] == "c-1", "{m}");
        let mut bus = state.subscribe();
        assert_eq!(truncate_from(&state, &key, 200, "làm báo cáo A").await, Truncated::Done);
        let copy = local_session_key(&fork(&state, &copy, Some(200)).await.unwrap());
        for m in [metadata(&state, &key), metadata(&state, &copy)] {
            assert!(["goal", "plan_file", "cli_session_claude"].iter().all(|k| m.get(*k).is_none()), "{m}");
            assert_eq!(m["todos"], json!([{ "content": "Việc cũ", "status": "completed" }]), "the list is the one from before");
        }
        let told = bus.try_recv().unwrap().payload;
        assert!(told["event"] == "goal_state" && told["goal"].is_null(), "{told}");

        // One that is older than the message goes on, unless its words came with it.
        set(&state, &key, json!({ "goal": goal_at(15, "active") }));
        said(&state, &key, "nhanh lên", 300);
        assert_eq!(truncate_from(&state, &key, 300, "nhanh lên").await, Truncated::Done);
        assert!(goal(&state, &key).unwrap().is_active());
        // Then it has the words from before again and waits, also when Stop was
        // pressed before the pencil.
        called(&state, &key, "create_goal", &json!({ "objective": "làm báo cáo A", "ui_summary": "Báo cáo A" }), Some("Goal recorded. Keep working."), 310);
        called(&state, &key, "update_goal", &json!({ "action": "replace", "objective": "làm báo cáo C" }), Some("Error: not run."), 311);
        let change = async |result: &str, status: &str| {
            said(&state, &key, "đổi sang báo cáo B", 400);
            called(&state, &key, "update_goal", &json!({ "action": "replace", "objective": "làm báo cáo B" }), Some(result), 410);
            set(&state, &key, json!({ "goal": { "objective": "làm báo cáo B", "status": status, "missing": ["bảng B"], "created_at_ms": 15 } }));
            assert_eq!(truncate_from(&state, &key, 400, "đổi sang báo cáo B").await, Truncated::Done);
            goal(&state, &key)
        };
        for status in ["active", "blocked"] {
            let g = change("Goal replaced. Keep working.", status).await.unwrap();
            assert!(g.status == "blocked" && !g.recap.is_empty() && g.missing.is_empty(), "{g:?}");
            assert_eq!((g.objective.as_str(), g.label()), ("làm báo cáo A", "Báo cáo A"), "{status}");
        }
        // (A change that was refused has changed nothing.)
        assert!(change("The user said no.", "active").await.is_some_and(|g| g.is_active()));
        // The first list goes with the message it was made for.
        assert_eq!(truncate_from(&state, &key, 100, "câu 10").await, Truncated::Done);
        assert!(metadata(&state, &key).get("todos").is_none());
        // Nobody has the old words any more: better no goal than the one he took back.
        assert!(change("Goal replaced. Keep working.", "blocked").await.is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    /// The pencil on a message for which a coding CLI went on with its work:
    /// what is left of the chat speaks of that session, so it can still be gone
    /// on with. One that began there goes, and other CLIs keep theirs.
    #[tokio::test]
    async fn a_coding_cli_keeps_the_session_the_chat_still_speaks_of() {
        use crate::coding::cli_agents::about_session;
        let (state, _, root) = state_with_chat();
        let ended = |kept: bool, anew: bool| format!("[Claude Code finished in 3 s{}]\n\nXong.", about_session(kept, anew));
        let refused = "The user said no.".to_string();
        let (fresh, more) = (json!({ "agent": "Claude Code", "task": "làm Y" }), json!({ "agent": "claude", "task": "làm thêm Y", "resume": true }));
        for (first, args, result, stays) in [
            (ended(true, false), &more, ended(true, false), true),
            (ended(true, false), &fresh, refused.clone(), true),
            (ended(true, false), &fresh, ended(true, false), false),
            // It was to go on, but there was nothing yet.
            (refused, &more, ended(true, true), false),
        ] {
            let key = chat_of(&state);
            called(&state, &key, "coding_agent", &json!({ "agent": "codex", "task": "làm X" }), Some(&ended(true, false)), 110);
            called(&state, &key, "coding_agent", &json!({ "agent": "claude", "task": "làm X" }), Some(&first), 120);
            said(&state, &key, "bảo Claude làm thêm Y", 200);
            called(&state, &key, "coding_agent", args, Some(&result), 210);
            set(&state, &key, json!({ "cli_session_claude": "c-1", "cli_session_codex": "t-1" }));
            let copy = local_session_key(&fork(&state, &key, Some(200)).await.unwrap());
            assert_eq!(truncate_from(&state, &key, 200, "bảo Claude làm thêm Y").await, Truncated::Done);
            for m in [metadata(&state, &key), metadata(&state, &copy)] {
                assert_eq!(m.get("cli_session_claude").is_some(), stays, "{args}: {result}");
                assert_eq!(m["cli_session_codex"], "t-1");
            }
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// The disk is full in the middle of a copy: no half a chat stays.
    #[tokio::test]
    async fn a_copy_is_whole_or_not_there() {
        let (state, chat, root) = state_with_chat();
        let key = local_session_key(&chat);
        talk(&state, &key);
        let sql = |s: &str| state.db.lock().unwrap().conn.execute_batch(s).unwrap();
        for table in ["rs_messages", "rs_thread_events"] {
            sql(&format!("CREATE TRIGGER no BEFORE INSERT ON {table} WHEN (SELECT COUNT(*) FROM {table} WHERE session_key = NEW.session_key) = 3 BEGIN SELECT RAISE(ABORT, 'database or disk is full'); END"));
            assert_eq!(fork(&state, &key, None).await, None, "{table}");
            assert_eq!(state.db.lock().unwrap().list_keys().unwrap(), [key.clone()], "{table}");
            sql("DROP TRIGGER no");
        }
        assert_eq!(fork(&state, "websocket:none", None).await, None);
        // Only what came before, and nothing of what came after.
        let copy = local_session_key(&fork(&state, &key, Some(30)).await.unwrap());
        let texts: Vec<String> = messages(&state, &copy).await.into_iter().map(|m| m.content).collect();
        assert_eq!(texts, ["câu 1", "đáp 1", "câu 2", "đáp 2"]);
        let events = thread_events(&state, &copy, 50).await;
        assert!(events.len() == 2 && events[1]["text"] == "câu 2" && events[1]["chat_id"] == chat_id_from_key(&copy), "{events:?}");
        assert_eq!((messages(&state, &key).await.len(), thread_events(&state, &key, 50).await.len()), (20, 10));
        let _ = std::fs::remove_dir_all(root);
    }
}
