//! Plan mode: a switch of a chat. While it is on the agent looks, asks and
//! plans, and changes nothing. That is enforced, not only asked for:
//! [`refuses`] turns down every call that could change something, so a model
//! that forgets the rule cannot break it. [`turn_note`] tells the model about
//! it, and tells it once more when the mode was left: models do not notice that
//! a reminder is gone and go on holding back.
//!
//! The way out is `present_plan` ([`present`]): it shows the plan in the chat,
//! keeps it as a file in `<agent workspace>/plans/` and waits. The user starts
//! the work, starts it but wants to be asked before each change, or sends
//! remarks. A plan nobody decided on (an hour passed, the turn was stopped, the
//! app was closed) stays open and can be decided later ([`decide_later`]).
//!
//! The switch lives in the session's metadata, so it is still on after a
//! restart. Only local chats have it.

use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tokio::sync::watch;

use crate::ask_user::{new_id, record, End, Waiting, PATIENCE};
use crate::coding::command_risk::Risk;
use crate::events::{chat_id_of, local_session_key, BusEvent};
use crate::state::{AppState, WorkspaceScope};

// ----------------------------------------------------------------- the switch

const MODE: &str = "plan_mode";
/// The chat's own approval mode, over `tools.coding.approval`.
const APPROVAL: &str = "approval_override";
/// There while that mode is the `ask` of an accepted plan: what the user had
/// chosen for the chat before it, null when nothing. Without it the mode is his
/// own choice, and no plan takes it back.
const BEFORE: &str = "approval_before_plan";
/// The model was told about plan mode, so it has to hear when it ends.
const TOLD: &str = "plan_told";
/// The file of the latest plan: `{ path, seen, accepted }`.
const PLAN: &str = "plan_file";

/// Modes of chats without a row in the database: nothing was sent there yet,
/// or they are temporary.
static UNSAVED: Mutex<BTreeMap<String, Map<String, Value>>> = Mutex::new(BTreeMap::new());

pub(crate) fn read(state: &AppState, session_key: &str) -> Map<String, Value> {
    let db = state.db.lock().unwrap();
    let mut unsaved = UNSAVED.lock().unwrap_or_else(|p| p.into_inner());
    if !db.session_exists(session_key) {
        return unsaved.get(session_key).cloned().unwrap_or_default();
    }
    // The chat got its row since: what was chosen before moves into it.
    if let Some(m) = unsaved.remove(session_key) {
        let _ = db.update_metadata(session_key, |meta| meta.extend(m.clone()));
    }
    match db.get_metadata(session_key) {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}

pub(crate) fn change(state: &AppState, session_key: &str, f: impl Fn(&mut Map<String, Value>)) {
    let db = state.db.lock().unwrap();
    let mut unsaved = UNSAVED.lock().unwrap_or_else(|p| p.into_inner());
    if db.session_exists(session_key) {
        let before = unsaved.remove(session_key).unwrap_or_default();
        let _ = db.update_metadata(session_key, |m| {
            m.extend(before.clone());
            f(m);
        });
    } else {
        f(unsaved.entry(session_key.to_string()).or_default());
    }
}

/// A chat that was never stored is gone.
pub(crate) fn forget(session_key: &str) {
    UNSAVED.lock().unwrap_or_else(|p| p.into_inner()).remove(session_key);
}

/// The switches of a chat, for the front end.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Modes {
    /// Plan mode is on.
    pub planning: bool,
    /// The user wants to be asked before each change in this chat.
    pub asking: bool,
}

fn modes_in(m: &Map<String, Value>) -> Modes {
    Modes { planning: m.get(MODE).and_then(Value::as_bool).unwrap_or(false), asking: m.get(APPROVAL).and_then(Value::as_str) == Some("ask") }
}

pub fn modes(state: &AppState, session_key: &str) -> Modes {
    modes_in(&read(state, session_key))
}

pub fn is_on(state: &AppState, session_key: &str) -> bool {
    modes(state, session_key).planning
}

/// The approval mode of a chat: its own when the user chose one for it, or
/// started a plan with "ask before each change", else the configured one.
pub fn approval_mode(state: &AppState, session_key: &str, configured: &str) -> String {
    read(state, session_key).get(APPROVAL).and_then(Value::as_str).unwrap_or(configured).to_string()
}

pub fn set(state: &AppState, session_key: &str, on: bool) {
    change(state, session_key, |m| {
        if on {
            m.insert(MODE.into(), json!(true));
        } else {
            m.remove(MODE);
        }
    });
    publish(state, session_key);
}

/// Takes back the asking an accepted plan had set: what the user had chosen
/// before it counts again.
fn give_back(m: &mut Map<String, Value>) {
    match m.remove(BEFORE) {
        Some(Value::String(own)) => _ = m.insert(APPROVAL.into(), json!(own)),
        Some(_) => _ = m.remove(APPROVAL),
        None => {}
    }
}

/// Ask before each change in this chat, whatever the settings say; or no longer,
/// whoever had wanted it.
pub fn set_asking(state: &AppState, session_key: &str, on: bool) {
    change(state, session_key, |m| {
        if on {
            m.remove(BEFORE);
            m.insert(APPROVAL.into(), json!("ask"));
            return;
        }
        give_back(m);
        if modes_in(m).asking {
            m.remove(APPROVAL);
        }
    });
    publish(state, session_key);
}

/// The conversation is over (`/new`), and the plan in it: the asking it had set
/// goes along. What the user chose for the chat himself stays.
pub fn end_asking(state: &AppState, session_key: &str) {
    if read(state, session_key).contains_key(BEFORE) {
        change(state, session_key, give_back);
        publish(state, session_key);
    }
}

/// Sets or clears a chat's own approval mode override (`"auto"`, `"smart"`,
/// `"ask"`, or `None` to inherit the configured default). The user's own choice:
/// it also counts over what a plan had set, and stays when that plan is done.
pub fn set_approval_mode(state: &AppState, session_key: &str, mode: Option<&str>) {
    let norm = mode.map(|m| m.trim().to_ascii_lowercase());
    change(state, session_key, |m| {
        m.remove(BEFORE);
        match norm.as_deref() {
            Some(v @ ("auto" | "smart" | "ask")) => _ = m.insert(APPROVAL.into(), json!(v)),
            _ => _ = m.remove(APPROVAL),
        }
    });
    publish(state, session_key);
}

/// Tells the front end (`plan_mode` event). `approval`: the chat's own approval
/// mode, null when it goes by the settings.
fn publish(state: &AppState, session_key: &str) {
    let chat = chat_id_of(session_key).to_string();
    let m = read(state, session_key);
    let now = modes_in(&m);
    let payload = json!({ "event": "plan_mode", "chat_id": chat, "on": now.planning, "asking": now.asking, "approval": m.get(APPROVAL) });
    let _ = state.events.send(BusEvent { chat_id: Some(chat), payload });
}

/// `on` / `off` after `/plan`; anything else is a task.
fn switch_word(arg: &str) -> Option<bool> {
    match arg.trim().to_lowercase().as_str() {
        "on" | "bật" | "bat" => Some(true),
        "off" | "tắt" | "tat" => Some(false),
        _ => None,
    }
}

/// `/plan <task>`: this text starts a turn, unlike the bare switch.
pub fn gives_task(text: &str) -> bool {
    text.trim().strip_prefix("/plan").is_some_and(|r| r.starts_with(char::is_whitespace) && switch_word(r).is_none())
}

/// `/plan`, `/plan on|off`: switches and returns the reply. `None` for
/// `/plan <task>`: the mode is on and the task is to be sent.
pub fn command(state: &AppState, session_key: &str, arg: &str) -> Option<String> {
    let on = switch_word(arg).unwrap_or(if arg.is_empty() { !is_on(state, session_key) } else { true });
    set(state, session_key, on);
    if !arg.is_empty() && switch_word(arg).is_none() {
        return None;
    }
    let vi = crate::island::ui_vi();
    Some(
        match (on, vi) {
            (true, true) => "Đã bật chế độ lập kế hoạch: PUNI chỉ xem và hỏi, chưa sửa gì, rồi đưa kế hoạch cho bạn duyệt trước khi làm. Gõ `/plan off` để tắt.",
            (true, false) => "Plan mode is on: PUNI only looks and asks, changes nothing, and shows you a plan before it starts. `/plan off` turns it off.",
            (false, true) => "Đã tắt chế độ lập kế hoạch: PUNI lại được sửa file và chạy lệnh.",
            (false, false) => "Plan mode is off: PUNI may change files and run commands again.",
        }
        .to_string(),
    )
}

// ------------------------------------------------------- what the model hears

/// The rules of plan mode, for the model.
pub fn guidance() -> &'static str {
    "# Plan mode\n\
The user wants a plan before anything happens: look, think and plan, and change nothing yet. Calls that change something are refused until the user accepts a plan.\n\
1. Look first: the code, files and pages that matter, until you know how things work today. Never ask what you can find out.\n\
2. Then ask, all at once, what only the user can decide: with ask_user, or where you do not have it, in your answer, which then ends your turn. Where there is an obvious default, take it and write it into the plan.\n\
3. Write a plan that somebody who was not here could carry out without having to decide anything:\n\
- Goal: what will be different for the user, in one or two sentences.\n\
- Steps in the order they are done: for each file what changes in it (functions, texts, settings) and which existing code is used again.\n\
- Risks: what could break or get lost, and how the plan avoids it. Leave this out when there is none.\n\
- Check: the exact commands or steps that show it works, and what they have to show.\n\
No code dumps, no rejected alternatives, no steps like \"study the code\". Mark what you could not confirm.\n\
4. End with present_plan. The user reads the plan there: do not repeat it in your answer.\n\
When the user only asks something, just answer; that needs no plan."
}

/// The same for turns that cannot show a plan card: small models, spoken
/// conversations, the island.
const GUIDANCE_SHORT: &str = "# Plan mode\n\
The user wants a plan before anything happens: look, think and plan, and change nothing yet. Calls that change something are refused. \
Write the plan as your answer: the goal, the steps with the files and what changes in each, the risks, how it is checked. \
Say at the end that the work starts once the user switches plan mode off. When the user only asks something, just answer.";

/// What a helper hears that would change something while the user is planning.
pub const HELPER: &str = "Error: not done. The user has switched to planning, so nothing may be changed now. Do not look for another way: write into your report what is done and what should still be changed.";

const OVER: &str = "Plan mode is over: the user allows changes again. What was refused before may be done now, and nothing the plan mode note said applies any more.";

/// Scheduled work in a chat whose user is planning goes on.
const NOT_HERE: &str = "This scheduled run is not part of plan mode: do what it asks.";

/// The newest note about the mode in a conversation: what the model takes to hold.
pub fn said(wire: &[Value]) -> Option<&'static str> {
    wire.iter().rev().filter_map(|m| m.get("content")?.as_str()?.strip_prefix("[PUNI] ")).find_map(|t| [guidance(), GUIDANCE_SHORT, OVER, NOT_HERE].into_iter().find(|n| *n == t))
}

/// What the model has to be told about the mode now, `said` being the last it
/// was told: the rules when it is on, and that it is over. A note stands behind
/// the message or the result it was told at (not in the system prompt, which
/// should stay the same for the prompt cache) and stays there for later turns.
pub fn turn_note(state: &AppState, session_key: &str, presents: bool, said: Option<&str>) -> Option<&'static str> {
    let m = read(state, session_key);
    let told = m.contains_key(TOLD);
    if modes_in(&m).planning {
        if !told {
            change(state, session_key, |m| {
                m.insert(TOLD.into(), json!(true));
            });
        }
        let rules = if presents { guidance() } else { GUIDANCE_SHORT };
        return (said != Some(rules)).then_some(rules);
    }
    if told {
        change(state, session_key, |m| {
            m.remove(TOLD);
        });
    }
    // A chat that was cut back or copied may lack the note that ended it.
    (said != Some(OVER) && (told || holds(said))).then_some(OVER)
}

fn holds(said: Option<&str>) -> bool {
    said.is_some_and(|s| s == guidance() || s == GUIDANCE_SHORT)
}

/// What a scheduled run has to be told when the conversation says that the user
/// is planning.
pub fn scheduled_note(said: Option<&str>) -> Option<&'static str> {
    holds(said).then_some(NOT_HERE)
}

/// An `exec_session` call that only asks how a command is getting on.
pub fn only_waits(args: &Value) -> bool {
    let set = |k: &str| args.get(k).is_some_and(|v| v.as_str().is_some_and(|t| !t.is_empty()) || v.as_bool() == Some(true));
    matches!(args.get("action").and_then(Value::as_str).map(str::trim), None | Some("" | "list" | "poll")) && !(set("input") || set("close_stdin") || set("terminate"))
}

/// Why a call may not run in plan mode, as the result for the model; `None`
/// when it only looks or belongs to planning. MCP tools are refused here: the
/// caller lets those through that their server marks as read-only.
pub fn refuses(tool: &str, args: &Value, scope: &WorkspaceScope, presents: bool) -> Option<String> {
    let s = |k: &str| args.get(k).and_then(Value::as_str).map(str::trim).filter(|v| !v.is_empty());
    let command_changes = |command: &str| {
        let (risk, _) = crate::tools::shell::risk_of(command, s("shell"), scope, s("working_dir"));
        (risk != Risk::ReadOnly).then(|| {
            let short: String = command.lines().next().unwrap_or("").chars().take(120).collect();
            format!("`{short}` is not a command that only looks")
        })
    };
    let why = match tool {
        "read_file" | "list_dir" | "find_files" | "grep" | "search_content" | "rg" | "code_search" | "lsp" | "git" | "web_search" | "web_fetch" | "history_search" | "search_sessions" | "read_session" | "skill" | "tool_search"
        | "list_exec_sessions" | "todo_write" | "ask_user" | "present_plan" => None,
        "exec" => command_changes(crate::tools::shell::command_of(args).unwrap_or("")),
        "exec_session" => match s("action") {
            Some("start") => command_changes(s("command").unwrap_or("")),
            _ => (!only_waits(args)).then(|| "typing into a command or ending it can change something".to_string()),
        },
        "my" => (s("action") == Some("set")).then(|| "my(action=\"set\") changes a setting".to_string()),
        "cron" => (!matches!(s("action"), Some("list" | "history"))).then(|| "scheduling is a change; only list and history look".to_string()),
        // The manager knows which agents only look, whatever they are called.
        "spawn" => None,
        "call_tool" => Some(format!("the MCP tool {} may change something", s("name").unwrap_or("?"))),
        other => Some(format!("{other} can change something")),
    }?;
    Some(format!(
        "Error: not done, because plan mode is on and {why}. Until the user accepts a plan you can read and search (files, code, the web), run commands that only look, and use git, lsp, skill and todo_write{}",
        if presents { ", and ask the user (ask_user). Do not look for another way to the same change: finish the plan and call present_plan." } else { ". Do not look for another way to the same change: write the plan as your answer." }
    ))
}

// ------------------------------------------------------------------- the plan

/// A plan as the user sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proposed {
    pub id: String,
    pub title: String,
    /// Markdown.
    pub plan: String,
    /// The file it was saved to; empty in temporary chats and when saving failed.
    pub path: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Start,
    /// Start, and ask before each change.
    StartAsking,
    /// Not yet: the remarks say what should be different.
    KeepPlanning,
}

impl Decision {
    fn outcome(self) -> &'static str {
        match self {
            Decision::Start => "start",
            Decision::StartAsking => "start_asking",
            Decision::KeepPlanning => "keep_planning",
        }
    }
}

static OPEN: Waiting<Proposed, (Decision, String)> = Waiting::new();

/// Plans waiting in a chat, oldest first.
pub fn pending(chat_id: &str) -> Vec<Proposed> {
    OPEN.of(chat_id)
}

/// Plans waiting across all chats as `(chat_id, proposed)`, oldest first.
pub fn all_pending() -> Vec<(String, Proposed)> {
    OPEN.all()
}

/// The user's decision. `remarks` go to the model with every decision. False
/// when the plan's call is over (then [`decide_later`]).
pub fn answer(id: &str, decision: Decision, remarks: &str) -> bool {
    OPEN.answer(id, (decision, remarks.trim().to_string()))
}

/// A message typed while a plan waits: a plain "ok" starts the work, anything
/// else are remarks on the plan. False when no plan waits.
pub fn answer_text(chat_id: &str, text: &str) -> bool {
    let text = text.trim();
    if text.is_empty() {
        return false;
    }
    let Some(p) = pending(chat_id).into_iter().next() else { return false };
    if is_go_ahead(text) {
        answer(&p.id, Decision::Start, "")
    } else {
        answer(&p.id, Decision::KeepPlanning, text)
    }
}

/// A bare "ok", "làm đi", "start": the plan as it stands is accepted.
pub fn is_go_ahead(text: &str) -> bool {
    const GO: &[&str] = &[
        "ok", "oke", "okay", "okie", "yes", "go", "go ahead", "start", "start now", "do it", "proceed", "looks good", "lgtm", "approved", "bắt đầu", "bắt đầu đi", "bắt đầu làm", "bắt đầu làm đi", "làm đi", "làm luôn", "làm luôn đi", "ok làm đi", "ok bắt đầu",
        "ok bắt đầu đi", "ok làm luôn đi", "triển khai", "triển khai đi", "đồng ý", "duyệt", "chốt", "được", "được rồi", "được đó", "ừ", "ừ làm đi", "ừ bắt đầu đi",
    ];
    let plain: String = text.to_lowercase().chars().map(|c| if c.is_alphanumeric() { c } else { ' ' }).collect();
    GO.contains(&plain.split_whitespace().collect::<Vec<_>>().join(" ").as_str())
}

pub fn tool_definition() -> Value {
    json!({ "type": "function", "function": {
        "name": "present_plan",
        "description": "Show the user the finished plan and wait for the decision; the end of plan mode. Call it once you have looked at everything the plan rests on and the open questions are settled. The user starts the work, or sends remarks: then change the plan and present it again.",
        "parameters": {
            "type": "object",
            "properties": {
                "title": { "type": "string", "description": "What will be done, in a few words." },
                "plan": { "type": "string", "description": "The whole plan in Markdown: goal, steps with files and what changes in each, risks, how it is checked. In the user's language." }
            },
            "required": ["title", "plan"]
        }
    }})
}

fn parse(args: &Value) -> Result<(String, String), String> {
    let text = |keys: &[&str]| keys.iter().find_map(|k| args.get(*k).and_then(Value::as_str)).unwrap_or("").trim().to_string();
    let mut plan = text(&["plan", "content", "markdown", "text"]);
    if plan.is_empty() {
        return Err("present_plan needs 'plan' (the whole plan as Markdown) and 'title' (what will be done, in a few words).".into());
    }
    let mut title = text(&["title", "name"]).split_whitespace().collect::<Vec<_>>().join(" ");
    // A heading that only says the title again would stand there twice.
    let first = plan.lines().next().unwrap_or("").to_string();
    if let Some(heading) = first.strip_prefix("# ").map(str::trim) {
        if title.is_empty() {
            title = heading.to_string();
        }
        if heading.to_lowercase() == title.to_lowercase() && plan.len() > first.len() {
            plan = plan[first.len()..].trim().to_string();
        }
    }
    if title.is_empty() {
        title = if crate::island::ui_vi() { "Kế hoạch" } else { "Plan" }.into();
    }
    if title.chars().count() > 120 {
        title = format!("{}…", title.chars().take(119).collect::<String>().trim_end());
    }
    Ok((title, plan))
}

/// "Thêm chế độ tối" → "them-che-do-toi".
fn slug(title: &str) -> String {
    let mut out = String::new();
    for c in crate::talk_end::plain(&title.to_lowercase()).chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !matches!(c, '\u{300}'..='\u{36f}') && !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
        if out.len() >= 60 {
            break;
        }
    }
    let out = out.trim_matches('-');
    if out.is_empty() { "plan".into() } else { out.into() }
}

fn print_of(text: &str) -> String {
    let mut h = std::hash::DefaultHasher::new();
    text.hash(&mut h);
    format!("{:016x}", h.finish())
}

/// Writes the plan to its file and returns the path. A revised plan replaces
/// the version before it, unless somebody edited that file in between.
async fn save(state: &AppState, chat_id: &str, session_key: &str, title: &str, plan: &str) -> String {
    // A temporary chat leaves nothing on disk, nor does one that is gone.
    if state.temporary_chats.read().await.contains_key(chat_id) || !state.db.lock().unwrap().session_exists(session_key) {
        return String::new();
    }
    let dir = Path::new(&state.config.read().await.agents.defaults.workspace).join("plans");
    let text = format!("# {title}\n\n{plan}\n");
    let last = read(state, session_key).get(PLAN).cloned().unwrap_or(Value::Null);
    let mut path: Option<PathBuf> = None;
    if last["accepted"].as_bool() != Some(true) {
        if let Some(p) = last["path"].as_str().map(PathBuf::from).filter(|p| p.parent() == Some(dir.as_path())) {
            let ours = tokio::fs::read_to_string(&p).await.is_ok_and(|now| last["seen"].as_str() == Some(print_of(&now).as_str()));
            path = ours.then_some(p);
        }
    }
    let path = match path {
        Some(p) => p,
        None => {
            let name = format!("{}-{}", chrono::Local::now().format("%Y-%m-%d"), slug(title));
            let mut n = 1;
            loop {
                let p = dir.join(if n == 1 { format!("{name}.md") } else { format!("{name}-{n}.md") });
                if n >= 200 || !tokio::fs::try_exists(&p).await.unwrap_or(false) {
                    break p;
                }
                n += 1;
            }
        }
    };
    let written = tokio::fs::create_dir_all(&dir).await.is_ok() && tokio::fs::write(&path, &text).await.is_ok();
    if !written {
        return String::new();
    }
    let path = crate::workspaces::clean_win_path(&path);
    let kept = json!({ "path": path, "seen": print_of(&text) });
    change(state, session_key, |m| {
        m.insert(PLAN.into(), kept.clone());
    });
    path
}

/// The file of the plan the user accepted last in this chat: worth a line
/// when the conversation is summarized and the plan itself falls out of it.
pub fn accepted_plan(state: &AppState, session_key: &str) -> Option<String> {
    let m = read(state, session_key);
    let p = m.get(PLAN)?;
    (p["accepted"].as_bool() == Some(true)).then(|| p["path"].as_str().unwrap_or("").to_string()).filter(|p| !p.is_empty())
}

/// Carries out a decision: the switches, the plan's record, the card in the chat.
async fn settle(state: &AppState, chat_id: &str, id: &str, decision: Decision, remarks: &str) {
    let key = local_session_key(chat_id);
    change(state, &key, |m| {
        if decision == Decision::KeepPlanning {
            m.insert(MODE.into(), json!(true));
            return;
        }
        m.remove(MODE);
        if let Some(p) = m.get_mut(PLAN).and_then(Value::as_object_mut) {
            p.insert("accepted".into(), json!(true));
        }
        if decision == Decision::StartAsking {
            // (The plan before it may have set the mode that stands there.)
            if !m.contains_key(BEFORE) {
                let own = m.get(APPROVAL).cloned().unwrap_or(Value::Null);
                m.insert(BEFORE.into(), own);
            }
            m.insert(APPROVAL.into(), json!("ask"));
        } else {
            give_back(m);
        }
    });
    publish(state, &key);
    record(state, chat_id, json!({ "event": "plan_resolved", "turn_phase": "activity", "id": id, "outcome": decision.outcome(), "remarks": remarks })).await;
}

/// What the model reads after the decision.
fn told(decision: Decision, remarks: &str, path: &str) -> String {
    let saved = if path.is_empty() { String::new() } else { format!(" The plan is kept in {path}.") };
    if decision == Decision::KeepPlanning {
        return if remarks.is_empty() {
            "The user does not start yet, but did not say why. Ask what should be different, with ask_user or, where you do not have it, in your answer. Plan mode stays on.".into()
        } else {
            format!("The user does not start yet. Their remarks: \"{remarks}\"\nChange the plan accordingly, look again where that needs it, and call present_plan with the whole new plan. Plan mode stays on.")
        };
    }
    let mut out = format!("The user accepted the plan. Plan mode is off: you may change files and run commands now.{saved} Begin at once and carry out the whole plan without asking whether to go on. First put its steps into todo_write, then keep that list up to date while you work.");
    if decision == Decision::StartAsking {
        out.push_str(" The user wants to see each change first: such calls wait for their permission, which is expected and no reason to stop.");
    }
    if !remarks.is_empty() {
        out.push_str(&format!("\nThey added: \"{remarks}\" (where it differs from the plan, it counts more)."));
    }
    out
}

/// Runs `present_plan`: shows the plan and waits for the decision.
pub async fn present(state: &AppState, chat_id: &str, args: &Value, mut cancel: watch::Receiver<bool>) -> Result<String, String> {
    let key = local_session_key(chat_id);
    let (title, plan) = parse(args)?;
    let path = save(state, chat_id, &key, &title, &plan).await;
    let p = Proposed { id: new_id(), title, plan, path };
    let shown = json!({ "event": "plan", "turn_phase": "activity", "id": p.id, "title": p.title, "plan": p.plan, "path": p.path });
    match OPEN.wait(&p.id, chat_id, p.clone(), record(state, chat_id, shown), PATIENCE, &mut cancel).await {
        End::Answered((decision, remarks)) => {
            settle(state, chat_id, &p.id, decision, &remarks).await;
            // The result says that plan mode is over. It can fall out of the
            // conversation before the note that began it, so a note says it too
            // (`turn_note`, asked by the turn right after this call).
            Ok(told(decision, &remarks, &p.path))
        }
        End::TimedOut => Ok("Nobody has decided within an hour; the user is probably away. The plan stays in the chat and can still be started. End your turn now with one sentence saying that it waits for them.".into()),
        End::Stopped => Err("The user stopped the turn while the plan waited.".into()),
    }
}

/// Decides on a plan whose call is over. Returns the message to send for the
/// user, so that a new turn takes it up.
pub async fn decide_later(state: &AppState, chat_id: &str, id: &str, title: &str, decision: Decision, remarks: &str) -> String {
    let remarks = remarks.trim();
    settle(state, chat_id, id, decision, remarks).await;
    let vi = crate::island::ui_vi();
    let mut text = match decision {
        Decision::KeepPlanning if remarks.is_empty() => (if vi { "Sửa lại kế hoạch giúp mình, hỏi mình cần đổi gì." } else { "Please change the plan; ask me what should be different." }).to_string(),
        Decision::KeepPlanning => return remarks.to_string(),
        Decision::Start => {
            if vi {
                format!("Bắt đầu làm theo kế hoạch \"{title}\".")
            } else {
                format!("Start with the plan \"{title}\".")
            }
        }
        Decision::StartAsking => {
            if vi {
                format!("Bắt đầu làm theo kế hoạch \"{title}\", hỏi mình trước mỗi thay đổi.")
            } else {
                format!("Start with the plan \"{title}\" and ask me before each change.")
            }
        }
    };
    if !remarks.is_empty() {
        text.push_str(&format!("\n\n{remarks}"));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ask_user::tests::{never, state_with_chat};
    use std::sync::Arc;

    fn scope() -> WorkspaceScope {
        WorkspaceScope::new(r"C:\work\app", true)
    }

    async fn until_open(chat: &str) -> Proposed {
        loop {
            if let Some(p) = pending(chat).into_iter().next() {
                return p;
            }
            tokio::task::yield_now().await;
        }
    }

    /// Presents a plan and answers it; returns what the model reads.
    async fn decided(state: &Arc<AppState>, chat: &str, title: &str, plan: &str, decision: Decision, remarks: &str) -> (Proposed, String) {
        let (st, c, args) = (state.clone(), chat.to_string(), json!({ "title": title, "plan": plan }));
        let call = tokio::spawn(async move {
            let (_tx, cancel) = never();
            present(&st, &c, &args, cancel).await
        });
        let p = until_open(chat).await;
        assert!(answer(&p.id, decision, remarks));
        (p, call.await.unwrap().unwrap())
    }

    #[test]
    fn only_looking_is_allowed() {
        let no = |tool: &str, args: Value| refuses(tool, &args, &scope(), true);
        for tool in ["read_file", "grep", "rg", "code_search", "lsp", "git", "web_fetch", "web_search", "read_session", "skill", "todo_write", "ask_user", "present_plan", "list_exec_sessions", "tool_search"] {
            assert_eq!(no(tool, json!({})), None, "{tool}");
        }
        for c in ["git status", "Get-ChildItem src | Select-Object -First 5", "cargo check", "ls -la | grep foo"] {
            assert_eq!(no("exec", json!({ "command": c })), None, "{c}");
        }
        for c in ["cargo build", "echo x > a.txt", "npm install", "git commit -m x", "Get-ChildItem | Where-Object { Remove-Item $_ }", "python x.py", "", "rm -rf /"] {
            assert!(no("exec", json!({ "command": c })).is_some(), "{c}");
        }
        for tool in ["write_file", "edit_file", "apply_patch", "coding_agent", "message", "generate_image", "run_cli_app", "memory_write", "memory", "send_session_message", "island", "create_goal", "call_tool", "mcp_github_create_issue", "something_new"] {
            assert!(no(tool, json!({})).is_some(), "{tool}");
        }
        // Waiting for a command is looking; typing into it or ending it is not.
        assert_eq!(no("exec_session", json!({ "session_id": "a", "input": null, "terminate": false, "until_exit": true })), None);
        assert_eq!(no("exec_session", json!({ "action": "poll", "session_id": "a" })), None);
        for args in [json!({ "session_id": "a", "input": "y\n" }), json!({ "session_id": "a", "terminate": true }), json!({ "action": "kill" }), json!({ "action": "start", "command": "npm i" })] {
            assert!(no("exec_session", args.clone()).is_some(), "{args}");
        }
        assert!(no("my", json!({ "action": "check" })).is_none() && no("my", json!({ "action": "set", "key": "x" })).is_some());
        assert!(no("cron", json!({ "action": "list" })).is_none() && no("cron", json!({ "action": "add" })).is_some() && no("cron", json!({})).is_some());
        assert!(no("spawn", json!({ "task": "look", "agent": "Explore" })).is_none());
        // The answer says what is going on and what to do instead.
        let text = no("exec", json!({ "command": "cargo build --release\nsecond line" })).unwrap();
        assert!(text.starts_with("Error: ") && text.contains("plan mode is on") && text.contains("`cargo build --release`") && text.contains("ask_user") && text.contains("present_plan"), "{text}");
        assert!(no("call_tool", json!({ "name": "mcp_gh_close" })).unwrap().contains("mcp_gh_close"));
    }

    #[test]
    fn the_note_is_short() {
        assert!(guidance().lines().count() <= 14, "{}", guidance().lines().count());
        assert!(guidance().contains("ask_user") && guidance().contains("present_plan"));
        assert!(crate::context::estimate_tokens(guidance()) < 450, "{}", crate::context::estimate_tokens(guidance()));
    }

    #[test]
    fn the_switch_survives_and_moves_into_the_chat() {
        let (state, chat, root) = state_with_chat();
        let key = local_session_key(&chat);
        assert_eq!(modes(&state, &key), Modes::default());
        let mut bus = state.subscribe();
        set(&state, &key, true);
        assert!(is_on(&state, &key));
        let ev = bus.try_recv().unwrap();
        assert_eq!((ev.chat_id.as_deref(), &ev.payload["event"], &ev.payload["on"]), (Some(chat.as_str()), &json!("plan_mode"), &json!(true)));
        // Another start of the app reads it from the database.
        let again = AppState::new(crate::config::Config::default(), crate::db::DbStore::open(&root.join("s.sqlite3")).unwrap());
        assert!(is_on(&again, &key));
        set(&state, &key, false);
        assert!(!is_on(&again, &key));

        // Switched on before the first message: no row yet, and none is made.
        let fresh = format!("websocket:{}", uuid::Uuid::new_v4());
        set(&state, &fresh, true);
        set_asking(&state, &fresh, true);
        assert!(is_on(&state, &fresh) && !state.db.lock().unwrap().session_exists(&fresh));
        state.db.lock().unwrap().ensure_session(&fresh, None, None).unwrap();
        assert_eq!(modes(&state, &fresh), Modes { planning: true, asking: true });
        assert!(is_on(&again, &fresh), "it is in the database now");
        set(&state, &fresh, false);
        assert_eq!(modes(&state, &fresh), Modes { planning: false, asking: true });
        assert_eq!((approval_mode(&state, &fresh, "auto"), approval_mode(&state, &key, "smart")), ("ask".to_string(), "smart".to_string()));
        set_asking(&state, &fresh, false);
        assert_eq!(approval_mode(&state, &fresh, "auto"), "auto");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_model_hears_when_it_is_over() {
        let (state, chat, root) = state_with_chat();
        let key = local_session_key(&chat);
        // The conversation: what is told stays in it.
        let mut wire = vec![json!({ "role": "user", "content": "<sent>Monday</sent>\nhi" })];
        let mut tell = |presents: bool| {
            let text = turn_note(&state, &key, presents, said(&wire))?;
            wire.push(crate::prompt::note(text));
            wire.push(json!({ "role": "assistant", "content": "ok" }));
            Some(text)
        };
        assert_eq!(tell(true), None);
        // On and off again before anything was sent: nothing to say.
        set(&state, &key, true);
        set(&state, &key, false);
        assert_eq!(tell(true), None);
        for _ in 0..2 {
            set(&state, &key, true);
            assert_eq!((tell(true), tell(true)), (Some(guidance()), None), "told once, it stands there");
            assert_eq!((tell(false), tell(false)), (Some(GUIDANCE_SHORT), None), "this turn cannot show a plan");
            set(&state, &key, false);
            assert_eq!((tell(true), tell(true)), (Some(OVER), None), "once");
        }
        // A checkpoint took the notes away: the mode is told again, and also
        // that it is over (the checkpoint may speak of it).
        set(&state, &key, true);
        assert_eq!(turn_note(&state, &key, true, None), Some(guidance()));
        set(&state, &key, false);
        assert_eq!((turn_note(&state, &key, true, None), turn_note(&state, &key, true, None)), (Some(OVER), None));
        // The chat was cut back to where the user was still planning.
        assert_eq!(turn_note(&state, &key, true, Some(guidance())), Some(OVER));
        // Scheduled work goes on, and the user plans on after it.
        assert_eq!((scheduled_note(Some(guidance())), scheduled_note(Some(OVER)), scheduled_note(None)), (Some(NOT_HERE), None, None));
        set(&state, &key, true);
        assert_eq!(turn_note(&state, &key, true, Some(NOT_HERE)), Some(guidance()));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_command_switches_or_takes_a_task() {
        let (state, chat, root) = state_with_chat();
        let key = local_session_key(&chat);
        assert!(command(&state, &key, "").is_some() && is_on(&state, &key));
        assert!(command(&state, &key, "").is_some() && !is_on(&state, &key));
        assert!(command(&state, &key, "off").is_some() && !is_on(&state, &key), "off twice stays off");
        assert!(command(&state, &key, "Bật").is_some() && is_on(&state, &key));
        assert!(command(&state, &key, "TẮT").is_some() && !is_on(&state, &key));
        assert_eq!(command(&state, &key, "offline mode for the app"), None);
        assert!(is_on(&state, &key));
        assert!(gives_task("/plan offline mode") && gives_task(" /plan\ttối ưu ảnh"));
        assert!(!gives_task("/plan") && !gives_task("/plan  off ") && !gives_task("/planet x") && !gives_task("plan x"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn starting_leaves_plan_mode_and_keeps_the_plan() {
        let (state, chat, root) = state_with_chat();
        let key = local_session_key(&chat);
        set(&state, &key, true);
        turn_note(&state, &key, true, None);
        let (p, out) = decided(&state, &chat, "Thêm chế độ tối", "# Thêm chế độ tối\n\n## Mục tiêu\nNền tối.", Decision::Start, "dùng màu xám").await;
        assert!(out.contains("accepted the plan") && out.contains("todo_write") && out.contains("They added: \"dùng màu xám\"") && out.contains(&p.path), "{out}");
        assert!(!out.contains("wait for their permission"));
        assert_eq!(p.plan, "## Mục tiêu\nNền tối.", "the title is not said twice");
        assert_eq!(modes(&state, &key), Modes::default());
        assert_eq!(turn_note(&state, &key, true, Some(guidance())), Some(OVER), "a note takes back the note about the mode: the result alone may be cut away");
        let file = std::fs::read_to_string(&p.path).unwrap();
        assert_eq!(file, "# Thêm chế độ tối\n\n## Mục tiêu\nNền tối.\n");
        assert!(p.path.ends_with("-them-che-do-toi.md") && p.path.contains("plans"), "{}", p.path);
        assert_eq!(accepted_plan(&state, &key).as_deref(), Some(p.path.as_str()));
        // The card and the decision are part of the chat.
        let events: Vec<Value> = crate::sessions::thread_events(&state, &key, 10).await;
        let kinds: Vec<(&str, &str)> = events.iter().map(|e| (e["event"].as_str().unwrap(), e["outcome"].as_str().unwrap_or(""))).collect();
        assert_eq!(kinds, [("plan", ""), ("plan_resolved", "start")]);
        assert_eq!((events[0]["plan"].as_str(), &events[1]["id"]), (Some("## Mục tiêu\nNền tối."), &json!(p.id)));
        // The next plan of the same name does not overwrite the accepted one.
        let (q, out) = decided(&state, &chat, "Thêm chế độ tối", "Bước 2", Decision::StartAsking, "").await;
        assert!(q.path.ends_with("-them-che-do-toi-2.md"), "{}", q.path);
        assert!(out.contains("wait for their permission"));
        assert_eq!(approval_mode(&state, &key, "auto"), "ask");
        // Starting without asking ends what the plan before had set.
        decided(&state, &chat, "Khác", "x", Decision::Start, "").await;
        assert_eq!(approval_mode(&state, &key, "auto"), "auto");
        let _ = std::fs::remove_dir_all(root);
    }

    /// "Start" takes back what a plan had set, never what the user had chosen.
    #[tokio::test]
    async fn a_plan_leaves_the_mode_the_user_chose() {
        let (state, chat, root) = state_with_chat();
        let key = local_session_key(&chat);
        let own = || read(&state, &key).get(APPROVAL).and_then(Value::as_str).map(str::to_string);
        for mode in [Some("smart"), Some("ask"), Some("auto"), None] {
            set_approval_mode(&state, &key, mode);
            let chosen = mode.map(str::to_string);
            settle(&state, &chat, "p", Decision::Start, "").await;
            assert_eq!(own(), chosen, "started");
            // Two plans one after the other: it is not the first one's asking
            // that is kept for later.
            for _ in 0..2 {
                settle(&state, &chat, "p", Decision::StartAsking, "").await;
                assert_eq!(approval_mode(&state, &key, "auto"), "ask");
            }
            settle(&state, &chat, "p", Decision::KeepPlanning, "").await;
            assert_eq!(approval_mode(&state, &key, "auto"), "ask", "nothing was decided yet");
            settle(&state, &chat, "p", Decision::Start, "").await;
            assert_eq!(own(), chosen, "given back");
            // The end of the conversation does the same, once.
            settle(&state, &chat, "p", Decision::StartAsking, "").await;
            end_asking(&state, &key);
            assert_eq!(own(), chosen, "a new conversation");
            end_asking(&state, &key);
            assert_eq!(own(), chosen);
            // The switch under the text field ends the asking, whoever wanted it.
            settle(&state, &chat, "p", Decision::StartAsking, "").await;
            set_asking(&state, &key, false);
            assert_eq!(own(), chosen.filter(|m| m != "ask"), "switched off");
        }
        // Chosen while a plan is carried out: his own from then on.
        for mode in [Some("ask"), Some("smart"), None] {
            settle(&state, &chat, "p", Decision::StartAsking, "").await;
            set_approval_mode(&state, &key, mode);
            settle(&state, &chat, "p", Decision::Start, "").await;
            end_asking(&state, &key);
            assert_eq!(own().as_deref(), mode);
        }
        // Another start of the app, and a chat without a row, know it as well.
        settle(&state, &chat, "p", Decision::StartAsking, "").await;
        let again = AppState::new(crate::config::Config::default(), crate::db::DbStore::open(&root.join("s.sqlite3")).unwrap());
        end_asking(&again, &key);
        assert_eq!(own(), None);
        let fresh = uuid::Uuid::new_v4().to_string();
        let key = local_session_key(&fresh);
        set_approval_mode(&state, &key, Some("smart"));
        settle(&state, &fresh, "p", Decision::StartAsking, "").await;
        settle(&state, &fresh, "p", Decision::Start, "").await;
        assert_eq!(approval_mode(&state, &key, "auto"), "smart");
        let _ = std::fs::remove_dir_all(root);
    }

    /// Front ends hear the mode itself, not only whether it is "ask".
    #[tokio::test]
    async fn the_event_says_which_mode_the_chat_has() {
        let (state, chat, root) = state_with_chat();
        let key = local_session_key(&chat);
        let mut bus = state.subscribe();
        let mut heard = || {
            let mut last = Value::Null;
            while let Ok(ev) = bus.try_recv() {
                if ev.payload["event"] == "plan_mode" {
                    last = ev.payload;
                }
            }
            assert!(last.get("approval").is_some(), "{last}");
            (last["asking"].clone(), last["approval"].clone())
        };
        set_approval_mode(&state, &key, Some("smart"));
        assert_eq!(heard(), (json!(false), json!("smart")));
        settle(&state, &chat, "p", Decision::StartAsking, "").await;
        assert_eq!(heard(), (json!(true), json!("ask")));
        settle(&state, &chat, "p", Decision::Start, "").await;
        assert_eq!(heard(), (json!(false), json!("smart")));
        set_approval_mode(&state, &key, None);
        assert_eq!(heard(), (json!(false), Value::Null));
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn remarks_keep_planning_and_the_file_follows() {
        let (state, chat, root) = state_with_chat();
        let key = local_session_key(&chat);
        set(&state, &key, true);
        let (first, out) = decided(&state, &chat, "Plan A", "one", Decision::KeepPlanning, " bỏ bước 2 ").await;
        assert!(out.contains("\"bỏ bước 2\"") && out.contains("present_plan") && is_on(&state, &key), "{out}");
        assert_eq!(accepted_plan(&state, &key), None);
        let (second, out) = decided(&state, &chat, "Plan A, shorter", "two", Decision::KeepPlanning, "").await;
        assert!(out.contains("did not say why"));
        assert_eq!(first.path, second.path, "the new version replaces the old one");
        assert!(std::fs::read_to_string(&second.path).unwrap().contains("two"));
        // Somebody edited the file: their text stays, the plan gets a new one.
        std::fs::write(&second.path, "# Plan A\n\nmy own words\n").unwrap();
        let (third, _) = decided(&state, &chat, "Plan A", "three", Decision::Start, "").await;
        assert_ne!(third.path, second.path);
        assert!(std::fs::read_to_string(&second.path).unwrap().contains("my own words"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn a_typed_message_decides() {
        assert!(is_go_ahead("OK!") && is_go_ahead("Ok, làm đi.") && is_go_ahead("bắt đầu") && is_go_ahead("LGTM 👍"));
        assert!(!is_go_ahead("ok nhưng bỏ bước 2") && !is_go_ahead("không") && !is_go_ahead("start with step 3"));
        let (state, chat, root) = state_with_chat();
        assert!(!answer_text(&chat, "ok"), "no plan waits");
        for (typed, on) in [("đổi bước 3", true), ("Làm đi!", false)] {
            let (st, c) = (state.clone(), chat.clone());
            let call = tokio::spawn(async move {
                let (_tx, cancel) = never();
                present(&st, &c, &json!({ "title": "T", "plan": "x" }), cancel).await
            });
            until_open(&chat).await;
            assert!(answer_text(&chat, typed));
            let out = call.await.unwrap().unwrap();
            assert_eq!(out.contains("đổi bước 3"), on, "{out}");
            assert_eq!(is_on(&state, &local_session_key(&chat)), on);
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test(start_paused = true)]
    async fn an_undecided_plan_stays_open() {
        let (state, chat, root) = state_with_chat();
        let key = local_session_key(&chat);
        set(&state, &key, true);
        turn_note(&state, &key, true, None);
        let (_tx, cancel) = never();
        let out = present(&state, &chat, &json!({ "title": "T", "plan": "x" }), cancel).await.unwrap();
        assert!(out.contains("within an hour") && out.contains("End your turn"), "{out}");
        assert!(is_on(&state, &key) && pending(&chat).is_empty());
        let events = crate::sessions::thread_events(&state, &key, 10).await;
        assert_eq!(events.len(), 1, "no decision yet: {events:?}");
        let id = events[0]["id"].as_str().unwrap();
        assert!(!answer(id, Decision::Start, ""), "its call is over");
        // Decided later: the same changes, and a message for a new turn.
        let text = decide_later(&state, &chat, id, "T", Decision::StartAsking, "cẩn thận").await;
        assert!(text.contains("\"T\"") && text.ends_with("\n\ncẩn thận"), "{text}");
        assert_eq!(modes(&state, &key), Modes { planning: false, asking: true });
        assert_eq!(turn_note(&state, &key, true, Some(guidance())), Some(OVER), "the new turn is told");
        assert_eq!(decide_later(&state, &chat, id, "T", Decision::KeepPlanning, "bỏ bước 1").await, "bỏ bước 1");
        assert!(is_on(&state, &key));
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn stopping_and_temporary_chats() {
        let (state, _, root) = state_with_chat();
        let chat = crate::sessions::new_temporary_chat(&state).await;
        set(&state, &local_session_key(&chat), true);
        let (tx, cancel) = never();
        let (st, c) = (state.clone(), chat.clone());
        let call = tokio::spawn(async move { present(&st, &c, &json!({ "title": "Bí mật", "plan": "x" }), cancel).await });
        let p = until_open(&chat).await;
        assert!(p.path.is_empty(), "a temporary chat leaves nothing on disk");
        assert!(!root.join("workspace").join("plans").exists());
        tx.send(true).unwrap();
        assert!(call.await.unwrap().is_err() && pending(&chat).is_empty());
        assert!(is_on(&state, &local_session_key(&chat)));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn titles_and_file_names() {
        assert_eq!(slug("Đổi màu nút Gửi: #F2591A (nhanh)"), "doi-mau-nut-gui-f2591a-nhanh");
        assert_eq!(slug("日本語"), "plan");
        assert_eq!(slug("e\u{302}\u{301} con"), "e-con");
        assert!(slug(&"rất dài ".repeat(40)).len() <= 60);
        assert_eq!(parse(&json!({ "plan": "# Heading\nbody" })).unwrap(), ("Heading".into(), "body".into()));
        assert_eq!(parse(&json!({ "title": "T", "plan": "# Other\nbody" })).unwrap(), ("T".into(), "# Other\nbody".into()));
        assert_eq!(parse(&json!({ "title": "Only", "plan": "# Only" })).unwrap(), ("Only".into(), "# Only".into()));
        assert!(!parse(&json!({ "plan": "no heading" })).unwrap().0.is_empty());
        assert!(parse(&json!({ "title": "T", "plan": "  " })).unwrap_err().contains("'plan'"));
        assert!(parse(&json!({ "title": "ắ".repeat(300), "plan": "x" })).unwrap().0.chars().count() <= 120);
    }
}
