//! Background work that is not a chat message: the heartbeat (periodic tasks
//! from HEARTBEAT.md, delivered only when worth it) and local triggers
//! (`punibot.exe trigger <id> "message"` from scripts or other programs).

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

use crate::agent::{admit_and_wait, deliver_background, InputOrigin, TurnInput, TurnRequest};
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
            let _ = db.set_title_and_preview(session_key, None, Some(&preview), now);
        }
        state.send_to_chat(&chat_id, &ev).await;
        state.broadcast_all(&json!({ "event": "notification", "session_key": session_key, "text": text })).await;
        state.broadcast_all(&json!({ "event": "sessions_changed" })).await;
    } else if let Some((channel, id)) = session_key.split_once(':') {
        let cfg = state.config.read().await.clone();
        if crate::channels::send_outbound_message(state, &cfg, channel, id, text).await.is_err() {
            crate::channels::undelivered(state, session_key, text).await;
        }
    }
}

/// The chat heartbeat reports go to: the most recently active chat that is not archived.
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
        k.starts_with(LOCAL_SESSION_PREFIX) && !k.contains(":cron-") || enabled.iter().any(|e| e == ch)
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
        return result.failure.unwrap_or_else(|| say!("stopped", "đã dừng"));
    }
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
    let (target, text) = match crate::rules::in_app(&target) {
        true => (target, text.to_string()),
        false => match for_channel(&cfg, &ws, text) {
            Some(t) => (target, t),
            None => (latest_local_chat(state).unwrap_or_default(), text.to_string()),
        },
    };
    if target.is_empty() {
        return nothing();
    }
    let _chat = crate::cron_run::alone_in(&target).await;
    post_assistant_message(state, &target, &text, "heartbeat").await;
    say!("reported", "đã báo vào chat")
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

pub fn list_triggers(workspace: &Path) -> Vec<LocalTrigger> {
    fs::read_to_string(triggers_file(workspace))
        .ok()
        .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok())
        .unwrap_or_default()
}

fn save_triggers(workspace: &Path, list: &[LocalTrigger]) {
    let _ = fs::create_dir_all(triggers_dir(workspace));
    if let Ok(s) = serde_json::to_string_pretty(list) {
        let _ = fs::write(triggers_file(workspace), s);
    }
}

pub fn create_trigger(workspace: &Path, name: &str, session_key: &str) -> LocalTrigger {
    let mut list = list_triggers(workspace);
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
    list.push(t.clone());
    save_triggers(workspace, &list);
    t
}

pub fn delete_trigger(workspace: &Path, id: &str) -> bool {
    let mut list = list_triggers(workspace);
    let before = list.len();
    list.retain(|t| t.id != id);
    save_triggers(workspace, &list);
    list.len() != before
}

/// Turns a trigger on or off. Returns false when it does not exist.
pub fn set_trigger_enabled(workspace: &Path, id: &str, enabled: bool) -> bool {
    let mut list = list_triggers(workspace);
    let Some(t) = list.iter_mut().find(|t| t.id == id) else { return false };
    t.enabled = enabled;
    save_triggers(workspace, &list);
    true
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
    let list = list_triggers(workspace);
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

async fn run_delivery(state: &Arc<AppState>, workspace: &Path, d: Delivery) {
    let Some(t) = list_triggers(workspace).into_iter().find(|t| t.id == d.trigger_id && t.enabled) else { return };
    let shown = format!("⚡ Trigger: {}\n\n{}", t.name, d.content);
    let model = format!("[Local trigger '{}' fired. This message came from a script or program on this computer, not typed by the user.]\n\n{}", t.name, d.content);
    let result = deliver_background(state, &t.session_key, TurnInput::background(InputOrigin::Trigger, shown, model)).await;
    let (status, error) = match result {
        Some(r) if r.outcome == "completed" => ("ok", None),
        Some(r) => ("error", r.failure),
        None => ("queued", None),
    };
    let mut list = list_triggers(workspace);
    if let Some(x) = list.iter_mut().find(|x| x.id == t.id) {
        x.last_run_at_ms = Some(d.created_at_ms);
        x.last_status = Some(status.into());
        x.last_error = error;
    }
    save_triggers(workspace, &list);
}

/// Picks up queued trigger messages every few seconds.
pub fn spawn_trigger_queue(state: Arc<AppState>) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(3)).await;
            let ws = PathBuf::from(&state.config.read().await.agents.defaults.workspace);
            let Ok(rd) = fs::read_dir(queue_dir(&ws)) else { continue };
            let mut files: Vec<PathBuf> =
                rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json")).collect();
            files.sort();
            for f in files {
                let parsed = fs::read_to_string(&f).ok().and_then(|s| serde_json::from_str::<Delivery>(&s).ok());
                let _ = fs::remove_file(&f);
                if let Some(d) = parsed {
                    let st = state.clone();
                    let ws2 = ws.clone();
                    tokio::spawn(async move { run_delivery(&st, &ws2, d).await });
                }
            }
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
        let t = create_trigger(&dir, "build done", "websocket:abc");
        assert!(enqueue_trigger(&dir, &t.id, "hello").is_ok());
        assert!(enqueue_trigger(&dir, "nope", "x").is_err());
        assert_eq!(fs::read_dir(queue_dir(&dir)).unwrap().count(), 1);
        let _ = fs::remove_dir_all(dir);
    }
}
