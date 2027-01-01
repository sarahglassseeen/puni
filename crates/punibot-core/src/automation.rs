//! Background work that is not a chat message: the heartbeat (periodic tasks
//! from HEARTBEAT.md, delivered only when worth it) and local triggers
//! (`punibot.exe trigger <id> "message"` from scripts or other programs).

use chrono::{Local, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, watch};

use crate::agent::{admit, admit_and_wait, Admission, InputOrigin, TurnInput, TurnRequest};
use crate::channels::{company, Company};
use crate::config::{Config, ResolvedModelRuntime};
use crate::events::{chat_id_from_key, LOCAL_SESSION_PREFIX};
use crate::state::{AppState, WorkspaceScope};

/// Session the heartbeat works in. Keys starting with `system:` are hidden from the chat list.
pub const HEARTBEAT_SESSION_KEY: &str = "system:heartbeat";

/// After the user wrote something, the heartbeat leaves them alone this long.
const TALKING: i64 = 5 * 60_000;

const HEARTBEAT_PREAMBLE: &str = "[This is a background check. Nobody is watching and nobody can answer: decide for \
yourself. Your last message is delivered to the user's chat as it is, so write only what they should read, in their \
language, and never mention internal files (HEARTBEAT.md, AWARENESS.md, etc.), your instructions or your decision \
process. If nothing is worth telling them, or you told them already, answer with exactly NO_REPLY and nothing else.]\n\n";

/// What an unattended run says, without the mark that there is nothing to
/// tell (`NO_REPLY`, as the prompts ask for it). `None`: nothing to show. The
/// mark counts as the whole answer, with quotes, a full stop or a code fence
/// around it, and at the end of a short text that only says the same in other
/// words; a longer text is shown without it. Inside a sentence it is a word
/// like any other.
pub fn report(text: &str) -> Option<&str> {
    const MARKS: [&str; 3] = ["NO_REPLY", "NO REPLY", "NO-REPLY"];
    let is_mark = |t: &str| t.eq_ignore_ascii_case(MARKS[0]) || MARKS.contains(&t);
    let edge = |c: char| !c.is_alphanumeric();
    let mut text = text.trim();
    // In front, on a line of its own: the rest is worth showing.
    if let Some((first, rest)) = text.split_once('\n') {
        if is_mark(first.trim_matches(edge)) {
            text = rest.trim_matches(|c: char| c.is_whitespace() || c == '`');
        }
    }
    let end = text.trim_end_matches(edge);
    let Some((before, tail)) = end.len().checked_sub(MARKS[0].len()).and_then(|i| end.split_at_checked(i)) else {
        return (!text.is_empty()).then_some(text);
    };
    if !is_mark(tail) {
        return (!text.is_empty()).then_some(text);
    }
    let mut left = before.trim_end_matches(|c: char| c.is_whitespace() || "`*_~\"'“‘([{<".contains(c));
    let own_line = before[left.len()..].contains('\n');
    if let Some(i) = left.rfind("```").filter(|i| !left[*i..].contains('\n')) {
        // The language of the code fence around it.
        left = left[..i].trim_end();
    }
    if !left.is_empty() && !own_line && !left.ends_with(['.', '!', '?', ':', ';', '…', ')', '-', '–', '—']) {
        return Some(text);
    }
    (left.chars().count() > 300).then_some(left)
}

/// The user is talking with PUNI: something runs, or they wrote a moment ago.
async fn in_conversation(state: &AppState) -> bool {
    Utc::now().timestamp_millis() - state.last_user_ms.load(Ordering::Relaxed) < TALKING || !state.active_turns.read().await.is_empty()
}

/// True when HEARTBEAT.md has content under an "Active Tasks" heading
/// (headings, blank lines and HTML comments do not count).
pub fn heartbeat_has_active_tasks(content: &str) -> bool {
    let mut in_comment = false;
    let mut in_active = false;
    for line in content.lines() {
        let s = line.trim();
        if in_comment {
            if s.contains("-->") {
                in_comment = false;
            }
            continue;
        }
        if s.is_empty() || s.starts_with('#') {
            if s.starts_with("##") && !s.starts_with("###") {
                in_active = s.trim_start_matches('#').trim().to_lowercase().starts_with("active tasks");
            }
            continue;
        }
        if let Some(rest) = s.strip_prefix("<!--") {
            if !rest.contains("-->") {
                in_comment = true;
            }
            continue;
        }
        if in_active {
            return true;
        }
    }
    false
}

fn evaluate_tool() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "evaluate_notification",
            "description": "Decide whether the user should be notified about this background task result.",
            "parameters": {
                "type": "object",
                "properties": {
                    "should_notify": { "type": "boolean", "description": "true = actionable or important for the user; false = routine or empty, safe to suppress" },
                    "reason": { "type": "string", "description": "One-sentence reason for the decision" }
                },
                "required": ["should_notify"]
            }
        }
    })
}

/// The answer of the gate, also as a weaker model writes it: the arguments of
/// the call, the same as text, or a plain yes or no in front. `None`: neither.
fn wants_to_tell(said: &str) -> Option<bool> {
    use crate::tools::repair::{mend_args, parse_loosely, Parsed};
    if let Parsed::Good(mut v) | Parsed::Mended(mut v) = parse_loosely(said) {
        mend_args(&[evaluate_tool()], "evaluate_notification", &mut v);
        if let Some(yes) = v.get("should_notify").and_then(Value::as_bool) {
            return Some(yes);
        }
    }
    let first = said.split(|c: char| !c.is_alphanumeric()).find(|w| !w.is_empty())?.to_lowercase();
    match first.as_str() {
        "yes" | "true" | "có" => Some(true),
        "no" | "false" | "không" => Some(false),
        _ => None,
    }
}

/// The notification gate: asks the model (the first of `chain` that answers)
/// whether a background result is worth showing. `None`: no answer came, or
/// none that can be read, which says nothing about the result.
pub async fn evaluate_notification(state: &AppState, chain: &[ResolvedModelRuntime], workspace: &Path, task: &str, response: &str) -> Option<bool> {
    let system = crate::templates::workspace_override(workspace, "evaluator.md")
        .unwrap_or_else(|| crate::templates::render("agent/evaluator.md", json!({ "part": "system" })));
    let user = crate::templates::render("agent/evaluator.md", json!({ "part": "user", "task_context": task, "response": response }));
    // One short call: there is nothing in it to think about at length.
    let quiet = |rt: &ResolvedModelRuntime| ResolvedModelRuntime { temperature: 0.0, ..crate::config::background_runtime(rt, 1_000) };
    let chain: Vec<ResolvedModelRuntime> = chain.iter().map(quiet).collect();
    let (_open, cancel) = watch::channel(false);
    let (resp, _) = crate::runner::ask_counted_as(state, "heartbeat", &chain, &system, &[json!({ "role": "user", "content": user })], &[evaluate_tool()], cancel).await.ok()?;
    wants_to_tell(resp.tool_calls.iter().find(|tc| tc.name == "evaluate_notification").map_or(&resp.content, |tc| &tc.arguments))
}

/// Adds an assistant message to a chat outside any turn (heartbeat reports, automations that failed).
pub async fn post_assistant_message(state: &Arc<AppState>, session_key: &str, text: &str, origin: &str) {
    post(state, session_key, text, origin, Utc::now().timestamp_millis()).await;
}

/// `active_ms`: the time from which the chat counts as active for it, 0 when
/// what is posted has nothing to do with the chat it comes into.
async fn post(state: &Arc<AppState>, session_key: &str, text: &str, origin: &str, active_ms: i64) {
    // In the chat of a channel it was said only when it has gone out.
    if let (false, Some((channel, id))) = (session_key.starts_with(LOCAL_SESSION_PREFIX), session_key.split_once(':')) {
        match crate::channels::send_outbound(state, channel, id, text, &[], &[]).await {
            Ok(_) => crate::channels::keep_said(state, session_key, text).await,
            Err(why) => {
                if crate::channels::SendError::fatal(why.as_str()).may_be_there() {
                    crate::channels::keep_said(state, session_key, text).await;
                }
                crate::channels::not_delivered(state, session_key, text, &why).await
            }
        }
        return;
    }
    let now = Utc::now().timestamp_millis();
    let _ = state.db.lock().unwrap().append_message(
        session_key,
        &crate::db::StoredMessage {
            role: "assistant".into(),
            content: text.to_string(),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            media: None,
            created_at_ms: now,
            unseen: None,
        },
    );
    if session_key.starts_with(LOCAL_SESSION_PREFIX) {
        let chat_id = chat_id_from_key(session_key).to_string();
        let turn_id = format!("{origin}-{}", uuid::Uuid::new_v4().simple());
        let ev = json!({ "event": "message", "role": "assistant", "text": text, "origin": origin,
                         "chat_id": chat_id, "turn_id": turn_id, "turn_seq": 1, "created_at_ms": now });
        {
            let db = state.db.lock().unwrap();
            let _ = db.append_thread_event(session_key, Some(&turn_id), 1, &ev, now);
            let preview: String = text.chars().take(120).collect();
            let _ = db.set_title_and_preview(session_key, None, Some(&preview), active_ms);
        }
        state.send_to_chat(&chat_id, &ev).await;
        state.broadcast_all(&json!({ "event": "notification", "session_key": session_key, "text": text })).await;
        state.broadcast_all(&json!({ "event": "sessions_changed" })).await;
    }
}

/// Tells the owner something in a chat of the app, the one he was in last: there
/// it stays. A notification alone is seen by nobody while PUNI's window is in front.
/// He was not in that chat for it: else heartbeat reports, which go where he was
/// last, would leave the chat on his phone for this one.
pub(crate) async fn tell_owner(state: &Arc<AppState>, text: &str, origin: &str) {
    let key = match latest_local_chat(state) {
        Some(key) => key,
        // He writes from chat channels only: then it gets a chat of its own.
        None => {
            let key = format!("{LOCAL_SESSION_PREFIX}puni-news");
            let scope = WorkspaceScope::of_home(&*state.config.read().await);
            let db = state.db.lock().unwrap();
            let _ = db.ensure_session(&key, Some(&scope), None);
            let _ = db.rename_session(&key, &say!("News from PUNI", "Tin từ PUNI"));
            // (He may have put away the one of the last time.)
            let _ = db.set_archived(&[key.clone()], false);
            key
        }
    };
    let _chat = crate::cron_run::alone_in(&key).await;
    post(state, &key, text, origin, 0).await;
}

/// The chat heartbeat reports go to: the most recently active one that is surely
/// the owner's and not archived. Never a group, nor the chat of somebody else he
/// has let in: a report is about his mails and his money.
fn heartbeat_target(state: &AppState, cfg: &Config) -> Option<String> {
    let rows = state.db.lock().unwrap().list_sessions(Some(false)).ok()?;
    let enabled: Vec<String> = cfg
        .channels
        .iter()
        .filter(|(_, v)| v.get("enabled").and_then(Value::as_bool).unwrap_or(false))
        .map(|(k, _)| k.clone())
        .collect();
    let mut rows = rows;
    rows.sort_by_key(|r| std::cmp::Reverse(r.conversation_activity_ms.unwrap_or(0)));
    rows.into_iter().map(|r| r.key).find(|k| {
        let Some((ch, _)) = k.split_once(':') else { return false };
        k.starts_with(LOCAL_SESSION_PREFIX) && !k.contains(":cron-") || enabled.iter().any(|e| e == ch) && company(state, cfg, k) == Company::Owner
    })
}

/// Runs the heartbeat once. Returns what happened, for logs and `/status`.
pub async fn heartbeat_tick(state: &Arc<AppState>) -> String {
    let cfg = state.config.read().await.clone();
    let ws = PathBuf::from(&cfg.agents.defaults.workspace);
    let Ok(content) = fs::read_to_string(ws.join("HEARTBEAT.md")) else { return say!("there is no HEARTBEAT.md", "chưa có HEARTBEAT.md") };
    if !heartbeat_has_active_tasks(&content) {
        return say!("no active tasks", "không có việc nào cần làm");
    }
    let Some(target) = heartbeat_target(state, &cfg) else { return say!("there is no chat to report to", "chưa có chat nào để báo vào") };
    let scope = WorkspaceScope::of_home(&cfg);
    let mark = {
        let db = state.db.lock().unwrap();
        let _ = db.ensure_session(HEARTBEAT_SESSION_KEY, Some(&scope), None);
        let _ = db.update_metadata(HEARTBEAT_SESSION_KEY, |m| {
            m.insert("last_run_ms".into(), json!(Utc::now().timestamp_millis()));
        });
        db.mark(HEARTBEAT_SESSION_KEY)
    };
    let prompt = format!(
        "{HEARTBEAT_PREAMBLE}You are executing periodic heartbeat tasks. Read the active tasks below, perform each one, and report what you did:\n\n{content}"
    );
    let req = TurnRequest {
        chat_id: HEARTBEAT_SESSION_KEY.to_string(),
        session_key: HEARTBEAT_SESSION_KEY.to_string(),
        turn_id: uuid::Uuid::new_v4().simple().to_string(),
        input: Some(TurnInput::background(InputOrigin::Heartbeat, "Heartbeat".into(), prompt.clone())),
        scope,
        temporary: false,
        model_preset: None,
        record_events: false,
        goal_start_requested: false,
    };
    let Some(result) = admit_and_wait(state, req).await else { return say!("already running", "đang chạy rồi") };
    if result.outcome != "completed" {
        // (A run that was stopped says nothing about the model.)
        let Some(why) = result.failure else { return say!("stopped", "đã dừng") };
        note_failure(state, Some(&why)).await;
        return why;
    }
    note_failure(state, None).await;
    let nothing = || say!("nothing worth telling", "không có gì đáng báo");
    let Some(text) = report(&result.text) else {
        // The next run need not read that there was nothing this time.
        let _ = state.db.lock().unwrap().rewind(HEARTBEAT_SESSION_KEY, &mark, false, |t| report(t).is_none());
        crate::tools::file_state::forget(HEARTBEAT_SESSION_KEY);
        return nothing();
    };
    // The run itself found it worth telling: only a clear no holds it back.
    if evaluate_notification(state, &crate::runner::model_chain(&cfg, None), &ws, &prompt, text).await == Some(false) {
        // The next run must not take it for told. What was done stays.
        let _ = state.db.lock().unwrap().rewind(HEARTBEAT_SESSION_KEY, &mark, true, |t| t.trim() == result.text.trim());
        crate::tools::file_state::forget(HEARTBEAT_SESSION_KEY);
        return nothing();
    }
    // A report written in PUNI's own session follows the app's rules; into a
    // chat channel it goes as the channels' rules want it, or into a chat of
    // the app when they do not let it pass.
    let passes = if crate::rules::in_app(&target) { Some(text.to_string()) } else { for_channel(&cfg, &ws, text) };
    match passes {
        Some(text) => {
            let _chat = crate::cron_run::alone_in(&target).await;
            post_assistant_message(state, &target, &text, "heartbeat").await;
        }
        None => tell_owner(state, text, "heartbeat").await,
    }
    say!("reported", "đã báo vào chat")
}

/// Notes whether the model could not be asked in the last run (`why`). The user
/// hears of the first such run, and of no other until one has worked again: a
/// night without the network is one piece of news, not one every half hour. So
/// that one has to be where he finds it.
async fn note_failure(state: &Arc<AppState>, why: Option<&str>) {
    const FAILING: &str = "failing";
    let failing = {
        let db = state.db.lock().unwrap();
        let failing = db.get_metadata(HEARTBEAT_SESSION_KEY)[FAILING] == true;
        if failing != why.is_some() {
            let _ = db.update_metadata(HEARTBEAT_SESSION_KEY, |m| {
                m.insert(FAILING.into(), json!(why.is_some()));
            });
        }
        failing
    };
    if let Some(why) = why.filter(|_| !failing) {
        let text = say!(
            "The heartbeat could not run: {why}\n\nPUNI goes on trying, and says no more about it until it has worked again.",
            "Heartbeat chưa chạy được: {why}\n\nPUNI vẫn thử lại theo lịch, và không báo thêm cho tới khi chạy được."
        );
        tell_owner(state, &text, "heartbeat").await;
    }
}

/// `text` as it may go into a chat channel under the owner's rules there: put
/// right by code; `None` when something in it still breaks one, or when the
/// rules cannot be read.
fn for_channel(cfg: &Config, workspace: &std::path::Path, text: &str) -> Option<String> {
    use crate::rules::{broken, mend, Spot};
    let Some(g) = crate::rules::Settings::load(cfg).guard_for(false, Some(workspace)) else { return Some(text.to_string()) };
    if g.broken.is_some() {
        return None;
    }
    let mended = mend(text, &g.rules, "", Spot::Answer);
    broken(&mended, &g.rules, "", Spot::Answer).is_empty().then_some(mended)
}

/// The most recently active chat of the app.
fn latest_local_chat(state: &AppState) -> Option<String> {
    let mut rows = state.db.lock().unwrap().list_sessions(Some(false)).ok()?;
    rows.sort_by_key(|r| std::cmp::Reverse(r.conversation_activity_ms.unwrap_or(0)));
    rows.into_iter().map(|r| r.key).find(|k| k.starts_with(LOCAL_SESSION_PREFIX) && !k.contains(":cron-"))
}

/// Whether the heartbeat may run now: its interval has passed since the last
/// run, also when PUNI was started again meanwhile, and the user is not in the
/// middle of a conversation.
async fn heartbeat_due(state: &AppState, every: Duration, started_ms: i64) -> bool {
    let last = state.db.lock().unwrap().get_metadata(HEARTBEAT_SESSION_KEY).get("last_run_ms").and_then(Value::as_i64).unwrap_or(started_ms);
    let now = Utc::now().timestamp_millis();
    // (A last run in the future: the clock was set back.)
    (now - last >= every.as_millis() as i64 || last > now) && !in_conversation(state).await
}

pub fn spawn_heartbeat(state: Arc<AppState>) {
    tokio::spawn(async move {
        let started = Utc::now().timestamp_millis();
        loop {
            tokio::time::sleep(Duration::from_secs(30)).await;
            let hb = state.config.read().await.gateway.heartbeat.clone();
            if hb.enabled && heartbeat_due(&state, Duration::from_secs(hb.interval_s.max(60) as u64), started).await {
                let _ = heartbeat_tick(&state).await;
            }
        }
    });
}

// ---------------------------------------------------------------- triggers

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalTrigger {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub session_key: String,
    pub created_at_ms: i64,
    #[serde(default)]
    pub last_run_at_ms: Option<i64>,
    #[serde(default)]
    pub last_status: Option<String>,
    #[serde(default)]
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Delivery {
    trigger_id: String,
    content: String,
    created_at_ms: i64,
}

fn triggers_dir(workspace: &Path) -> PathBuf {
    workspace.join("triggers")
}

fn triggers_file(workspace: &Path) -> PathBuf {
    triggers_dir(workspace).join("triggers.json")
}

fn queue_dir(workspace: &Path) -> PathBuf {
    triggers_dir(workspace).join("queue")
}

/// One change of the list at a time.
static TRIGGERS: Mutex<()> = Mutex::new(());

/// Reads the list. `Err`: it is there, but cannot be read. That is not "there
/// are no triggers": whoever went on with that would save it.
fn read_triggers(workspace: &Path) -> io::Result<Vec<LocalTrigger>> {
    let path = triggers_file(workspace);
    let mut tries = 0;
    let text = loop {
        match fs::read_to_string(&path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            // An antivirus or a backup holds the file for a moment.
            Err(e) if e.kind() != ErrorKind::InvalidData && tries < 3 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(20));
            }
            read => break read?,
        }
    };
    serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|e| io::Error::new(ErrorKind::InvalidData, e))
}

/// The triggers, to show them.
pub fn list_triggers(workspace: &Path) -> Vec<LocalTrigger> {
    read_triggers(workspace).unwrap_or_default()
}

/// Reads, changes and saves the list as one step: messages that come together
/// would else write over each other's change. When `f` gives `None` there is
/// nothing to save. A damaged list is left alone, or put aside to begin `anew`.
fn change_triggers<R>(workspace: &Path, anew: bool, f: impl FnOnce(&mut Vec<LocalTrigger>) -> Option<R>) -> Result<Option<R>, String> {
    let _one = TRIGGERS.lock().unwrap_or_else(|e| e.into_inner());
    let path = triggers_file(workspace);
    let failed = |e: io::Error| say!("the list of triggers cannot be read or saved ({}): {e}", "không đọc hoặc không lưu được danh sách trigger ({}): {e}", path.display());
    let mut list = match read_triggers(workspace) {
        Err(e) if anew && e.kind() == ErrorKind::InvalidData => {
            let aside = path.with_file_name(format!("triggers.broken-{}.json", Local::now().format("%Y%m%d-%H%M%S")));
            fs::rename(&path, aside).map_err(failed)?;
            Vec::new()
        }
        read => read.map_err(failed)?,
    };
    let Some(r) = f(&mut list) else { return Ok(None) };
    let body = serde_json::to_vec_pretty(&list).map_err(|e| e.to_string())?;
    crate::remote::tls::atomic_write(&path, &body).map_err(failed)?;
    Ok(Some(r))
}

/// `Err`: it could not be saved, and the text says why.
pub fn create_trigger(workspace: &Path, name: &str, session_key: &str) -> Result<LocalTrigger, String> {
    let t = LocalTrigger {
        id: format!("t{}", &uuid::Uuid::new_v4().simple().to_string()[..7]),
        name: name.trim().chars().take(80).collect(),
        enabled: true,
        session_key: session_key.to_string(),
        created_at_ms: Utc::now().timestamp_millis(),
        last_run_at_ms: None,
        last_status: None,
        last_error: None,
    };
    change_triggers(workspace, true, |list| {
        list.push(t.clone());
        Some(())
    })?;
    Ok(t)
}

/// Returns false when it does not exist, or could not be deleted.
pub fn delete_trigger(workspace: &Path, id: &str) -> bool {
    let done = change_triggers(workspace, false, |list| {
        let i = list.iter().position(|t| t.id == id)?;
        Some(list.remove(i))
    });
    matches!(done, Ok(Some(_)))
}

/// Turns a trigger on or off. Returns false when it does not exist, or the
/// change could not be saved.
pub fn set_trigger_enabled(workspace: &Path, id: &str, enabled: bool) -> bool {
    let done = change_triggers(workspace, false, |list| {
        list.iter_mut().find(|t| t.id == id)?.enabled = enabled;
        Some(())
    });
    matches!(done, Ok(Some(())))
}

/// Path of the heartbeat task file. It is created from the bundled template
/// when missing, so it can be opened in an editor.
pub fn heartbeat_file(workspace: &Path) -> PathBuf {
    let path = workspace.join("HEARTBEAT.md");
    if !path.exists() {
        let _ = fs::create_dir_all(workspace);
        let _ = fs::write(&path, crate::templates::builtin_source("HEARTBEAT.md").unwrap_or_default());
    }
    path
}

/// Queues a message for a trigger. Called by `punibot.exe trigger <id> <message>`,
/// possibly while another process is the running app.
pub fn enqueue_trigger(workspace: &Path, id: &str, content: &str) -> Result<(), String> {
    let list = read_triggers(workspace).map_err(|e| format!("The list of triggers cannot be read ({}): {e}", triggers_file(workspace).display()))?;
    let t = list.iter().find(|t| t.id == id).ok_or_else(|| format!("Unknown trigger '{id}'."))?;
    if !t.enabled {
        return Err(format!("Trigger '{id}' is disabled."));
    }
    if content.trim().is_empty() {
        return Err("The trigger message is empty.".into());
    }
    let dir = queue_dir(workspace);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let d = Delivery { trigger_id: id.to_string(), content: content.to_string(), created_at_ms: Utc::now().timestamp_millis() };
    let name = format!("{}-{}.json", d.created_at_ms, &uuid::Uuid::new_v4().simple().to_string()[..6]);
    let tmp = dir.join(format!("{name}.tmp"));
    fs::write(&tmp, serde_json::to_string(&d).unwrap_or_default()).map_err(|e| e.to_string())?;
    fs::rename(&tmp, dir.join(name)).map_err(|e| e.to_string())
}

/// Notes how the last message of a trigger fared.
fn note_run(workspace: &Path, d: &Delivery, status: &str, error: Option<String>) {
    let _ = change_triggers(workspace, false, |list| {
        let t = list.iter_mut().find(|t| t.id == d.trigger_id)?;
        (t.last_run_at_ms, t.last_status, t.last_error) = (Some(d.created_at_ms), Some(status.into()), error);
        Some(())
    });
}

/// Gives a message to the chat of its trigger: to the turn that runs there, or
/// to a new one. When this returns, the chat has it.
async fn hand_over(state: &Arc<AppState>, workspace: &Path, t: &LocalTrigger, d: Delivery) {
    let shown = format!("⚡ Trigger: {}\n\n{}", t.name, d.content);
    let model = format!("[Local trigger '{}' fired. This message came from a script or program on this computer, not typed by the user.]\n\n{}", t.name, d.content);
    let (ended, mut end) = mpsc::unbounded_channel();
    let input = TurnInput { ended: Some(ended), ..TurnInput::background(InputOrigin::Trigger, shown, model) };
    // (As `agent::deliver_background` does it, which returns only when the turn is over.)
    let chat_id = chat_id_from_key(&t.session_key);
    let scope = state.resolve_session_scope(&t.session_key, chat_id).await;
    let temporary = state.temporary_chats.read().await.contains_key(chat_id);
    let mut req = TurnRequest::local(chat_id, &t.session_key, input, scope, temporary);
    if !t.session_key.starts_with(LOCAL_SESSION_PREFIX) {
        // The relay sends the turn's output to the stored target.
        crate::channels::relay::ensure_relay_for_session(state, &t.session_key).await;
        (req.chat_id, req.temporary, req.record_events) = (t.session_key.clone(), false, false);
    }
    match admit(state, req).await {
        Admission::Queued => note_run(workspace, &d, "queued", None),
        Admission::Started(_) => {
            let workspace = workspace.to_path_buf();
            tokio::spawn(async move {
                match end.recv().await {
                    Some(r) if r.outcome == "completed" => note_run(&workspace, &d, "ok", None),
                    r => note_run(&workspace, &d, "error", r.and_then(|r| r.failure)),
                }
            });
        }
    }
}

/// Hands over what waits in the queue, the oldest first. The file of a message
/// goes only when its chat has it; `handed` are those that could not be deleted then.
async fn empty_queue(state: &Arc<AppState>, workspace: &Path, handed: &mut HashSet<PathBuf>) {
    let Ok(rd) = fs::read_dir(queue_dir(workspace)) else { return };
    let mut files: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json") && !handed.contains(p)).collect();
    handed.retain(|f| fs::remove_file(f).is_err() && f.exists());
    if files.is_empty() {
        return;
    }
    files.sort();
    // They wait as long as nobody can say whose they are.
    let Ok(triggers) = read_triggers(workspace) else { return };
    for f in files {
        let Ok(bytes) = fs::read(&f) else { continue };
        if let Ok(d) = serde_json::from_slice::<Delivery>(&bytes) {
            // (Deleted or switched off since: nobody wants it any more.)
            if let Some(t) = triggers.iter().find(|t| t.id == d.trigger_id && t.enabled) {
                hand_over(state, workspace, t, d).await;
            }
        }
        if fs::remove_file(&f).is_err() {
            handed.insert(f);
        }
    }
}

/// Picks up queued trigger messages every few seconds.
pub fn spawn_trigger_queue(state: Arc<AppState>) {
    tokio::spawn(async move {
        let mut handed = HashSet::new();
        loop {
            tokio::time::sleep(Duration::from_secs(3)).await;
            let ws = PathBuf::from(&state.config.read().await.agents.defaults.workspace);
            empty_queue(&state, &ws, &mut handed).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_tasks_detection() {
        let empty = "# Heartbeat\n\n## Active Tasks\n\n<!-- add tasks here\n- example -->\n\n## Notes\n- not a task\n";
        assert!(!heartbeat_has_active_tasks(empty));
        let one = "## Active Tasks\n- check the build\n";
        assert!(heartbeat_has_active_tasks(one));
        let bundled = crate::templates::builtin_source("HEARTBEAT.md").unwrap_or_default();
        assert!(!heartbeat_has_active_tasks(&bundled), "the default HEARTBEAT.md must not wake the agent");
    }

    #[test]
    fn the_gate_is_understood_however_it_answers() {
        for (said, meant) in [
            (r#"{"should_notify": false, "reason": "routine"}"#, Some(false)),
            (r#"{"should_notify": "false"}"#, Some(false)),
            (r#"{"shouldNotify": "True"}"#, Some(true)),
            ("{'should_notify': False, 'reason': 'nothing new',}", Some(false)),
            ("```json\n{\"should_notify\": true}\n```", Some(true)),
            ("No, nothing new here.", Some(false)),
            ("**Không** cần báo.", Some(false)),
            ("Yes: the bill is due.", Some(true)),
            // Broken off, empty, or something else: no answer.
            (r#"{"should_notify": fal"#, None),
            ("{}", None),
            ("", None),
            ("Nothing in it is new.", None),
        ] {
            assert_eq!(wants_to_tell(said), meant, "{said}");
        }
    }

    #[test]
    fn nothing_to_tell_is_recognized() {
        let long = "Giá vàng hôm nay tăng nhẹ so với hôm qua. ".repeat(10);
        for silent in [
            "NO_REPLY", " no_reply.\n", "`NO_REPLY`", "**NO_REPLY**", "```\nNO_REPLY\n```", "```text\nNO_REPLY\n```", "\"NO_REPLY\"", "[NO REPLY]",
            "Không có gì mới. NO_REPLY", "Nothing changed since yesterday\n\nNO_REPLY", "Vẫn như cũ → xong (không đổi) NO_REPLY.", "", "  ",
        ] {
            assert_eq!(report(silent), None, "{silent:?}");
        }
        // Shown as it is: the mark inside a sentence, ordinary words, cut letters.
        for shown in ["No reply.", "Máy chủ trả về chữ NO_REPLY", "NO_REPLY_TO là tên một biến", "ệ", "Đã gửi xong báo cáo", "Không ai trả lời"] {
            assert_eq!(report(shown), Some(shown));
        }
        // A real text loses the mark, not itself.
        assert_eq!(report(&format!("{long}\n\nNO_REPLY")), Some(long.trim()));
        assert_eq!(report("NO_REPLY\n\nThật ra có thư mới từ ngân hàng."), Some("Thật ra có thư mới từ ngân hàng."));
    }

    #[tokio::test]
    async fn the_heartbeat_keeps_its_interval_and_does_not_interrupt() {
        let root = std::env::temp_dir().join(format!("pb-hb-{}", uuid::Uuid::new_v4().simple()));
        let db = crate::db::DbStore::open(&root.join("s.sqlite3")).unwrap();
        let state = AppState::new(Config::default(), db);
        let (now, hour) = (Utc::now().timestamp_millis(), Duration::from_secs(3600));
        // Never run: one interval after the start.
        assert!(!heartbeat_due(&state, hour, now).await);
        assert!(heartbeat_due(&state, hour, now - 3_700_000).await);
        // It ran ten minutes ago, then PUNI was started again.
        let ran = |at: i64| {
            let db = state.db.lock().unwrap();
            db.ensure_session(HEARTBEAT_SESSION_KEY, None, None).unwrap();
            db.update_metadata(HEARTBEAT_SESSION_KEY, |m| {
                m.insert("last_run_ms".into(), json!(at));
            })
            .unwrap();
        };
        ran(now - 600_000);
        assert!(!heartbeat_due(&state, hour, now - 3_700_000).await);
        ran(now - 3_700_000);
        assert!(heartbeat_due(&state, hour, now).await);
        // The user wrote two minutes ago.
        state.last_user_ms.store(now - 120_000, Ordering::Relaxed);
        assert!(!heartbeat_due(&state, hour, now).await);
        state.last_user_ms.store(now - 400_000, Ordering::Relaxed);
        assert!(heartbeat_due(&state, hour, now).await);
        drop(state);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn trigger_queue_roundtrip() {
        let dir = std::env::temp_dir().join(format!("pb-trig-{}", uuid::Uuid::new_v4().simple()));
        let t = create_trigger(&dir, "build done", "websocket:abc").unwrap();
        assert!(enqueue_trigger(&dir, &t.id, "hello").is_ok());
        assert!(enqueue_trigger(&dir, "nope", "x").is_err());
        assert_eq!(fs::read_dir(queue_dir(&dir)).unwrap().count(), 1);
        let _ = fs::remove_dir_all(dir);
    }

    /// A chat that works on something, and a workspace beside it.
    async fn busy_chat() -> (Arc<AppState>, PathBuf, watch::Receiver<bool>) {
        let root = std::env::temp_dir().join(format!("pb-trig-{}", uuid::Uuid::new_v4().simple()));
        let state = AppState::new(Config::default(), crate::db::DbStore::open(&root.join("s.sqlite3")).unwrap());
        let (cancel, stop) = watch::channel(false);
        state.active_turns.write().await.insert("busy".into(), crate::state::ActiveTurn { turn_id: "t".into(), started_at: 0.0, cancel });
        (state, root, stop)
    }

    fn told(state: &AppState) -> Vec<String> {
        state.pending.lock().unwrap().get("busy").map(|all| all.iter().map(|i| i.text.replace("⚡ Trigger: build\n\n", "")).collect()).unwrap_or_default()
    }

    #[tokio::test]
    async fn messages_that_come_together_all_arrive() {
        let (state, root, _stop) = busy_chat().await;
        let ws = root.join("ws");
        let t = create_trigger(&ws, "build", "websocket:busy").unwrap();
        let off = create_trigger(&ws, "cũ", "websocket:busy").unwrap();
        for (id, text) in [(&t.id, "một"), (&off.id, "không ai cần"), (&t.id, "hai")] {
            enqueue_trigger(&ws, id, text).unwrap();
            // (The names begin with the time.)
            std::thread::sleep(Duration::from_millis(3));
        }
        assert!(set_trigger_enabled(&ws, &off.id, false) && !set_trigger_enabled(&ws, "nope", true));
        let (file, waiting) = (triggers_file(&ws), || fs::read_dir(queue_dir(&ws)).unwrap().count());
        let good = fs::read(&file).unwrap();
        let mut handed = HashSet::new();

        // A list that cannot be read is not an empty one: nothing is dropped, nothing written.
        fs::write(&file, [0u8; 64]).unwrap();
        empty_queue(&state, &ws, &mut handed).await;
        assert_eq!((waiting(), told(&state).len()), (3, 0));
        assert!(enqueue_trigger(&ws, &t.id, "x").unwrap_err().contains("cannot be read"));
        assert!(!set_trigger_enabled(&ws, &t.id, false) && !delete_trigger(&ws, &t.id));
        note_run(&ws, &Delivery { trigger_id: t.id.clone(), content: String::new(), created_at_ms: 1 }, "ok", None);
        assert_eq!(fs::read(&file).unwrap(), [0u8; 64]);

        fs::write(&file, good).unwrap();
        empty_queue(&state, &ws, &mut handed).await;
        assert_eq!((waiting(), told(&state)), (0, vec!["một".to_string(), "hai".to_string()]));
        let list = list_triggers(&ws);
        assert_eq!(list.iter().map(|t| (t.enabled, t.last_status.as_deref())).collect::<Vec<_>>(), [(true, Some("queued")), (false, None)]);
        assert!(delete_trigger(&ws, &off.id) && !delete_trigger(&ws, &off.id));
        drop(state);
        let _ = fs::remove_dir_all(root);
    }

    /// An antivirus holds the file of a message just when it should go.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_message_that_cannot_be_deleted_comes_once() {
        use std::os::windows::fs::OpenOptionsExt;
        let (state, root, _stop) = busy_chat().await;
        let t = create_trigger(&root, "build", "websocket:busy").unwrap();
        enqueue_trigger(&root, &t.id, "một").unwrap();
        let file = fs::read_dir(queue_dir(&root)).unwrap().flatten().next().unwrap().path();
        let held = fs::OpenOptions::new().read(true).share_mode(1).open(&file).unwrap();
        let mut handed = HashSet::new();
        for _ in 0..2 {
            empty_queue(&state, &root, &mut handed).await;
        }
        assert!(file.exists());
        drop(held);
        empty_queue(&state, &root, &mut handed).await;
        assert_eq!((file.exists(), handed.len(), told(&state)), (false, 0, vec!["một".to_string()]));
        drop(state);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn changes_of_the_triggers_do_not_undo_each_other() {
        let ws = std::env::temp_dir().join(format!("pb-trig-{}", uuid::Uuid::new_v4().simple()));
        let first = create_trigger(&ws, "build", "websocket:a").unwrap();
        std::thread::scope(|s| {
            for n in 1..=4 {
                let (ws, first) = (&ws, &first);
                s.spawn(move || {
                    for _ in 0..4 {
                        create_trigger(ws, "thêm", "websocket:a").unwrap();
                        note_run(ws, &Delivery { trigger_id: first.id.clone(), content: String::new(), created_at_ms: n }, "ok", None);
                    }
                });
            }
        });
        let list = list_triggers(&ws);
        assert_eq!((list.len(), list[0].last_status.as_deref()), (17, Some("ok")));
        assert_eq!(fs::read_dir(triggers_dir(&ws)).unwrap().count(), 1, "nothing is left lying about");

        // Damaged: a new one can be made, and what was there is kept beside it.
        fs::write(triggers_file(&ws), "[{\"id\": \"t1").unwrap();
        create_trigger(&ws, "mới", "websocket:a").unwrap();
        assert_eq!(list_triggers(&ws).len(), 1);
        let aside = fs::read_dir(triggers_dir(&ws)).unwrap().flatten().find(|e| e.file_name().to_string_lossy().starts_with("triggers.broken-")).unwrap();
        assert_eq!(fs::read_to_string(aside.path()).unwrap(), "[{\"id\": \"t1");
        // It is there, but cannot be opened: no trigger is promised.
        fs::remove_file(triggers_file(&ws)).unwrap();
        fs::create_dir(triggers_file(&ws)).unwrap();
        assert!(create_trigger(&ws, "mới", "websocket:a").unwrap_err().contains("triggers.json"));
        let _ = fs::remove_dir_all(ws);
    }
}
