//! Entry point for text typed by the user: slash commands, `!` shell shortcuts,
//! and normal messages that start (or join) an agent turn.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;

use crate::agent::{admit, Admission, TurnInput, TurnRequest};
use crate::config::{reload_config, save_config};
use crate::events::local_session_key;
use crate::exec_sessions::{format_poll, MAX_OUTPUT_CHARS};
use crate::state::{AppState, WorkspaceScope};
use crate::workspaces::clean_win_path_str;

/// Commands shown in the composer's `/` menu: (command, description).
pub const COMMANDS: &[(&str, &str)] = &[
    ("/new", "Start over (the conversation is saved to the memory journal)"),
    ("/stop", "Stop the current reply"),
    ("/goal", "Work on a task until it is done: /goal <task>"),
    ("/cancel_goal", "Cancel the sustained goal of this chat"),
    ("/plan", "Plan before anything is changed: /plan [task], /plan off"),
    ("/compact", "Summarize older messages to free up context"),
    ("/status", "Show model, context use, goal and background work"),
    ("/model", "List or switch model presets: /model <preset>"),
    ("/effort", "Thinking effort of this chat: /effort [auto|none|low|medium|high|xhigh|max]"),
    ("/theme", "Customize, create or switch PUNI's desktop UI theme with AI: /theme [preset|list|light|dark|reset|<description>]"),
    ("/memory", "Show memory, vault search/history/stats, or undo: /memory [search|history|stats|undo]"),
    ("/rules", "Show the rules (RULES.md) that apply here: what code enforces, what the AI is told; try an answer or a command: /rules check <text>"),
    ("/dream", "Work the journal of past conversations into memory"),
    ("/dream-log", "List saved versions of memory"),
    ("/dream-restore", "Restore a memory version: /dream-restore <id>"),
    ("/dream-prompt", "Show or create (init) the workspace Dream prompt"),
    ("/evaluator-prompt", "Show or create (init) the heartbeat evaluator prompt"),
    ("/skill", "List skills, or /skill enable|disable <name>"),
    ("/pairing", "Channel pairing: list, approve <code>, deny <code>, revoke <channel> <id>"),
    ("/trigger", "Create a local trigger for this chat: /trigger <name>"),
    ("/usage", "Token use for the last 30 days"),
    ("/init", "Study this project and write AGENTS.md with its build, test and style rules"),
    ("/review", "Review the uncommitted changes: /review [focus]"),
    ("/todos", "Show this chat's task list"),
    ("/rewind", "Put files the agent edited back as they were before a turn: /rewind [number]"),
    ("/commands", "List custom commands (.punibot, .claude and .gemini commands, ~/.codex/prompts)"),
    ("/agents", "Installed coding CLIs (Claude Code, Codex, Gemini CLI …) and their sign-in"),
    ("/crew", "Manage PUNI Crew (Aizen + 12 CLIs): /crew [status|list|clis|start|stop|resume|screen|send|type|mesh|install|on|off|run|squad|arena]"),
    ("/import", "Continue a conversation of another coding CLI (Claude Code, Codex, MiniMax Code, Aizen, pi, Qoder, OpenCode, Kilo, Grok, WorkBuddy, Qwen, Gemini CLI, Antigravity): /import [number|all|source|sync]"),
    ("/login", "Sign in to a subscription: /login chatgpt|codex|copilot|aizen"),
    ("/logout", "Sign out of a subscription: /logout chatgpt|codex|copilot|aizen"),
    ("/restart", "Reload config, MCP servers and channels"),
    ("/help", "List commands"),
];

/// `COMMANDS` in Vietnamese, same order: what each command does in plain
/// words, for the composer's "/" list and `/help` when the app is in Vietnamese.
pub const COMMANDS_VI: &[(&str, &str)] = &[
    ("/new", "Bắt đầu cuộc trò chuyện mới (cuộc cũ được lưu vào nhật ký trí nhớ)"),
    ("/stop", "Dừng câu trả lời đang chạy"),
    ("/goal", "Giao một việc và để PUNI làm tới khi xong: /goal <việc cần làm>"),
    ("/cancel_goal", "Huỷ việc đang giao bằng /goal trong chat này"),
    ("/plan", "Lập kế hoạch trước, chưa sửa gì: /plan [việc cần làm], /plan off để tắt"),
    ("/compact", "Tóm tắt tin nhắn cũ để chat có thêm chỗ"),
    ("/status", "Xem model đang dùng, mức dùng ngữ cảnh, việc đang giao và việc chạy nền"),
    ("/model", "Xem hoặc đổi preset model: /model <tên preset>"),
    ("/effort", "Mức suy luận của chat này: /effort [tự chọn|tắt|thấp|vừa|cao|rất cao|tối đa]"),
    ("/theme", "Chỉnh hoặc tạo giao diện PUNI bằng AI: /theme [tên giao diện|list|light|dark|reset|<mô tả>]"),
    ("/memory", "Xem trí nhớ, tìm/lịch sử/thống kê kho vault, hoặc hoàn tác: /memory [search|history|stats|undo]"),
    ("/rules", "Xem các quy tắc (RULES.md) đang áp dụng: câu nào PUNI tự chặn, câu nào chỉ nhắc AI; thử một câu hay một lệnh: /rules kiểm tra <nội dung>"),
    ("/dream", "Gom nhật ký các cuộc trò chuyện vào trí nhớ"),
    ("/dream-log", "Xem các bản lưu trước của trí nhớ"),
    ("/dream-restore", "Khôi phục một bản trí nhớ cũ: /dream-restore <mã>"),
    ("/dream-prompt", "Xem hoặc tạo (init) lời nhắc dùng khi gom trí nhớ"),
    ("/evaluator-prompt", "Xem hoặc tạo (init) lời nhắc kiểm tra của heartbeat"),
    ("/skill", "Xem skill, hoặc bật/tắt: /skill enable|disable <tên>"),
    ("/pairing", "Ghép đôi kênh chat: list, approve <mã>, deny <mã>, revoke <kênh> <id>"),
    ("/trigger", "Tạo trigger để chương trình trên máy gửi tin vào chat này: /trigger <tên>"),
    ("/usage", "Xem số token đã dùng trong 30 ngày"),
    ("/init", "Đọc dự án này và viết AGENTS.md (cách build, test, quy ước code)"),
    ("/review", "Xem lại các thay đổi chưa commit: /review [điểm cần chú ý]"),
    ("/todos", "Xem danh sách việc của chat này"),
    ("/rewind", "Trả các file agent đã sửa về như trước một lượt: /rewind [số]"),
    ("/commands", "Xem lệnh tự tạo (.punibot, .claude, .gemini, ~/.codex/prompts)"),
    ("/agents", "Xem các CLI lập trình đã cài (Claude Code, Codex, Gemini CLI…) và tình trạng đăng nhập"),
    ("/crew", "Quản lý PUNI Crew (Aizen + 12 CLI): /crew [status|list|clis|start|stop|resume|screen|send|type|mesh|install|on|off|run|squad|arena]"),
    ("/import", "Tiếp tục một cuộc trò chuyện của CLI lập trình khác (Claude Code, Codex, MiniMax Code, Aizen, pi, Qoder, OpenCode, Kilo, Grok, WorkBuddy, Qwen, Gemini CLI, Antigravity): /import [số|all|tên nguồn|sync]"),
    ("/login", "Đăng nhập gói dịch vụ: /login chatgpt|codex|copilot|aizen"),
    ("/logout", "Đăng xuất gói dịch vụ: /logout chatgpt|codex|copilot|aizen"),
    ("/restart", "Tải lại cấu hình, máy chủ MCP và kênh chat"),
    ("/help", "Xem danh sách lệnh"),
];

/// The opening of `/help`: what commands are and how to use them, in plain words.
const HELP_GUIDE: &str = "**How commands work.** A command starts with `/` and does something in the app instead of being sent to the model. \
Type `/` in the message box to see the list; keep typing to narrow it, press Tab or click a row to pick one, then Enter to run it. \
Words in `<angle brackets>` are what you fill in (`/goal write a backup script`); words in `[square brackets]` are optional. \
A line that starts with `!` runs a command in the working folder; `/stop` ends it.";

const HELP_GUIDE_VI: &str = "**Cách dùng lệnh.** Lệnh bắt đầu bằng dấu `/` và làm một việc ngay trong app, không gửi cho model. \
Gõ `/` vào ô soạn tin để xem danh sách; gõ tiếp để lọc, bấm Tab hoặc nhấp vào một dòng để chọn, rồi Enter để chạy. \
Chữ trong `<ngoặc nhọn>` là phần bạn tự điền (ví dụ `/goal viết script sao lưu ảnh`); chữ trong `[ngoặc vuông]` có thể bỏ qua. \
Dòng bắt đầu bằng `!` sẽ chạy một lệnh trong thư mục làm việc; gõ `/stop` để dừng lệnh đó.";

/// The built-in commands with their descriptions in the app's language.
pub fn command_list() -> &'static [(&'static str, &'static str)] {
    if crate::island::ui_vi() { COMMANDS_VI } else { COMMANDS }
}

pub struct UserInput {
    pub chat_id: String,
    pub text: String,
    /// Absolute paths of files the user attached.
    pub attachments: Vec<String>,
    /// Preset for this message only; `None` uses the session or default preset.
    pub model_preset: Option<String>,
    /// Spoken into the microphone: the model is told its answer will be read aloud.
    pub voice: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Submitted {
    /// Handled as a command; its reply was published as a side-channel message.
    Command,
    /// An agent turn started with this turn id.
    Turn(String),
    /// A turn is running; the message will be read by it.
    Queued,
    /// A question or a plan of the running turn was waiting: the message answered it.
    Answered,
}

/// What a command says, as an event of its chat.
fn reply_event(chat_id: &str, text: &str) -> Value {
    json!({
        "event": "message",
        "chat_id": chat_id,
        "turn_id": format!("cmd-{}", uuid::Uuid::new_v4().simple()),
        "text": text,
        "side_channel": true,
        "created_at_ms": chrono::Utc::now().timestamp_millis(),
    })
}

async fn side_reply(state: &AppState, chat_id: &str, text: &str) {
    state.send_to_chat(chat_id, &reply_event(chat_id, text)).await;
}

/// How a sign-in has ended, maybe minutes after `/login`. This chat shows it only
/// while it is open (asked on the island, it seldom is), and it is stored nowhere:
/// so it is told as the end of a long command is, wherever the owner is by then.
async fn sign_in_ended(state: &AppState, chat_id: &str, told: Result<String, String>) {
    let ended = if told.is_ok() { "done" } else { "failed" };
    let (Ok(text) | Err(text)) = told;
    side_reply(state, chat_id, &text).await;
    // (A notice is short and shows the marks of Markdown as they are.)
    let first = crate::island::plain(text.lines().next().unwrap_or_default());
    state.broadcast_all(&json!({ "event": "notification", "session_key": local_session_key(chat_id), "text": first, "ended": ended })).await;
}

/// Stop: ends the answer of a chat. Where none is being given, it is the command
/// the user runs there himself (so with both at work the second stop ends that).
pub async fn stop_turn(state: &AppState, chat_id: &str) -> bool {
    end_turn(state, chat_id).await || stop_own(chat_id)
}

async fn end_turn(state: &AppState, chat_id: &str) -> bool {
    // What the user wrote meanwhile is not lost: it starts the next turn. Nor
    // are the reports of what has ended: they come with his next message.
    let dropped: Vec<TurnInput> = match state.pending.lock().unwrap().get_mut(chat_id) {
        Some(queue) => {
            let (kept, dropped) = std::mem::take(queue).into_iter().partition(|i| i.origin == crate::agent::InputOrigin::User);
            *queue = kept;
            dropped
        }
        None => Vec::new(),
    };
    // (Chats of channels run under their whole session key.)
    let session_key = if chat_id.contains(':') { chat_id.to_string() } else { local_session_key(chat_id) };
    crate::agent::keep_reports(state, &session_key, dropped);
    if let Some(active) = state.active_turns.read().await.get(chat_id) {
        let _ = active.cancel.send(true);
        return true;
    }
    // A command that asks for permission has no turn yet, and would start one.
    crate::coding::commands::drop_in(&session_key)
}

/// Continues a chat whose last turn was interrupted (for example by closing the app).
pub async fn resume(state: &Arc<AppState>, chat_id: &str) -> Submitted {
    let session_key = local_session_key(chat_id);
    let scope = state.resolve_session_scope(&session_key, chat_id).await;
    let temporary = state.temporary_chats.read().await.contains_key(chat_id);
    let mut req = TurnRequest::local(chat_id, &session_key, TurnInput::user(String::new(), Vec::new(), Vec::new()), scope, temporary);
    req.input = None;
    match admit(state, req).await {
        Admission::Started(id) => Submitted::Turn(id),
        Admission::Queued => Submitted::Queued,
    }
}

/// The app's language is Vietnamese: command replies follow it.
fn vi() -> bool {
    crate::island::ui_vi()
}

/// `l!(english, vietnamese)`: the text for the app's language.
macro_rules! l {
    ($en:expr, $vi:expr) => {
        if vi() { $vi } else { $en }
    };
}

/// What the user runs with `!` just now: the chat, and how to end it.
static OWN: Mutex<Vec<(String, watch::Sender<bool>)>> = Mutex::new(Vec::new());

/// The step that shows such a command has an id that begins like this. No turn
/// has begun it, and none ends it.
pub const OWN_STEP: &str = "own-";

/// The `kind` of the stored event that holds such a command as it was typed.
pub const OWN_COMMAND: &str = "own_command";

/// Whether a command the user has typed behind `!` still runs in this chat.
pub fn own_runs(chat_id: &str) -> bool {
    OWN.lock().unwrap_or_else(|p| p.into_inner()).iter().any(|(chat, stop)| chat == chat_id && stop.receiver_count() > 0)
}

/// Ends these commands. Whether there was one.
fn stop_own(chat_id: &str) -> bool {
    let mut any = false;
    OWN.lock().unwrap_or_else(|p| p.into_inner()).retain(|(chat, stop)| {
        let goes = chat == chat_id;
        any |= goes && stop.send(true).is_ok();
        !goes
    });
    any
}

/// How long such a command may take before the chat shows that it still runs.
const STILL_RUNS: Duration = Duration::from_secs(3);

/// Runs what the user has typed behind `!`, and returns what it printed. It has the
/// time of the settings and ends when he says stop. The chat goes on meanwhile: a
/// step in it shows the last line of the command. Nobody stays in one chat that
/// long: what takes time is stored with its reply (which is sent here then, and
/// nothing is returned), and its end is told.
async fn own_command(state: &AppState, chat_id: &str, scope: &WorkspaceScope, cmd: &str) -> String {
    let cfg = state.config.read().await.clone();
    let key = local_session_key(chat_id);
    let temporary = state.temporary_chats.read().await.contains_key(chat_id);
    // (Under no turn: a scheduled run that takes itself back leaves it alone. Of a
    // chat that was deleted meanwhile the database takes nothing.)
    let keep = |event: &Value| {
        if !temporary {
            let at = event["created_at_ms"].as_i64().unwrap_or_default();
            let _ = state.db.lock().unwrap().append_thread_event(&key, None, 0, event, at);
        }
    };
    let mgr = &state.exec_sessions;
    let (stop, mut stopped) = watch::channel(false);
    {
        let mut own = OWN.lock().unwrap_or_else(|p| p.into_inner());
        // (Those that have ended.)
        own.retain(|(_, stop)| stop.receiver_count() > 0);
        own.push((chat_id.to_string(), stop));
    }
    let began = chrono::Utc::now().timestamp_millis();
    let id = match crate::tools::shell::start_own(mgr, &cfg, &scope.project_path, cmd).await {
        Ok(id) => id,
        Err(e) => return printed(&e),
    };
    let Some(watch) = mgr.watch(&id).await else { return String::new() };
    // (The id of the event tells one that is on its way from the same one in the history.)
    let step = |status: &str, text: &str, at: i64| {
        json!({
            "event": "message", "id": format!("{OWN_STEP}{id}"), "chat_id": chat_id, "turn_phase": "activity", "kind": "tool_hint", "text": text, "created_at_ms": at,
            "tool_events": [{ "id": format!("{OWN_STEP}{id}"), "name": "exec", "status": status, "started_ms": began }],
        })
    };
    let first = cmd.lines().next().unwrap_or("");
    let name: String = if first.chars().count() > 60 { first.chars().take(59).chain(['…']).collect() } else { first.to_string() };
    let mut shown: Option<(String, Instant)> = None;
    let ended = loop {
        tokio::select! {
            _ = watch.done() => break mgr.collect(&id).await,
            _ = stopped.changed() => break mgr.terminate(&id).await,
            _ = tokio::time::sleep(if shown.is_some() { Duration::from_secs(2) } else { STILL_RUNS }) => {}
        }
        if shown.is_none() && !temporary {
            let (typed, at) = (format!("!{cmd}"), chrono::Utc::now().timestamp_millis());
            // In a chat nothing was said in yet: it has to stand in the list, or
            // there is no way back to it.
            let new = {
                let db = state.db.lock().unwrap();
                let new = !db.session_exists(&key);
                if new {
                    let _ = db.ensure_session(&key, Some(scope), None);
                    let _ = db.set_title_and_preview(&key, None, Some(&crate::sessions::short_name(&typed, crate::titles::SNIPPET)), at);
                }
                new
            };
            keep(&json!({ "event": "message", "kind": OWN_COMMAND, "role": "user", "chat_id": chat_id, "text": typed, "created_at_ms": at }));
            if new {
                state.broadcast_all(&json!({ "event": "sessions_changed" })).await;
            }
        }
        let line = watch.last_line();
        let text = format!("{name} · {}", if line.is_empty() { l!("still running, /stop ends it", "vẫn đang chạy, gõ /stop để dừng") } else { line.as_str() });
        // (Also when nothing is new: the chat may have been opened anew since.)
        if shown.as_ref().is_none_or(|(t, at)| *t != text || at.elapsed() >= Duration::from_secs(10)) {
            state.send_to_chat(chat_id, &step("running", &text, began)).await;
            shown = Some((text, Instant::now()));
        }
    };
    let said = match &ended {
        Ok(p) => own_reply(&cfg, &id, p),
        Err(e) => printed(e),
    };
    if shown.is_none() {
        return said;
    }
    // (From here on it runs no more, see `own_runs`.)
    drop(stopped);
    let by_him = ended.as_ref().is_ok_and(|p| p.reason == "terminated");
    let well = by_him || ended.is_ok_and(|p| p.exit_code.is_some_and(|code| code == 0 || no_failure(cmd, code, &p.output)));
    let hint = crate::tools::format_tool_hint("exec", &json!({ "command": cmd }).to_string(), cfg.agents.defaults.tool_hint_max_length as usize);
    let mut reply = reply_event(chat_id, &said);
    reply["id"] = reply["turn_id"].clone();
    for event in [step(if well { "done" } else { "error" }, &hint, chrono::Utc::now().timestamp_millis()), reply] {
        keep(&event);
        state.send_to_chat(chat_id, &event).await;
    }
    // (That he has stopped it himself is no news.)
    if !by_him {
        let text = if well { l!(format!("“{name}” has ended."), format!("“{name}” đã chạy xong.")) } else { l!(format!("“{name}” did not end well."), format!("“{name}” chạy không thành công.")) };
        state.broadcast_all(&json!({ "event": "notification", "session_key": key, "text": text, "ended": if well { "done" } else { "failed" } })).await;
    }
    String::new()
}

/// Whether this exit code is an answer of the command and no failure: robocopy
/// ends with 1 when it has copied something, grep when it has found nothing.
fn no_failure(cmd: &str, code: i32, output: &str) -> bool {
    use crate::tools::shell_pick::{cut_off, exit_meaning, pick};
    let Ok(picked) = pick(cmd, None) else { return false };
    let dialect = picked.dialect();
    cut_off(cmd, code, dialect, output).is_some() || exit_meaning(cmd, code, dialect, output).is_some()
}

/// What a program has printed, as it is. A README has fences of its own, which would
/// end this one in the middle: it is longer than they are.
fn printed(text: &str) -> String {
    let inside = text.lines().map(|l| l.trim_start().bytes().take_while(|b| *b == b'`').count()).max().unwrap_or(0);
    let fence = "`".repeat((inside + 1).max(3));
    format!("{fence}\n{text}\n{fence}")
}

/// What the chat says when such a command has ended.
fn own_reply(cfg: &crate::config::Config, id: &str, p: &crate::exec_sessions::Poll) -> String {
    let said = printed(&format_poll(id, p, MAX_OUTPUT_CHARS));
    match p.reason.as_str() {
        "terminated" => format!("{said}\n\n{}", l!("Stopped. What the command had done by then is still there; it may be half done.", "Đã dừng lệnh này. Những gì nó đã làm vẫn còn, có thể mới xong một nửa.")),
        "max_runtime" => {
            let secs = cfg.tools.exec.max_runtime;
            let time = if secs >= 120 { l!(format!("{} minutes", secs / 60), format!("{} phút", secs / 60)) } else { l!(format!("{secs} seconds"), format!("{secs} giây")) };
            format!("{said}\n\n{}", l!(
                format!("PUNI ended this command after {time}, the longest time the settings give a command. What it had done by then is still there; it may be half done. To give commands more time, change `tools.exec.maxRuntime` in config.json (in seconds, 0 for no limit), then type `/restart`."),
                format!("PUNI đã dừng lệnh này sau {time}, vì cài đặt chỉ cho một lệnh chạy lâu đến thế. Những gì nó đã làm vẫn còn, có thể mới xong một nửa. Muốn cho lệnh chạy lâu hơn, hãy sửa `tools.exec.maxRuntime` trong config.json (tính bằng giây, 0 là không giới hạn) rồi gõ `/restart`.")
            ))
        }
        _ => said,
    }
}

/// A goal's status ("active" | "blocked" | "complete") in Vietnamese.
fn goal_status_vi(status: &str) -> &str {
    match status {
        "active" => "đang làm",
        "blocked" => "bị chặn",
        "complete" => "đã xong",
        other => other,
    }
}

fn arg_of<'a>(text: &'a str, cmd: &str) -> Option<&'a str> {
    let rest = text.strip_prefix(cmd)?;
    if rest.is_empty() || rest.starts_with(char::is_whitespace) {
        Some(rest.trim())
    } else {
        None
    }
}

fn oauth_name(arg: &str) -> Option<&'static str> {
    let first = arg.split_whitespace().next().unwrap_or("");
    match first.to_lowercase().replace('-', "_").as_str() {
        "copilot" | "github_copilot" | "github" => Some("github_copilot"),
        "codex" | "openai_codex" => Some("openai_codex"),
        "chatgpt" | "chatgpt_plan" | "openai" => Some("chatgpt"),
        "aizen" => Some("aizen"),
        _ => None,
    }
}

const LOGIN_USAGE: &str = "Usage: `/login chatgpt|codex|copilot|aizen`.  \n\
- `chatgpt`: Sign in with ChatGPT (OpenAI's supported way to use your ChatGPT plan in other apps); then pick provider `chatgpt`.  \n\
- `codex`: the ChatGPT backend Codex CLI uses (`/login codex device` when the browser cannot come back here); models like `openai-codex/gpt-5.5`.  \n\
- `copilot`: GitHub Copilot; models like `github-copilot/gpt-4.1`.  \n\
- `aizen`: pair with the Aizen gateway; provider `aizen`.  \n\
Claude and Google subscriptions are used through their own CLIs: see `/agents`.";

const LOGIN_USAGE_VI: &str = "Cách dùng: `/login chatgpt|codex|copilot|aizen`.  \n\
- `chatgpt`: đăng nhập bằng ChatGPT (cách OpenAI cho phép dùng gói ChatGPT của bạn trong app khác); sau đó chọn nhà cung cấp `chatgpt`.  \n\
- `codex`: dùng ChatGPT qua đường của Codex CLI (gõ `/login codex device` nếu trình duyệt không quay lại được đây); model dạng `openai-codex/gpt-5.5`.  \n\
- `copilot`: GitHub Copilot; model dạng `github-copilot/gpt-4.1`.  \n\
- `aizen`: ghép đôi với cổng Aizen; nhà cung cấp `aizen`.  \n\
Gói Claude và Google dùng qua CLI riêng của họ: xem `/agents`.";

fn label_suffix(name: &str) -> String {
    let l = crate::oauth::account_label(name);
    if l.is_empty() {
        String::new()
    } else {
        format!(" ({l})")
    }
}

/// Opens a web address in the default browser, and nothing else: it may come
/// from a server, and Windows would start a program by it just as well.
pub fn open_url(url: &str) {
    let Some(url) = crate::mcp_oauth::web_address(url) else {
        eprintln!("not opened, no web address: {:?}", url.chars().take(200).collect::<String>());
        return;
    };
    let mut cmd = std::process::Command::new("rundll32");
    cmd.args(["url.dll,FileProtocolHandler", url.as_str()]);
    let _ = crate::proc::hide_std(&mut cmd).spawn();
}

fn workspace(cfg: &crate::config::Config) -> PathBuf {
    PathBuf::from(&cfg.agents.defaults.workspace)
}

fn prompt_command(ws: &Path, file: &str, template: &str, cmd: &str, arg: &str) -> String {
    let path = ws.join("prompts").join(file);
    if arg == "init" {
        if path.exists() && std::fs::read_to_string(&path).is_ok_and(|s| !s.trim().is_empty()) {
            return l!(format!("`{}` already exists. Edit it, or empty it to go back to the default.", path.display()), format!("`{}` đã có sẵn. Sửa nó, hoặc xoá hết nội dung để quay về bản mặc định.", path.display()));
        }
        let text = crate::templates::builtin_source(template).unwrap_or_default();
        let _ = std::fs::create_dir_all(path.parent().unwrap_or(ws));
        return match std::fs::write(&path, text) {
            Ok(()) => l!(format!("Created `{}`. Edit it in any text editor; empty it to use the default again.", path.display()), format!("Đã tạo `{}`. Sửa bằng trình soạn thảo bất kỳ; xoá hết nội dung để dùng lại bản mặc định.", path.display())),
            Err(e) => l!(format!("Could not create `{}`: {e}", path.display()), format!("Không tạo được `{}`: {e}", path.display())),
        };
    }
    if crate::templates::workspace_override(ws, file).is_some() {
        l!(format!("Using the workspace prompt `{}`. Empty or delete it to use the default.", path.display()), format!("Đang dùng lời nhắc riêng `{}`. Xoá nội dung hoặc xoá file để dùng bản mặc định.", path.display()))
    } else {
        l!(format!("Using the built-in prompt. Run `{cmd} init` to create an editable copy at `{}`.", path.display()), format!("Đang dùng lời nhắc có sẵn. Gõ `{cmd} init` để tạo một bản sửa được tại `{}`.", path.display()))
    }
}

/// How long `/new` waits for the turn it has stopped.
const WIND_DOWN: Duration = Duration::from_secs(2);

/// Ends a conversation: `/new`, a temporary chat that is left, a chat that is
/// deleted. Its turn and its helpers stop, what the user still had in the queue
/// goes with it, and commands that run on say nothing here any more; nothing is
/// left that could start a turn, or speak up in the conversation that follows.
/// `chat_id` is the bus chat id (the session key for channel sessions).
/// `wait`: at most how long the stopped turn may take to write down its end.
/// Where nothing is kept that is of no interest, and the GUI does not wait.
pub(crate) async fn end_conversation(state: &AppState, chat_id: &str, session_key: &str, wait: Duration) {
    // First the queue: a stopped turn starts the next one with it.
    crate::agent::drop_queue(state, chat_id);
    crate::coding::commands::drop_in(session_key);
    crate::context::stop_summing(state, session_key);
    let turn = state.active_turns.read().await.get(chat_id).map(|a| a.turn_id.clone());
    end_turn(state, chat_id).await;
    // What the user runs himself goes on behind `/new`, where he still sees it and can
    // stop it; not in a chat that is gone.
    if wait.is_zero() {
        stop_own(chat_id);
    }
    if let Some(id) = turn {
        let until = tokio::time::Instant::now() + wait;
        while tokio::time::Instant::now() < until && state.active_turns.read().await.get(chat_id).is_some_and(|a| a.turn_id == id) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
    state.exec_sessions.set_report(session_key, crate::exec_sessions::Report::Drop).await;
    state.subagents.cancel_session(state, session_key).await;
    state.take_notes(session_key);
    state.left_checks.lock().unwrap().remove(session_key);
    crate::tools::file_state::forget(session_key);
    // "Ask before each change" belonged to a plan that is gone now.
    crate::plan_mode::end_asking(state, session_key);
}

/// The user takes a message back that he sent at `at_ms`, to send another one in
/// its place (`sessions::truncate_from`): commands and helpers begun since then
/// belong to it, and nobody waits for them any more. Those of messages that are
/// still there go on and report.
pub(crate) async fn forget_work_since(state: &AppState, session_key: &str, at_ms: i64) {
    let gone = state.exec_sessions.drop_since(session_key, at_ms).await;
    crate::agent::forget_left_checks(state, session_key, &gone);
    state.subagents.cancel_since(state, session_key, at_ms).await;
    state.drop_notes_since(session_key, at_ms);
}

/// `/new`: stop the reply, keep what was said in the memory journal, then
/// clear the session. `chat_id` as in [`end_conversation`]. `Err`: it could not be
/// cleared, and goes on with all that was said; and why, for the owner.
pub async fn reset_session(state: &Arc<AppState>, chat_id: &str, session_key: &str, is_temp: bool) -> Result<(), String> {
    let session_key = session_key.to_string();
    end_conversation(state, chat_id, &session_key, WIND_DOWN).await;
    if is_temp {
        if let Some(tc) = state.temporary_chats.write().await.get_mut(chat_id) {
            tc.model_messages.clear();
            tc.archive = Default::default();
            tc.thread_events.clear();
        }
        crate::coding::approval::forget(state, &session_key);
    } else {
        let left = crate::memory::leaving(state, &session_key);
        let cleared = state.db.lock().unwrap().start_over(&session_key, |m| {
            // A new conversation starts without the plan, the permissions and
            // the sessions of other agents of the old one, and no more is added
            // to it of the conversation in another CLI it once came from.
            for k in ["archived_summary", "archived_upto", "archived_at_ms", "goal", "todos", "approved_tools", "plan_file", "plan_told", "imported_from"] {
                m.remove(k);
            }
            m.retain(|k, _| !k.starts_with("cli_session_"));
        });
        cleared.map_err(|e| crate::sessions::not_saved(&say!("The conversation could not be cleared, so it goes on as it was", "Chưa xoá được cuộc trò chuyện cũ nên nó vẫn còn nguyên"), e))?;
        // Keep what was said: a record for the journal, and what is worth remembering.
        if let Some(chat) = left {
            tokio::spawn(crate::memory::keep(state.clone(), chat));
        }
    }
    crate::goals::publish(state, chat_id, None).await;
    state.send_to_chat(chat_id, &json!({ "event": "history_invalidated", "chat_id": chat_id })).await;
    state.broadcast_all(&json!({ "event": "sessions_changed" })).await;
    Ok(())
}

/// `/memory [undo|search|history|stats]`: what is remembered, vault queries, and taking back the last change.
fn memory_command(ws: &Path, arg: &str) -> String {
    if arg == "undo" {
        // Headings come with the first entry of a file; nobody remembers them.
        let said = |lines: &[String]| lines.iter().filter(|l| !l.trim_start().starts_with('#')).map(|l| l.trim().trim_start_matches(['-', '*', '+', ' ']).to_string()).collect::<Vec<_>>().join("; ");
        return match crate::memory::MemoryStore::new(ws).undo() {
            Ok(None) if crate::memory::MemoryStore::new(ws).list_versions().is_empty() => l!("There is no change to memory to take back.", "Chưa có lần ghi nhớ nào để hoàn tác.").into(),
            Ok(None) => l!(
                "There is no change to memory left to take back. Older versions can be restored whole: `/dream-log` lists them, `/dream-restore <id>` restores one.",
                "Không còn lần ghi nhớ nào để hoàn tác. Các bản cũ hơn có thể khôi phục nguyên bản: gõ `/dream-log` để xem, `/dream-restore <mã>` để khôi phục."
            )
            .into(),
            Ok(Some(u)) => {
                let (gone, back) = (said(&u.gone), said(&u.back));
                let mut out = vec![match u.target {
                    None => l!("Took back the restore: memory is as it was before it.", "Đã hoàn tác lần khôi phục: trí nhớ trở lại như trước đó.").into(),
                    Some(t) if u.gone.is_empty() && u.back.is_empty() => l!(
                        format!("Nothing was left to take back of the last change to `{}`: the file reads without it already. `/memory undo` again takes back the one before.", t.file()),
                        format!("Lần ghi gần nhất vào `{}` không còn trong file nên không có gì thay đổi. Gõ `/memory undo` lần nữa để bỏ lần ghi trước đó.", t.file())
                    ),
                    Some(t) => l!(format!("Took back the last change to `{}`.", t.file()), format!("Đã hoàn tác lần ghi gần nhất vào `{}`.", t.file())),
                }];
                if !gone.is_empty() {
                    out.push(l!(format!("No longer remembered: {gone}"), format!("Không nhớ nữa: {gone}")));
                }
                if !back.is_empty() {
                    out.push(l!(format!("Remembered again: {back}"), format!("Nhớ lại: {back}")));
                }
                out.join("  \n")
            }
            Err(e) => l!(format!("Could not take it back: {e}"), format!("Không hoàn tác được: {e}")),
        };
    }
    if let Some(reply) = crate::memory::vault::slash_subcommand(ws, arg, vi()) {
        return reply;
    }
    if !arg.is_empty() {
        return l!(
            "Usage: `/memory` shows what is remembered, `/memory undo` takes back the last change, `/memory search <query>` searches the vault, `/memory history [query]` shows history, `/memory stats` shows vault stats.",
            "Cách dùng: `/memory` để xem những điều đã nhớ, `/memory undo` để bỏ lần ghi gần nhất, `/memory search <từ khoá>` (`tìm`) để tìm trong vault, `/memory history [từ khoá]` (`lịch sử`) để xem lịch sử, `/memory stats` (`thống kê`) để xem thống kê."
        )
        .into();
    }
    let mut out = Vec::new();
    for (target, size, entries) in crate::memory::overview(ws) {
        let about = match target {
            crate::memory::Target::User => l!("About you", "Về bạn"),
            crate::memory::Target::Memory => l!("About this computer and your work", "Về máy này và công việc"),
        };
        let (path, limit) = (target.path(ws), target.limit());
        let used = if entries.is_ok() { format!("{}%, ", size * 100 / limit) } else { String::new() };
        out.push(format!("**{about}** ({used}`{}`)", path.display()));
        out.push(match entries {
            Ok(list) if list.is_empty() => l!("Nothing yet.", "Chưa có gì.").into(),
            Ok(list) => list.iter().map(|e| format!("- {e}")).collect::<Vec<_>>().join("\n"),
            Err(e) => e,
        });
        if size > limit {
            let seen = if crate::memory::shown_whole(target, size) {
                l!("PUNI still reads all of it", "PUNI vẫn đọc hết")
            } else {
                l!("PUNI sees only its beginning and its end in a chat", "khi trò chuyện PUNI chỉ thấy phần đầu và phần cuối")
            };
            out.push(l!(
                format!("This file has {size} characters, more than the {limit} it is meant for: {seen}, and can add something only when it shortens something else. It is not tidied unless you ask for it, for example: \"Tidy up your memory\"."),
                format!("File này có {size} ký tự, nhiều hơn mức {limit}: {seen}, và chỉ ghi thêm được khi rút gọn chỗ khác. PUNI không tự dọn file này; khi muốn dọn, bạn chỉ cần nhắn \"Dọn gọn trí nhớ giúp mình\".")
            ));
        }
    }
    out.push(l!("`/memory undo` takes back the last change. Both files are plain text and can be edited by hand.", "Gõ `/memory undo` để bỏ lần ghi gần nhất. Hai file này là văn bản thường, bạn có thể sửa bằng tay.").into());
    let footer = crate::memory::vault::format_overview_footer(ws, vi());
    if !footer.is_empty() {
        out.push(footer);
    }
    out.join("\n\n")
}

/// The answer to `/dream`.
fn dream_reply(res: &Value) -> String {
    let n = |k: &str| res.get(k).and_then(Value::as_u64).unwrap_or(0);
    let (added, replaced, removed, steps, skipped, read, left) = (n("added"), n("replaced"), n("removed"), n("steps"), n("skipped"), n("read"), n("left"));
    if res.get("had_input").and_then(Value::as_bool) == Some(false) {
        return l!("There is nothing new in the journal.", "Nhật ký chưa có gì mới để gom.").into();
    }
    let mut out = Vec::new();
    if let Some(e) = res.get("error").and_then(Value::as_str) {
        out.push(l!(format!("Dream stopped: {e}"), format!("Gom trí nhớ bị dừng: {e}")));
    }
    if res.get("changed").and_then(Value::as_bool) == Some(true) {
        let back = if steps > 1 {
            l!(format!("`/memory undo` takes it back one step at a time, {steps} steps in all"), format!("`/memory undo` để hoàn tác từng bước, tất cả {steps} bước"))
        } else {
            l!("`/memory undo` takes it back", "`/memory undo` để hoàn tác").into()
        };
        out.push(l!(
            format!("Read {read} journal records: {added} entries added, {replaced} changed, {removed} removed. `/memory` shows the result, {back}."),
            format!("Đã đọc {read} mục nhật ký: thêm {added} điều, sửa {replaced}, bỏ {removed}. Gõ `/memory` để xem, {back}.")
        ));
    } else if read > 0 {
        out.push(l!(format!("Read {read} journal records: memory has everything that matters already."), format!("Đã đọc {read} mục nhật ký: những gì đáng nhớ đều đã có.")));
    }
    if skipped > 0 {
        out.push(l!(format!("{skipped} proposed changes did not fit and were left out."), format!("Đã bỏ qua {skipped} đề xuất không hợp lệ.")));
    }
    if left > 0 {
        out.push(l!(format!("{left} records are left for the next run."), format!("Còn {left} mục để lần sau.")));
    }
    out.join("  \n")
}

/// `/pairing [list | approve <code> | deny <code> | revoke <channel> <id>]`.
/// `by`: the channel and the id of somebody who asks from his private chat;
/// `None` is the owner in the app.
pub async fn pairing_command(state: &AppState, arg: &str, by: Option<(&str, &str)>) -> String {
    let mut parts = arg.split_whitespace();
    let sub = parts.next().unwrap_or("list");
    let a1 = parts.next().unwrap_or("");
    let a2 = parts.next().unwrap_or("");
    let reply = match sub {
        // Nobody lets himself in.
        "approve" if by.is_some_and(|(channel, id)| crate::pairing::is_for(a1, channel, id)) => l!(
            "That is your own code: PUNI's owner approves it in the PUNI app.",
            "Đây là mã của chính bạn: chủ của PUNI sẽ duyệt nó trong app PUNI."
        )
        .into(),
        "approve" | "deny" if !a1.is_empty() => {
            let r = if sub == "approve" { crate::pairing::approve_code(a1) } else { crate::pairing::deny_code(a1) };
            state.broadcast_all(&json!({ "event": "pairing_changed" })).await;
            match r {
                Ok(_) => l!(
                    format!("Pairing code `{}` {}.", a1.to_uppercase(), if sub == "approve" { "approved" } else { "denied" }),
                    format!("Đã {} mã ghép đôi `{}`.", if sub == "approve" { "duyệt" } else { "từ chối" }, a1.to_uppercase())
                ),
                Err((_, e)) => e,
            }
        }
        "revoke" if !a1.is_empty() && !a2.is_empty() => {
            if crate::pairing::revoke(a1, a2) {
                state.broadcast_all(&json!({ "event": "pairing_changed" })).await;
                l!(format!("Revoked `{a1}:{a2}`."), format!("Đã thu hồi quyền của `{a1}:{a2}`."))
            } else {
                l!(format!("`{a1}:{a2}` was not approved."), format!("`{a1}:{a2}` chưa từng được duyệt."))
            }
        }
        "list" | "" => {
            let pending = crate::pairing::list_payload();
            let reqs: Vec<String> = pending
                .get("requests")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .map(|r| {
                            format!(
                                "`{}` {} {}:{}",
                                r.get("code").and_then(Value::as_str).unwrap_or(""),
                                l!("from", "từ"),
                                r.get("channel").and_then(Value::as_str).unwrap_or(""),
                                r.get("sender_id").and_then(Value::as_str).unwrap_or("")
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            let approved: Vec<String> = crate::pairing::approved_list().into_iter().map(|(c, i)| format!("{c}:{i}")).collect();
            let none = l!("none", "chưa có");
            format!(
                "{}: {}  \n{}: {}",
                l!("Pending", "Đang chờ duyệt"),
                if reqs.is_empty() { none.into() } else { reqs.join(", ") },
                l!("Approved", "Đã duyệt"),
                if approved.is_empty() { none.into() } else { approved.join(", ") }
            )
        }
        _ => l!("Usage: `/pairing [list | approve <code> | deny <code> | revoke <channel> <id>]`", "Cách dùng: `/pairing [list | approve <mã> | deny <mã> | revoke <kênh> <id>]`").into(),
    };
    reply
}

/// Built-in commands that turn into a prompt for the agent.
fn builtin_prompt(trimmed: &str) -> Option<String> {
    if trimmed == "/init" {
        return Some(INIT_PROMPT.to_string());
    }
    if let Some(focus) = arg_of(trimmed, "/review") {
        let focus = if focus.is_empty() { String::new() } else { format!("\n\nFocus especially on: {focus}") };
        return Some(format!("{REVIEW_PROMPT}{focus}"));
    }
    if let Some(arg) = arg_of(trimmed, "/theme") {
        return Some(crate::theme::agent_prompt(arg));
    }
    if let Some(arg) = arg_of(trimmed, "/crew") {
        if let Some((mode, task)) = crate::crew::is_ai_subcommand(arg) {
            let clis = crate::crew::detect_clis();
            return Some(crate::crew::mission_prompt(mode, &task, &clis, vi()));
        }
    }
    None
}

const INIT_PROMPT: &str = "Study this project and write (or update) AGENTS.md at the repository root: the instructions a coding agent needs to work here.\n\n\
Find out, by reading the files (build manifests, CI config, README, existing AGENTS.md/CLAUDE.md/GEMINI.md, .cursorrules, .github/copilot-instructions.md):\n\
- what the project is and how the code is laid out (the main folders and entry points, briefly);\n\
- the exact commands to build, run, lint, type-check and test, including how to run a single test;\n\
- code style and conventions that differ from the language defaults;\n\
- anything an agent is likely to get wrong (generated files, slow steps, required environment).\n\n\
Keep it short and specific to this repository (under about 150 lines), no generic advice. If AGENTS.md exists, improve it instead of replacing what is still true. Verify every command you list by reading the config that defines it. Then tell me what you wrote.";

const REVIEW_PROMPT: &str = "Review the uncommitted changes in this repository (use the git tool: status, then diff for unstaged and staged changes; read surrounding code where needed).\n\n\
Look for real problems: bugs, missing edge cases and error handling, callers that were not updated, broken tests, security issues (injection, secrets, unsafe paths), and obvious performance traps. Confirm each suspicion by reading the code before you report it.\n\n\
Report findings ranked by severity, each with `path:line`, the concrete failure scenario and a suggested fix. Skip style nits. Do not edit files. End with a one-line verdict.";

/// The last `/import` list of each chat, so `/import <n>` can pick from it.
static IMPORT_LISTS: std::sync::Mutex<Option<std::collections::HashMap<String, Vec<crate::coding::foreign::ForeignSession>>>> = std::sync::Mutex::new(None);

async fn import_command(state: &Arc<AppState>, chat_id: &str, session_key: &str, arg: &str) -> String {
    use crate::coding::foreign;
    let arg = arg.trim();
    let names = || foreign::SOURCES.iter().map(|(id, _)| format!("`{id}`")).collect::<Vec<_>>().join(", ");
    // This chat, brought up to date with the conversation it was imported from.
    if matches!(arg.to_lowercase().as_str(), "sync" | "đồng bộ" | "dong bo") {
        if !foreign::is_imported(state, session_key) {
            return l!("This chat was not imported from another CLI. `/import` lists the conversations that can be.", "Chat này không được nhập từ CLI khác. Gõ `/import` để xem các cuộc trò chuyện nhập được.").into();
        }
        // A sync leaves a chat at work alone: "up to date" would not be true.
        if crate::sessions::is_running(state, chat_id).await {
            return l!("PUNI is still working in this chat. Run `/import sync` again once it has finished.", "PUNI vẫn đang làm việc trong chat này. Gõ lại `/import sync` khi xong nhé.").into();
        }
        return match foreign::sync_chat(state, session_key).await {
            Ok(0) => l!("This chat is up to date with its source.", "Chat này đã khớp với bản gốc.").into(),
            Ok(n) => l!(format!("Synced: {n} new messages."), format!("Đã đồng bộ: thêm {n} tin nhắn.")),
            Err(e) => l!(format!("Sync failed: {e}"), format!("Đồng bộ không được: {e}")),
        };
    }
    if let Ok(n) = arg.parse::<usize>() {
        let picked = IMPORT_LISTS.lock().unwrap().as_ref().and_then(|m| m.get(chat_id)).and_then(|l| l.get(n.wrapping_sub(1)).cloned());
        let Some(session) = picked else {
            return l!("Run `/import` first, then `/import <number>` from that list.", "Gõ `/import` trước, rồi `/import <số>` theo danh sách đó.").into();
        };
        let name = if session.title.is_empty() { l!("the conversation", "cuộc trò chuyện").to_string() } else { session.title.clone() };
        return match foreign::import(state, &session).await {
            Ok(done) if done.existed => l!(
                format!("**{name}** from {} was imported before: that chat is now up to date ({} new messages).", session.source_label(), done.added),
                format!("**{name}** từ {} đã được nhập trước đó: chat ấy giờ đã đồng bộ (thêm {} tin nhắn).", session.source_label(), done.added)
            ),
            Ok(_) => l!(
                format!("Imported **{name}** from {} as a new chat in the sidebar. Open it to continue the conversation here.", session.source_label()),
                format!("Đã nhập **{name}** từ {} thành một chat mới ở thanh bên. Mở nó để trò chuyện tiếp ở đây.", session.source_label())
            ),
            Err(e) => l!(format!("Import failed: {e}"), format!("Nhập không được: {e}")),
        };
    }
    let scope = state.resolve_session_scope(session_key, chat_id).await;
    // `/import all`: every folder; `/import minimax`: that CLI, every folder.
    let source = foreign::source_id(arg);
    if !arg.is_empty() && !arg.eq_ignore_ascii_case("all") && source.is_none() {
        return l!(
            format!("Unknown source `{arg}`. Sources: {}.", names()),
            format!("Không có nguồn `{arg}`. Các nguồn: {}.", names())
        );
    }
    let all = !arg.is_empty();
    let project = scope.project_path.clone();
    let list = tokio::task::spawn_blocking(move || foreign::list_from(if all { None } else { Some(project.as_str()) }, source, 15)).await.unwrap_or_default();
    if list.is_empty() {
        return match source {
            Some(src) => l!(format!("No {} conversations were found on this computer.", foreign::source_label(src)), format!("Không tìm thấy cuộc trò chuyện {} nào trên máy này.", foreign::source_label(src))),
            None if all => l!(format!("No conversations of other coding CLIs were found ({}).", names()), format!("Không tìm thấy cuộc trò chuyện nào của CLI lập trình khác ({}).", names())),
            None => l!(
                format!("No conversations of other coding CLIs were recorded in `{}`. `/import all` lists those of every folder, `/import minimax` (or another source: {}) those of one CLI.", scope.project_path, names()),
                format!("Chưa có cuộc trò chuyện nào của CLI khác trong `{}`. Gõ `/import all` để xem của mọi thư mục, `/import minimax` (hoặc nguồn khác: {}) để xem của một CLI.", scope.project_path, names())
            ),
        };
    }
    let where_ = if all { String::new() } else { format!(" {} `{}`", l!("in", "trong"), scope.project_path) };
    let mut lines = vec![l!(format!("Conversations from other coding CLIs{where_}:"), format!("Cuộc trò chuyện từ các CLI lập trình khác{where_}:"))];
    for (i, s) in list.iter().enumerate() {
        let when = chrono::DateTime::from_timestamp_millis(s.modified_ms).map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default();
        let title = if s.title.is_empty() { l!("(untitled)", "(chưa đặt tên)") } else { s.title.as_str() };
        let done = if foreign::imported_chat(s).is_some() { l!(" · imported", " · đã nhập") } else { "" };
        lines.push(format!("{}. {} · {} · {} {} · {}{}{done}", i + 1, s.source_label(), when, s.turns, l!("turns", "lượt"), title, if all { format!(" (`{}`)", s.cwd) } else { String::new() }));
    }
    lines.push(l!("Use `/import <number>` to bring one in as a new chat (one imported before is synced instead).", "Gõ `/import <số>` để đưa một cuộc vào thành chat mới (cuộc đã nhập thì được đồng bộ).").into());
    IMPORT_LISTS.lock().unwrap().get_or_insert_with(Default::default).insert(chat_id.to_string(), list);
    lines.join("  \n")
}

async fn agents_command() -> String {
    let list = tokio::task::spawn_blocking(|| {
        crate::coding::cli_agents::forget_cache();
        crate::coding::cli_agents::detect_cached()
    })
    .await
    .unwrap_or_default();
    let mut lines = vec![l!("Coding CLIs the agent can hand tasks to (tool `coding_agent`), each with its own sign-in:", "Các CLI lập trình mà PUNI có thể giao việc (tool `coding_agent`), mỗi cái đăng nhập riêng:").to_string()];
    for s in &list {
        let agent = crate::coding::cli_agents::find_agent(s.id);
        let line = match (&s.path, s.signed_in) {
            (None, _) => format!(
                "- **{}**: {}{}",
                s.label,
                l!("not installed", "chưa cài"),
                agent.and_then(|a| a.npm).map(|p| format!(" (`npm install -g {p}`)")).unwrap_or_default()
            ),
            (Some(_), Some(true)) => format!("- **{}** {}: {}{}", s.label, s.version, l!("signed in", "đã đăng nhập"), if s.account.is_empty() { String::new() } else { format!(" ({})", s.account) }),
            (Some(_), Some(false)) => format!("- **{}** {}: {} `{}`", s.label, s.version, l!("not signed in; run", "chưa đăng nhập; chạy"), agent.map(|a| a.login).unwrap_or("")),
            (Some(_), None) => format!("- **{}** {}: {}{}", s.label, s.version, l!("installed", "đã cài"), if s.account.is_empty() { String::new() } else { format!(" ({})", s.account) }),
        };
        lines.push(line);
    }
    lines.push(l!("Settings → Coding shows the same list with sign-in and install buttons.", "Cài đặt → Lập trình có cùng danh sách, kèm nút đăng nhập và cài đặt.").into());
    lines.join("  \n")
}

async fn handle_command(state: &Arc<AppState>, input: &UserInput, trimmed: &str) -> Option<String> {
    let chat_id = input.chat_id.as_str();
    let session_key = local_session_key(chat_id);
    let is_temp = state.temporary_chats.read().await.contains_key(chat_id);

    if let Some(arg) = arg_of(trimmed, "/import") {
        return Some(import_command(state, chat_id, &session_key, arg).await);
    }

    if trimmed == "/agents" {
        return Some(agents_command().await);
    }

    if let Some(arg) = arg_of(trimmed, "/crew") {
        if crate::crew::is_ai_subcommand(arg).is_some() {
            return None;
        }
        let cfg = state.config.read().await.clone();
        let scope = state.resolve_session_scope(&session_key, chat_id).await;
        return Some(crate::crew::slash_command(state, &cfg, Path::new(&scope.project_path), arg, vi()).await);
    }

    if trimmed == "/commands" {
        let scope = state.resolve_session_scope(&session_key, chat_id).await;
        let project = scope.project_path.clone();
        let list = tokio::task::spawn_blocking(move || crate::coding::commands::list(Path::new(&project))).await.unwrap_or_default();
        if list.is_empty() {
            return Some(l!("No custom commands yet. Put Markdown prompts in `.punibot/commands/` (or `.claude/commands/`) of the project, or in `commands/` of the data folder; `git/commit.md` becomes `/git:commit`. `$ARGUMENTS`, `$1`…`$9`, `@file` and !`command` are filled in when you run it.", "Chưa có lệnh tự tạo nào. Đặt các file lời nhắc Markdown vào `.punibot/commands/` (hoặc `.claude/commands/`) của dự án, hoặc `commands/` trong thư mục dữ liệu; file `git/commit.md` thành lệnh `/git:commit`. Khi chạy, `$ARGUMENTS`, `$1`…`$9`, `@file` và !`lệnh` được thay bằng nội dung thật.").into());
        }
        let lines: Vec<String> = list
            .iter()
            .map(|c| format!("`/{}`{}: {} ({}, `{}`)", c.name, if c.argument_hint.is_empty() { String::new() } else { format!(" {}", c.argument_hint) }, c.description, c.scope, c.path.display()))
            .collect();
        return Some(lines.join("  \n"));
    }

    if let Some(arg) = arg_of(trimmed, "/rewind") {
        let list = crate::coding::checkpoint::list(&session_key);
        if list.is_empty() {
            return Some(l!("No checkpoints in this chat yet: they are made when the agent edits files with its file tools (shell commands are not tracked).", "Chat này chưa có bản lưu nào: bản lưu được tạo khi agent sửa file bằng tool sửa file (lệnh shell thì không được lưu).").into());
        }
        if let Ok(n) = arg.parse::<usize>() {
            return Some(match crate::coding::checkpoint::rewind(&session_key, n.wrapping_sub(1)) {
                Ok(files) => {
                    let list = files.iter().map(|f| format!("- `{f}`")).collect::<Vec<_>>().join("  \n");
                    let k = files.len();
                    l!(
                        format!("Restored {k} file(s) to how they were before checkpoint {n}:  \n{list}  \nThe state just before this rewind is checkpoint 1 now, so `/rewind 1` undoes it. The conversation itself is unchanged."),
                        format!("Đã trả {k} file về như trước bản lưu {n}:  \n{list}  \nTrạng thái ngay trước lần này giờ là bản lưu 1, nên `/rewind 1` sẽ hoàn tác. Nội dung chat không đổi.")
                    )
                }
                Err(e) => l!(format!("Rewind failed: {e}"), format!("Không quay lại được: {e}")),
            });
        }
        let mut lines = vec![l!("Checkpoints of this chat, newest first. `/rewind <number>` restores the files changed since then:", "Các bản lưu của chat này, mới nhất trước. `/rewind <số>` trả các file đã sửa từ lúc đó về như cũ:").to_string()];
        for (i, cp) in list.iter().take(15).enumerate() {
            let when = chrono::DateTime::from_timestamp_millis(cp.manifest.created_ms).map(|d| d.with_timezone(&chrono::Local).format("%m-%d %H:%M").to_string()).unwrap_or_default();
            let prompt = crate::sessions::short_name(&cp.manifest.prompt, 60);
            lines.push(format!("{}. {when} · {} {} · {}", i + 1, cp.manifest.files.len(), l!("file(s)", "file"), if prompt.is_empty() { l!("(no prompt)", "(không có lời nhắn)").into() } else { prompt }));
        }
        return Some(lines.join("  \n"));
    }

    if trimmed == "/todos" {
        let items = crate::coding::todo::read(state, &session_key);
        if items.is_empty() {
            return Some(l!("This chat has no task list.", "Chat này chưa có danh sách việc.").into());
        }
        let lines: Vec<String> = items
            .iter()
            .map(|t| format!("- [{}] {}", match t.status.as_str() { "completed" => "x", "in_progress" => ">", _ => " " }, t.content))
            .collect();
        return Some(lines.join("\n"));
    }

    if trimmed == "/stop" {
        let stopped = stop_turn(state, chat_id).await;
        return Some(if stopped { l!("Stopped.", "Đã dừng.") } else { l!("Nothing is running.", "Không có gì đang chạy.") }.into());
    }

    if trimmed == "/new" {
        return Some(reset_session(state, chat_id, &session_key, is_temp).await.err().unwrap_or_default());
    }

    if let Some(arg) = arg_of(trimmed, "/memory") {
        let cfg = state.config.read().await.clone();
        return Some(memory_command(&workspace(&cfg), arg));
    }

    if let Some(arg) = arg_of(trimmed, "/rules") {
        let cfg = state.config.read().await.clone();
        // The rules of the project this chat works in hold as well.
        let scope = state.resolve_session_scope(&session_key, chat_id).await;
        return Some(crate::rules::slash_command(&cfg, std::path::Path::new(&scope.project_path), &session_key, arg, vi()));
    }

    if trimmed == "/dream" {
        return Some(dream_reply(&crate::memory::run_dream(state).await));
    }

    if trimmed == "/dream-log" {
        let cfg = state.config.read().await.clone();
        let store = crate::memory::MemoryStore::new(&cfg.agents.defaults.workspace);
        let versions = store.list_versions();
        if versions.is_empty() {
            return Some(l!("No memory versions yet. A version is saved every time memory changes.", "Chưa có bản trí nhớ nào. Mỗi lần trí nhớ thay đổi sẽ lưu một bản.").into());
        }
        let lines: Vec<String> = versions
            .iter()
            .take(15)
            .map(|v| {
                let why = match v.reason.as_str() {
                    // "edit" and "compact" are from older versions of PUNI.
                    "memory tool" | "edit" => l!("saved during an answer", "PUNI ghi khi trả lời").into(),
                    "chat" => l!("learned from a chat", "học từ một cuộc trò chuyện").into(),
                    "compact" => l!("saved when a chat was summed up", "PUNI ghi khi tóm tắt một cuộc trò chuyện").into(),
                    "dream" => l!("dream", "gom nhật ký").into(),
                    "undo" => l!("before an undo", "trước khi hoàn tác").into(),
                    "" => l!("change", "thay đổi").into(),
                    other => match other.strip_prefix("before restore of ") {
                        Some(id) => l!(format!("before `{id}` was restored"), format!("trước khi khôi phục `{id}`")),
                        None => other.to_string(),
                    },
                };
                format!("`{}`: {why}{} (MEMORY.md {} {})", v.id, v.file.map(|f| format!(", {}", f.file())).unwrap_or_default(), v.memory_chars, l!("chars", "ký tự"))
            })
            .collect();
        let list = lines.join("  \n");
        return Some(l!(
            format!("Memory versions (newest first), before each change:  \n{list}  \nRestore with `/dream-restore <id>`."),
            format!("Các bản trí nhớ (mới nhất trước), lưu trước mỗi lần thay đổi:  \n{list}  \nKhôi phục bằng `/dream-restore <mã>`.")
        ));
    }

    if let Some(arg) = arg_of(trimmed, "/dream-restore") {
        if arg.is_empty() {
            return Some(l!("Usage: `/dream-restore <id>` (see `/dream-log`).", "Cách dùng: `/dream-restore <mã>` (xem mã bằng `/dream-log`).").into());
        }
        let cfg = state.config.read().await.clone();
        let store = crate::memory::MemoryStore::new(&cfg.agents.defaults.workspace);
        return Some(match store.restore(arg) {
            Ok(id) => l!(format!("Restored memory from `{id}`. The previous state was saved as a new version."), format!("Đã khôi phục trí nhớ từ `{id}`. Trạng thái trước đó được lưu thành một bản mới.")),
            Err(e) => e,
        });
    }

    if let Some(arg) = arg_of(trimmed, "/dream-prompt") {
        let cfg = state.config.read().await.clone();
        return Some(prompt_command(&workspace(&cfg), "dream.md", "agent/dream.md", "/dream-prompt", arg));
    }
    if let Some(arg) = arg_of(trimmed, "/evaluator-prompt") {
        let cfg = state.config.read().await.clone();
        return Some(prompt_command(&workspace(&cfg), "evaluator.md", "agent/evaluator.md", "/evaluator-prompt", arg));
    }

    if let Some(focus) = arg_of(trimmed, "/compact") {
        let cfg = state.config.read().await.clone();
        let preset = input.model_preset.clone().or_else(|| crate::chat_model::of_chat(state, &session_key));
        let mut chain = crate::runner::model_chain_for(&cfg, preset.as_deref(), crate::effort::of_chat(state, &session_key).as_deref());
        let rt = chain.swap_remove(crate::runner::lead(&chain));
        // Asked for: keep only the end of the conversation, or nothing of a short one.
        let keep = crate::context::Keep::Tail((crate::context::input_budget(&rt) / 12).clamp(1_000, 8_000));
        // It can take minutes, and nothing else on the screen says that it runs.
        if crate::context::can_compact(state, &session_key, is_temp.then_some(chat_id), crate::context::Keep::Nothing).await {
            side_reply(state, chat_id, l!("Summing up the older messages…", "Đang tóm tắt các tin nhắn cũ…")).await;
        }
        let res = match crate::context::compact_session(state, &session_key, &rt, keep, focus).await {
            Ok(None) => crate::context::compact_session(state, &session_key, &rt, crate::context::Keep::Nothing, focus).await,
            other => other,
        };
        return Some(match res {
            Ok(Some(summary)) => l!(format!("Compacted older messages. Summary kept for the model:\n\n{summary}"), format!("Đã tóm tắt các tin nhắn cũ. Bản tóm tắt giữ lại cho model:\n\n{summary}")),
            Ok(None) => l!("Nothing to compact yet.", "Chưa có gì để tóm tắt.").into(),
            // The conversation was ended meanwhile: the next one is not told.
            Err(e) if e.is_empty() => e,
            Err(e) => l!(format!("Compaction failed: {e}"), format!("Tóm tắt không được: {e}")),
        });
    }

    if trimmed == "/cancel_goal" {
        if is_temp {
            return Some(l!("Temporary chats have no goals.", "Chat tạm thời không giao việc /goal được.").into());
        }
        let had = crate::goals::read_goal(state, &session_key).is_some();
        crate::goals::write_goal(state, &session_key, None);
        crate::goals::publish(state, chat_id, None).await;
        end_turn(state, chat_id).await;
        return Some(if had { l!("Goal cancelled.", "Đã huỷ việc đang giao.") } else { l!("This chat has no goal.", "Chat này chưa có việc nào đang giao.") }.into());
    }

    if trimmed == "/usage" {
        let u = state.db.lock().unwrap().usage_payload();
        let (tok, req, fail) = (&u["total_tokens_30d"], &u["requests_30d"], &u["failed_requests_30d"]);
        let mut lines = vec![l!(
            format!("Last 30 days: {tok} tokens in {req} requests ({fail} failed)."),
            format!("30 ngày qua: {tok} token qua {req} yêu cầu ({fail} lỗi).")
        )];
        for d in u["days"].as_array().into_iter().flatten().take(7) {
            lines.push(format!(
                "{}",
                l!(
                    "`{date}`: in {i} / out {o} / cache read {cr} / cache write {cw}, {r} requests, {f} failed",
                    "`{date}`: vào {i} / ra {o} / đọc cache {cr} / ghi cache {cw}, {r} yêu cầu, {f} lỗi"
                )
                .replace("{date}", d["date"].as_str().unwrap_or(""))
                .replace("{i}", &d["input_tokens"].to_string())
                .replace("{o}", &d["output_tokens"].to_string())
                .replace("{cr}", &d["cache_read_tokens"].to_string())
                .replace("{cw}", &d["cache_write_tokens"].to_string())
                .replace("{r}", &d["requests"].to_string())
                .replace("{f}", &d["failed_requests"].to_string())
            ));
        }
        return Some(lines.join("  \n"));
    }

    if let Some(arg) = arg_of(trimmed, "/logout") {
        return Some(match oauth_name(arg) {
            Some("chatgpt") => match crate::oauth_chatgpt::logout(&state.http).await {
                Ok(()) => l!("Signed out of ChatGPT and revoked PUNI's access.", "Đã đăng xuất ChatGPT và thu hồi quyền truy cập của PUNI.").into(),
                Err(e) => e,
            },
            Some("aizen") => {
                crate::oauth_aizen::logout(&state.http).await;
                l!("This computer is no longer paired with the Aizen gateway.", "Máy này đã huỷ ghép đôi với cổng Aizen.").into()
            }
            Some(n) if crate::oauth::logout(n) => l!(format!("Signed out of `{n}`."), format!("Đã đăng xuất `{n}`.")),
            Some(n) => l!(format!("`{n}` was not signed in."), format!("`{n}` chưa đăng nhập.")),
            None => l!("Usage: /logout chatgpt|codex|copilot|aizen", "Cách dùng: /logout chatgpt|codex|copilot|aizen").into(),
        });
    }

    if let Some(arg) = arg_of(trimmed, "/login") {
        let Some(name) = oauth_name(arg) else {
            return Some(l!(LOGIN_USAGE, LOGIN_USAGE_VI).into());
        };
        let device = arg.split_whitespace().nth(1).is_some_and(|w| w.eq_ignore_ascii_case("device"));
        let st = state.clone();
        let chat = chat_id.to_string();
        return Some(match name {
            "github_copilot" => match crate::oauth::copilot_device_start(&state.http).await {
                Ok(dc) => {
                    open_url(&dc.verification_uri);
                    let code = dc.user_code.clone();
                    let uri = dc.verification_uri.clone();
                    tokio::spawn(async move {
                        let told = match crate::oauth::copilot_device_finish(&st.http, &dc).await {
                            Ok(()) => Ok(l!("GitHub Copilot is signed in. Choose a model like `github-copilot/gpt-4.1` (provider `github_copilot`).", "Đã đăng nhập GitHub Copilot. Chọn model dạng `github-copilot/gpt-4.1` (nhà cung cấp `github_copilot`).").to_string()),
                            Err(e) => Err(l!(format!("GitHub Copilot sign-in failed: {e}"), format!("Đăng nhập GitHub Copilot không được: {e}"))),
                        };
                        sign_in_ended(&st, &chat, told).await;
                    });
                    l!(format!("Open {uri} and enter the code **{code}**. I'll tell you when it's done."), format!("Mở {uri} và nhập mã **{code}**. Xong tôi sẽ báo."))
                }
                Err(e) => l!(format!("Could not start the GitHub sign-in: {e}"), format!("Không bắt đầu được đăng nhập GitHub: {e}")),
            },
            "openai_codex" if device => match crate::oauth::codex_device_start(&state.http).await {
                Ok(dc) => {
                    open_url(&dc.verification_uri);
                    let (code, uri) = (dc.user_code.clone(), dc.verification_uri.clone());
                    tokio::spawn(async move {
                        let told = match crate::oauth::codex_device_finish(&st.http, &dc).await {
                            Ok(()) => Ok(l!(format!("ChatGPT (OpenAI Codex) is signed in{}. Choose a model like `openai-codex/gpt-5.5`.", label_suffix("openai_codex")), format!("Đã đăng nhập ChatGPT (OpenAI Codex){}. Chọn model dạng `openai-codex/gpt-5.5`.", label_suffix("openai_codex")))),
                            Err(e) => Err(l!(format!("ChatGPT sign-in failed: {e}"), format!("Đăng nhập ChatGPT không được: {e}"))),
                        };
                        sign_in_ended(&st, &chat, told).await;
                    });
                    l!(format!("Open {uri} and enter the code **{code}** (it works from any device). I'll tell you when it's done."), format!("Mở {uri} và nhập mã **{code}** (dùng được trên mọi thiết bị). Xong tôi sẽ báo."))
                }
                Err(e) => e,
            },
            "openai_codex" => {
                tokio::spawn(async move {
                    let told = match crate::oauth::codex_login(&st.http, open_url).await {
                        Ok(()) => Ok(l!(format!("ChatGPT (OpenAI Codex) is signed in{}. Choose a model like `openai-codex/gpt-5.5` (provider `openai_codex`).", label_suffix("openai_codex")), format!("Đã đăng nhập ChatGPT (OpenAI Codex){}. Chọn model dạng `openai-codex/gpt-5.5` (nhà cung cấp `openai_codex`).", label_suffix("openai_codex")))),
                        Err(e) => Err(l!(format!("ChatGPT sign-in failed: {e}"), format!("Đăng nhập ChatGPT không được: {e}"))),
                    };
                    sign_in_ended(&st, &chat, told).await;
                });
                l!("A browser window opens for the ChatGPT sign-in. I'll tell you when it's done.", "Một cửa sổ trình duyệt sẽ mở để đăng nhập ChatGPT. Xong tôi sẽ báo.").into()
            }
            "chatgpt" => {
                tokio::spawn(async move {
                    let told = match crate::oauth_chatgpt::login(&st.http, open_url).await {
                        Ok(summary) => Ok(l!(format!("{summary}  \nPick provider `chatgpt` in Settings → Providers (or a model like `chatgpt/<model>`)."), format!("{summary}  \nChọn nhà cung cấp `chatgpt` ở Cài đặt → Nhà cung cấp (hoặc model dạng `chatgpt/<model>`)."))),
                        Err(e) => Err(l!(format!("Sign in with ChatGPT failed: {e}"), format!("Đăng nhập bằng ChatGPT không được: {e}"))),
                    };
                    sign_in_ended(&st, &chat, told).await;
                });
                l!("A browser window opens: Continue with ChatGPT. I'll tell you when it's done.", "Một cửa sổ trình duyệt sẽ mở: bấm Continue with ChatGPT. Xong tôi sẽ báo.").into()
            }
            "aizen" => match crate::oauth_aizen::start(&state.http).await {
                Ok(p) => {
                    open_url(&p.link);
                    let (code, uri) = (p.user_code.clone(), p.verification_uri.clone());
                    tokio::spawn(async move {
                        let told = match crate::oauth_aizen::finish(&st.http, &p).await {
                            Ok(summary) => Ok(l!(format!("{summary} Choose provider `aizen` in Settings → Providers."), format!("{summary} Chọn nhà cung cấp `aizen` ở Cài đặt → Nhà cung cấp."))),
                            Err(e) => Err(l!(format!("Aizen pairing failed: {e}"), format!("Ghép đôi Aizen không được: {e}"))),
                        };
                        sign_in_ended(&st, &chat, told).await;
                    });
                    l!(format!("Approve the code **{code}** at {uri} (only if you started this pairing). I'll tell you when it's done."), format!("Duyệt mã **{code}** tại {uri} (chỉ khi chính bạn vừa bắt đầu ghép đôi). Xong tôi sẽ báo."))
                }
                Err(e) => e,
            },
            _ => l!(LOGIN_USAGE, LOGIN_USAGE_VI).into(),
        });
    }

    if trimmed == "/help" {
        let shell = if crate::island::ui_vi() { "`!<lệnh>`: chạy một lệnh trong thư mục làm việc (`/stop` để dừng lệnh đó)" } else { "`!<cmd>`: run a command in the working folder (`/stop` ends it)" };
        let guide = l!(HELP_GUIDE, HELP_GUIDE_VI);
        let lines: Vec<String> = command_list()
            .iter()
            .map(|(c, d)| format!("`{c}`: {d}"))
            .chain(std::iter::once(shell.to_string()))
            .collect();
        return Some(format!("{guide}\n\n{}", lines.join("  \n")));
    }

    if trimmed == "/status" {
        let cfg = state.config.read().await.clone();
        let scope = state.resolve_session_scope(&session_key, chat_id).await;
        let (msgs, meta) = {
            let db = state.db.lock().unwrap();
            (db.get_messages(&session_key).unwrap_or_default(), db.get_metadata(&session_key))
        };
        let preset = input.model_preset.clone().or_else(|| crate::chat_model::of_chat(state, &session_key));
        let chat_effort = crate::effort::of_chat(state, &session_key);
        let rt = crate::config::resolve_for_chat(&cfg, preset.as_deref(), chat_effort.as_deref());
        let archive = crate::context::load_archive(&meta, msgs.len()).sent_to(&rt);
        let used = crate::context::messages_tokens(&crate::context::wire_from(&msgs, &archive, false, crate::context::thinks_as(&rt).as_deref()));
        let mut lines = vec![
            format!("Model: `{}` {} `{}`{}", rt.model, l!("via", "qua"), rt.provider_name, if !rt.combo.is_empty() { format!(" (combo `{}`: {})", rt.combo, crate::config::combo_models(&cfg, &rt.combo).join(" → ")) } else if rt.preset_name != "default" { format!(" (preset `{}`)", rt.preset_name) } else { String::new() }),
            format!("{}: `{}` ({})", l!("Workspace", "Thư mục làm việc"), scope.project_path, if scope.restrict_to_workspace { l!("restricted", "giới hạn") } else { l!("full access", "toàn quyền") }),
            {
                let chain = crate::runner::model_chain_for(&cfg, preset.as_deref(), chat_effort.as_deref());
                let budget = crate::context::input_budget(&chain[crate::runner::lead(&chain)]);
                let note = if archive.upto > 0 { l!(", older messages summarized", ", tin nhắn cũ đã được tóm tắt") } else { "" };
                l!(format!("History: about {used} tokens of {budget} available{note}"), format!("Lịch sử: khoảng {used} trên {budget} token cho phép{note}"))
            },
            crate::effort::status_line(&crate::providers::effort_levels(&rt), rt.preset_effort.as_deref(), chat_effort.as_deref(), vi()),
        ];
        if let Some(g) = crate::goals::read_goal(state, &session_key) {
            lines.push(l!(format!("Goal ({}): {}", g.status, g.label()), format!("Việc đang giao ({}): {}", goal_status_vi(&g.status), g.label())));
        }
        let modes = crate::plan_mode::modes(state, &session_key);
        if modes.planning {
            lines.push(l!("Plan mode: on, nothing is changed yet", "Chế độ lập kế hoạch: đang bật, chưa sửa gì").into());
        }
        if modes.asking {
            lines.push(l!("Asks before each change in this chat", "Hỏi trước mỗi thay đổi trong chat này").into());
        }
        let subs = state.subagents.running_for_session(&session_key).await;
        if subs > 0 {
            lines.push(l!(format!("Background tasks running: {subs}"), format!("Việc chạy nền: {subs}")));
        }
        let jobs = crate::cron_jobs::load_jobs(&cfg).into_iter().filter(|j| j.session_key.as_deref() == Some(&session_key)).count();
        if jobs > 0 {
            lines.push(l!(format!("Scheduled jobs for this chat: {jobs}"), format!("Tác vụ theo lịch của chat này: {jobs}")));
        }
        let hb = &cfg.gateway.heartbeat;
        let mins = hb.interval_s / 60;
        lines.push(format!("Heartbeat: {}", if hb.enabled { l!(format!("every {mins} min"), format!("mỗi {mins} phút")) } else { l!("off", "tắt").into() }));
        return Some(lines.join("  \n"));
    }

    if let Some(arg) = arg_of(trimmed, "/model") {
        // The main model alone changes nothing in a chat that was given one of
        // its own: this chat goes with it, and so do new ones.
        let own = crate::chat_model::of_chat(state, &session_key);
        let mut given: Option<Option<&str>> = None;
        let mut cfg_w = state.config.write().await;
        let reply = if arg.is_empty() {
            let names: Vec<String> = cfg_w.agents.defaults.model_presets.keys().cloned().collect();
            let active = own.filter(|p| names.contains(p)).or_else(|| cfg_w.agents.defaults.model_preset.clone()).unwrap_or_else(|| "default".into());
            let avail = if names.is_empty() { l!("none", "chưa có").to_string() } else { names.join(", ") };
            l!(format!("Active preset: `{active}`. Available: {avail}"), format!("Preset đang dùng: `{active}`. Có sẵn: {avail}"))
        } else if arg == "default" {
            cfg_w.agents.defaults.model_preset = None;
            let _ = save_config(&cfg_w);
            given = Some(None);
            l!("Switched to the default model.", "Đã chuyển về model mặc định.").into()
        } else if crate::config::set_main_model(&mut cfg_w, arg) {
            let _ = save_config(&cfg_w);
            given = Some(Some(arg));
            l!(format!("Switched model preset to `{arg}`."), format!("Đã chuyển sang preset `{arg}`."))
        } else {
            l!(format!("Unknown preset `{arg}`."), format!("Không có preset `{arg}`."))
        };
        drop(cfg_w);
        if let Some(preset) = given {
            crate::chat_model::set(state, &session_key, preset);
        }
        return Some(reply);
    }

    if let Some(arg) = arg_of(trimmed, "/effort") {
        return Some(crate::effort::command(state, &session_key, input.model_preset.as_deref(), arg).await);
    }

    if let Some(arg) = arg_of(trimmed, "/theme") {
        if let Some(reply) = crate::theme::slash_reply(state, arg) {
            return Some(reply);
        }
    }

    if let Some(arg) = arg_of(trimmed, "/skill") {
        let cfg = state.config.read().await.clone();
        let scope = state.resolve_session_scope(&session_key, chat_id).await;
        let skills = tokio::task::spawn_blocking(move || crate::skills::for_chat(&cfg, &scope)).await.unwrap_or_default();
        let (sub, name) = arg.split_once(char::is_whitespace).unwrap_or((arg, ""));
        let name = name.trim().trim_matches(['`', '"']);
        if matches!(sub, "enable" | "disable") && !name.is_empty() {
            let mut cfg_w = state.config.write().await;
            let disabled = &mut cfg_w.agents.defaults.disabled_skills;
            // A skill of another project is not among this chat's, but it may be one that was switched off.
            let Some(name) = crate::skills::find(&skills, name).map(|s| s.name.clone()).or_else(|| disabled.iter().find(|d| d.eq_ignore_ascii_case(name)).cloned()) else {
                return Some(l!(format!("There is no skill `{name}`. `/skill` lists them."), format!("Không có skill `{name}`. Gõ `/skill` để xem danh sách.")));
            };
            crate::skills::switch(disabled, &name, sub == "enable");
            let _ = save_config(&cfg_w);
            return Some(l!(format!("Skill `{name}` {}d.", sub), format!("Đã {} skill `{name}`.", if sub == "enable" { "bật" } else { "tắt" })));
        }
        if skills.is_empty() {
            return Some(l!("No skills installed.", "Chưa cài skill nào.").into());
        }
        let lines: Vec<String> = skills
            .iter()
            .map(|s| format!("{} `{}`{}: {}", if s.enabled { "✓" } else { "✗" }, s.name, if s.always { l!(" (always on)", " (luôn bật)") } else { "" }, crate::skills::clip(&s.description, 160)))
            .collect();
        let list = lines.join("  \n");
        return Some(l!(
            format!("{list}  \nPUNI opens a skill by itself when a task fits; type `/<name>` to use one yourself. `/skill enable <name>` and `/skill disable <name>` switch one on or off."),
            format!("{list}  \nPUNI tự mở skill khi việc phù hợp; muốn tự dùng thì gõ `/<tên>`. Gõ `/skill enable <tên>` để bật, `/skill disable <tên>` để tắt.")
        ));
    }

    if let Some(arg) = arg_of(trimmed, "/pairing") {
        return Some(pairing_command(state, arg, None).await);
    }

    if let Some(arg) = arg_of(trimmed, "/trigger") {
        if is_temp {
            return Some(l!("Triggers need a saved chat.", "Trigger chỉ dùng được với chat đã lưu (không phải chat tạm).").into());
        }
        let cfg = state.config.read().await.clone();
        let ws = workspace(&cfg);
        if arg.is_empty() {
            let list: Vec<String> = crate::automation::list_triggers(&ws)
                .into_iter()
                .filter(|t| t.session_key == session_key)
                .map(|t| format!("`{}` {}{}", t.id, t.name, t.last_status.map(|s| format!(" ({}: {s})", l!("last", "lần cuối"))).unwrap_or_default()))
                .collect();
            return Some(if list.is_empty() {
                l!("Usage: `/trigger <name>` creates a trigger that scripts can fire into this chat.", "Cách dùng: `/trigger <tên>` tạo một trigger để script trên máy gửi tin vào chat này.").into()
            } else {
                l!(format!("Triggers for this chat:  \n{}", list.join("  \n")), format!("Trigger của chat này:  \n{}", list.join("  \n")))
            });
        }
        if let Some(id) = arg.strip_prefix("delete ").map(str::trim) {
            return Some(if crate::automation::delete_trigger(&ws, id) { l!(format!("Deleted trigger `{id}`."), format!("Đã xoá trigger `{id}`.")) } else { l!(format!("No trigger `{id}`."), format!("Không có trigger `{id}`.")) });
        }
        // Make sure the chat exists so the trigger has somewhere to go.
        {
            let scope = state.resolve_session_scope(&session_key, chat_id).await;
            let _ = state.db.lock().unwrap().ensure_session(&session_key, Some(&scope), None);
        }
        let t = match crate::automation::create_trigger(&ws, arg, &session_key) {
            Ok(t) => t,
            Err(e) => return Some(l!(format!("No trigger was made: {e}"), format!("Chưa tạo được trigger: {e}"))),
        };
        let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "punibot.exe".into());
        let (name, id) = (&t.name, &t.id);
        return Some(l!(
            format!("Created trigger **{name}** (`{id}`). Fire it from a script:\n\n```\n\"{exe}\" trigger {id} \"message\"\n```"),
            format!("Đã tạo trigger **{name}** (`{id}`). Gọi nó từ một script:\n\n```\n\"{exe}\" trigger {id} \"nội dung tin nhắn\"\n```")
        ));
    }

    if trimmed == "/restart" {
        // A command has changed the rules, approvals or hooks in the file, and another program
        // keeps PUNI from putting them back: that is over within seconds, or he hears of it.
        let mut waited = 0;
        while crate::rules::net::settings_wait() {
            if waited == 12 {
                return Some(l!(
                    "Nothing was reloaded: while a command ran, settings in config.json that only you change (the rules, when PUNI asks, hooks) were changed, and PUNI cannot put them back yet because another program has the file open. PUNI goes on with the settings it is running with. Close that program, wait until PUNI says that they are put back, then type `/restart` again.",
                    "Chưa tải lại gì cả: trong lúc chạy lệnh, những cài đặt chỉ bạn được đổi trong config.json (quy tắc, khi nào PUNI hỏi, hooks) đã bị sửa, và PUNI chưa trả lại được vì một chương trình khác đang mở tệp này. PUNI vẫn chạy với cài đặt đang dùng. Hãy đóng chương trình đó, đợi PUNI báo đã trả lại xong rồi gõ lại `/restart`."
                ).into());
            }
            waited += 1;
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        // A file with an error in it is no reason to lose the keys PUNI runs with.
        let (cfg, left_out) = match tokio::task::spawn_blocking(reload_config).await.unwrap_or_else(|e| Err(e.to_string())) {
            Ok(read) => read,
            Err(why) => return Some(l!(
                format!("Nothing was reloaded: config.json could not be read, {why}. PUNI goes on with the settings it is running with. Put the file right, then type `/restart` again."),
                format!("Chưa tải lại gì cả: không đọc được config.json, {why}. PUNI vẫn chạy với cài đặt đang dùng. Hãy sửa chỗ sai trong tệp rồi gõ lại `/restart`.")
            )),
        };
        *state.config.write().await = cfg;
        crate::runtime::sync_channels_and_mcp(state).await;
        crate::runtime::sync_servers(state);
        state.broadcast_all(&json!({ "event": "config_changed" })).await;
        state.broadcast_all(&json!({ "event": "sessions_changed" })).await;
        let done = l!("Reloaded config, MCP servers and channels.", "Đã tải lại cấu hình, máy chủ MCP và kênh chat.");
        return Some(match left_out {
            Some(what) => format!("{done} {what}"),
            None => done.into(),
        });
    }

    if let Some(cmd) = trimmed.strip_prefix('!') {
        let cmd = cmd.trim().to_string();
        let scope = state.resolve_session_scope(&session_key, chat_id).await;
        let exec_enabled = state.config.read().await.tools.exec.enable;
        return Some(if !exec_enabled {
            l!("Shell commands are turned off (tools.exec.enable).", "Lệnh shell đang tắt (bật ở Cài đặt → Chung, mục cho phép chạy lệnh).").into()
        } else if cmd.is_empty() {
            l!("Usage: `!<command>`", "Cách dùng: `!<lệnh>`").into()
        } else {
            own_command(state, chat_id, &scope, &cmd).await
        });
    }
    None
}

/// What a slash command sent from a chat channel turned into.
pub enum ChannelCommand {
    /// Handled; send this reply (may be empty).
    Reply(String),
    /// `/goal <task>`: run the task as a sustained goal.
    Goal(String),
    /// Not a channel command: pass the text to the agent.
    NotACommand,
}

/// Commands people can send from a chat channel (allowed senders only). A
/// channel shows them to everybody as its command menu, so `/pairing`, which is
/// for people the owner knows, is not among them ([`channel_command`]).
pub const CHANNEL_COMMANDS: &[(&str, &str)] = &[
    ("/new", "Start over"),
    ("/stop", "Stop the current reply"),
    ("/goal", "Work on a task until it is done: /goal <task>"),
    ("/cancel_goal", "Cancel the sustained goal"),
    ("/help", "List commands"),
];

/// `CHANNEL_COMMANDS` in Vietnamese.
pub const CHANNEL_COMMANDS_VI: &[(&str, &str)] = &[
    ("/new", "Bắt đầu lại"),
    ("/stop", "Dừng câu trả lời đang chạy"),
    ("/goal", "Giao một việc và làm tới khi xong: /goal <việc cần làm>"),
    ("/cancel_goal", "Huỷ việc đang giao"),
    ("/help", "Xem danh sách lệnh"),
];

/// `known`: channel and id of the sender when this is the private chat of
/// somebody the owner has let in as a person. Only there `/pairing` works and
/// `/help` tells of it: it decides who gets in, and it shows who is in.
pub async fn channel_command(state: &Arc<AppState>, session_key: &str, text: &str, known: Option<(&str, &str)>) -> ChannelCommand {
    let trimmed = text.trim();
    // Telegram appends the bot name: /stop@my_bot.
    let (head, rest) = trimmed.split_once(char::is_whitespace).unwrap_or((trimmed, ""));
    let head = head.split('@').next().unwrap_or(head).to_ascii_lowercase();
    let rest = rest.trim();
    match head.as_str() {
        "/stop" => {
            let stopped = stop_turn(state, session_key).await;
            ChannelCommand::Reply(if stopped { l!("Stopped.", "Đã dừng.") } else { l!("Nothing is running.", "Không có gì đang chạy.") }.into())
        }
        "/new" | "/reset" => {
            // (Whoever writes there may be a customer: the drive of this PC is no business of theirs.)
            ChannelCommand::Reply(match reset_session(state, session_key, session_key, false).await {
                Ok(()) => l!("New conversation started.", "Đã bắt đầu cuộc trò chuyện mới.").into(),
                Err(_) => l!("A new conversation cannot be started right now, so this one goes on. Please try again later.", "Hiện chưa bắt đầu cuộc trò chuyện mới được nên cuộc này vẫn tiếp tục. Bạn thử lại sau nhé.").into(),
            })
        }
        "/start" => ChannelCommand::Reply(l!("Hi! Send me a message to start. /help lists commands.", "Chào bạn! Gửi tin nhắn để bắt đầu. Gõ /help để xem các lệnh.").into()),
        "/help" => {
            let list = if vi() { CHANNEL_COMMANDS_VI } else { CHANNEL_COMMANDS };
            let mut lines: Vec<String> = list.iter().map(|(c, d)| format!("{c} — {d}")).collect();
            if known.is_some() {
                lines.push(l!("/pairing — list | approve <code> | deny <code> | revoke <channel> <id>", "/pairing — list | approve <mã> | deny <mã> | revoke <kênh> <id>").into());
            }
            ChannelCommand::Reply(lines.join("\n"))
        }
        "/goal" if rest.is_empty() => ChannelCommand::Reply(match crate::goals::read_goal(state, session_key) {
            Some(mut g) => {
                // The model wrote it: a forbidden phrase in it is not repeated.
                let cfg = state.config.read().await.clone();
                let rules = crate::rules::of_chat(state, &cfg, session_key).await;
                if !crate::rules::forbidden_in(&g.objective, &rules).is_empty() {
                    g.objective = l!("(not shown: it breaks the owner's rules)", "(không hiện: trái quy tắc của chủ máy)").into();
                }
                l!(format!("Goal ({}): {}\n\nSend /cancel_goal to cancel it.", g.status, g.objective), format!("Việc đang giao ({}): {}\n\nGửi /cancel_goal để huỷ.", goal_status_vi(&g.status), g.objective))
            }
            None => l!("Usage: /goal <task>", "Cách dùng: /goal <việc cần làm>").into(),
        }),
        "/goal" => ChannelCommand::Goal(rest.to_string()),
        "/cancel_goal" => {
            let had = crate::goals::read_goal(state, session_key).is_some();
            crate::goals::write_goal(state, session_key, None);
            crate::goals::publish(state, session_key, None).await;
            stop_turn(state, session_key).await;
            ChannelCommand::Reply(if had { l!("Goal cancelled.", "Đã huỷ việc đang giao.") } else { l!("There is no goal.", "Chưa có việc nào đang giao.") }.into())
        }
        "/pairing" => ChannelCommand::Reply(match known {
            Some(_) => pairing_command(state, rest, known).await,
            None => l!(
                "That is up to PUNI's owner, who approves people in the PUNI app.",
                "Việc này do chủ của PUNI quyết định: họ duyệt người mới trong app PUNI."
            )
            .into(),
        }),
        _ => ChannelCommand::NotACommand,
    }
}

pub async fn submit(state: &Arc<AppState>, input: UserInput) -> Submitted {
    state.user_wrote();
    let chat_id = input.chat_id.clone();
    let session_key = local_session_key(&chat_id);
    let trimmed = input.text.trim().to_string();

    let mut goal_start = false;
    let mut text = input.text.clone();
    // What the model gets for a command or a skill. The chat shows only what was
    // typed, and only that counts as the user's own words when PUNI learns from it.
    let mut prompt = None;
    // Meant for the running turn as it is, not the start of something new.
    let mut plain = true;
    if let Some(task) = arg_of(&trimmed, "/goal") {
        if task.is_empty() {
            let reply = match crate::goals::read_goal(state, &session_key) {
                Some(g) => l!(format!("Goal ({}): {}\n\nRun `/cancel_goal` to cancel it.", g.status, g.objective), format!("Việc đang giao ({}): {}\n\nGõ `/cancel_goal` để huỷ.", goal_status_vi(&g.status), g.objective)),
                None => l!("Usage: `/goal <task>`: the agent records the task as a goal and keeps working until it is done.", "Cách dùng: `/goal <việc cần làm>`: PUNI ghi lại việc đó và làm tiếp cho tới khi xong.").into(),
            };
            side_reply(state, &chat_id, &reply).await;
            return Submitted::Command;
        }
        goal_start = true;
        plain = false;
        text = task.to_string();
    } else if let Some(task) = arg_of(&trimmed, "/plan") {
        if let Some(reply) = crate::plan_mode::command(state, &session_key, task) {
            side_reply(state, &chat_id, &reply).await;
            return Submitted::Command;
        }
        plain = false;
        text = task.to_string();
    } else if trimmed.starts_with('/') || trimmed.starts_with('!') {
        if let Some(reply) = handle_command(state, &input, &trimmed).await {
            if !reply.is_empty() {
                side_reply(state, &chat_id, &reply).await;
            }
            return Submitted::Command;
        }
        if let Some(p) = builtin_prompt(&trimmed) {
            plain = false;
            prompt = Some(p);
        } else if trimmed.starts_with('/') {
            // A custom command (.punibot/.claude/.gemini commands, ~/.codex/prompts).
            let (name, args) = trimmed.split_once(char::is_whitespace).unwrap_or((trimmed.as_str(), ""));
            let scope = state.resolve_session_scope(&session_key, &chat_id).await;
            if let Some(cmd) = crate::coding::commands::find(Path::new(&scope.project_path), name) {
                let cfg = state.config.read().await.clone();
                // (Its lines may have waited for the user, and he said stop or began anew.)
                let Some(filled) = crate::coding::commands::expand(state, &cfg, &chat_id, &session_key, &scope, &cmd, args).await else { return Submitted::Command };
                prompt = Some(filled);
            } else {
                let cfg = state.config.read().await.clone();
                let (name, args) = (name.to_string(), args.to_string());
                let read = move || {
                    let closed = crate::rules::Closed::now(&cfg, Path::new(&scope.project_path));
                    crate::skills::typed(&cfg, &scope, &name, &args, closed.as_deref())
                };
                prompt = tokio::task::spawn_blocking(read).await.ok().flatten();
            }
        }
    }

    // The running turn waits for the user: what they write is the answer, not
    // a message for later. Unless a permission is asked for: that card hides the
    // question, and nobody answers what they do not see.
    if plain && prompt.is_none() && crate::coding::approval::pending(&chat_id).is_empty() {
        // An answer does not go through `accept`, which allows this for messages.
        crate::workspaces::allow_reading(&input.attachments);
        let files = input.attachments.iter().map(|p| format!("[Attached file: {p}]")).collect::<Vec<_>>();
        let said = std::iter::once(trimmed.clone()).filter(|t| !t.is_empty()).chain(files).collect::<Vec<_>>().join("\n");
        if crate::ask_user::answer_text(&chat_id, &said) || crate::plan_mode::answer_text(&chat_id, &said) {
            return Submitted::Answered;
        }
    }

    let media_urls: Vec<Value> = input
        .attachments
        .iter()
        .map(|p| {
            let name = Path::new(p).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| p.clone());
            json!({ "kind": attachment_kind(p), "name": name, "path": clean_win_path_str(p) })
        })
        .collect();
    let temporary = state.temporary_chats.read().await.contains_key(&chat_id);
    let scope = state.resolve_session_scope(&session_key, &chat_id).await;
    let mut turn_input = TurnInput::user(text, input.attachments.clone(), media_urls);
    turn_input.model_text = prompt;
    if input.voice {
        turn_input.spoken = true;
    }
    let mut req = TurnRequest::local(&chat_id, &session_key, turn_input, scope, temporary);
    // A message that waits for the running turn may start the next one: its model
    // is the chat's from now on (`agent::finish` goes by that).
    if let Some(p) = input.model_preset.as_deref().filter(|p| crate::chat_model::of_chat(state, &session_key).as_deref() != Some(*p)) {
        let runs = state.active_turns.read().await.contains_key(&chat_id);
        if runs && state.config.read().await.agents.defaults.model_presets.contains_key(p) {
            crate::chat_model::set(state, &session_key, Some(p));
        }
    }
    req.model_preset = input.model_preset.clone();
    req.goal_start_requested = goal_start && !temporary;
    match admit(state, req).await {
        Admission::Started(id) => Submitted::Turn(id),
        Admission::Queued => Submitted::Queued,
    }
}

pub fn attachment_kind(path: &str) -> &'static str {
    let ext = Path::new(path).extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" => "image",
        "mp4" | "mov" | "webm" | "mkv" => "video",
        _ => "file",
    }
}

#[cfg(test)]
mod lang_tests {
    #[test]
    fn dream_says_what_it_did_and_what_is_left() {
        use serde_json::json;
        let r = super::dream_reply(&json!({ "had_input": true, "changed": true, "added": 3, "replaced": 1, "removed": 0, "skipped": 2, "read": 9, "left": 4, "error": "HTTP 500" }));
        for part in ["HTTP 500", "9", "3", "4"] {
            assert!(r.contains(part), "{r}");
        }
        assert_eq!(r.lines().count(), 4, "{r}");
        // One undo takes back one file of one part: what it takes to undo all is said.
        let undo = |steps: u32| super::dream_reply(&json!({ "had_input": true, "changed": true, "added": 2, "steps": steps, "read": 7 }));
        assert!(undo(3).contains("3 ") && !undo(1).contains("1 "), "{} / {}", undo(3), undo(1));
        assert_eq!(super::dream_reply(&json!({ "had_input": false, "changed": false })).lines().count(), 1);
    }

    #[test]
    fn memory_is_shown_and_the_last_change_taken_back() {
        use crate::memory::{Action, MemoryStore, Op, Target};
        let ws = std::env::temp_dir().join(format!("puni-memcmd-{}", uuid::Uuid::new_v4().simple()));
        let add = |text: &str| MemoryStore::new(&ws).apply(&[Op { target: Target::User, action: Action::Add, content: text.into(), old_text: String::new(), quote: String::new() }], true, "chat").unwrap();
        add("Thích trà");
        add("Tên Quynh");
        let shown = super::memory_command(&ws, "");
        assert!(shown.contains("- Thích trà\n- Tên Quynh") && shown.contains("USER.md") && shown.contains("MEMORY.md"), "{shown}");
        let r = super::memory_command(&ws, "undo");
        assert!(r.contains("Tên Quynh") && !r.contains("Thích trà"), "{r}");
        let r = super::memory_command(&ws, "undo");
        assert!(r.contains("Thích trà") && !r.contains('#'), "{r}");
        let r = super::memory_command(&ws, "undo");
        assert!(r.lines().count() == 1 && r.contains("/dream-log"), "{r}");
        assert!(super::memory_command(&ws, "what").contains("/memory undo"));
        let _ = std::fs::remove_dir_all(ws);
    }

    /// What somebody sees who has used PUNI since before memory had limits.
    #[test]
    fn memory_says_when_a_file_is_over_its_limit_or_cannot_be_read() {
        use crate::memory::Target;
        let ws = std::env::temp_dir().join(format!("puni-memcmd-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(ws.join("memory")).unwrap();
        let fill = |n: usize| std::fs::write(Target::Memory.path(&ws), format!("- {}", "x ".repeat(n / 2))).unwrap();
        fill(7_000);
        assert!(!super::memory_command(&ws, "").contains("8000"));
        fill(12_000);
        let r = super::memory_command(&ws, "");
        assert!(r.contains("(150%, ") && r.contains("12001") && r.contains("8000"), "{r}");
        fill(30_000);
        assert_ne!(r.split("8000").nth(1), super::memory_command(&ws, "").split("8000").nth(1), "only a part of this one is seen");
        std::fs::write(Target::Memory.path(&ws), b"- m\xEC \n").unwrap();
        let r = super::memory_command(&ws, "");
        assert!(r.contains("UTF-8") && !r.contains("Ask the user"), "{r}");
        let _ = std::fs::remove_dir_all(ws);
    }

    #[test]
    fn vietnamese_command_list_matches_the_english_one() {
        assert_eq!(super::COMMANDS.len(), super::COMMANDS_VI.len());
        for ((en, _), (vi, _)) in super::COMMANDS.iter().zip(super::COMMANDS_VI) {
            assert_eq!(en, vi);
        }
        assert_eq!(super::CHANNEL_COMMANDS.len(), super::CHANNEL_COMMANDS_VI.len());
    }
}

#[cfg(test)]
mod sign_in_tests {
    use super::*;

    /// Asked on the island, with another chat open in PUNI: he was told that he would hear
    /// of it, and heard nothing.
    #[tokio::test]
    async fn the_end_of_a_sign_in_is_told_wherever_he_is() {
        let (state, chat, root) = crate::ask_user::tests::state_with_chat();
        let mut bus = state.events.subscribe();
        for (told, ended, notice) in [
            (Ok("Đã đăng nhập Copilot. Chọn model dạng `github-copilot/gpt-4.1`.  \nThêm **nữa**.".to_string()), "done", "Đã đăng nhập Copilot. Chọn model dạng github-copilot/gpt-4.1."),
            (Err("Đăng nhập ChatGPT không được: mã đã hết hạn".to_string()), "failed", "Đăng nhập ChatGPT không được: mã đã hết hạn"),
        ] {
            let (Ok(text) | Err(text)) = told.clone();
            sign_in_ended(&state, &chat, told).await;
            // In the chat, for who has it open, and for the app as a whole.
            let reply = bus.try_recv().unwrap();
            assert!(reply.chat_id.as_deref() == Some(chat.as_str()) && reply.payload["side_channel"] == true && reply.payload["text"] == text.as_str(), "{}", reply.payload);
            let news = bus.try_recv().unwrap();
            assert_eq!((news.chat_id, news.payload), (None, json!({ "event": "notification", "session_key": local_session_key(&chat), "text": notice, "ended": ended })));
            assert!(bus.try_recv().is_err(), "it is told once");
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_print_with_fences_stays_in_one_block() {
        for (text, fence) in [("a.txt\n`x` ``", "```"), ("", "```"), ("# A\n```python\nx = 2**3\n```\nHết.", "````"), ("- một:\n  `````\n  y\n  `````", "``````")] {
            assert_eq!(printed(text), format!("{fence}\n{text}\n{fence}"));
            // The island's page shows it as it was printed, too.
            assert_eq!(crate::island::plain(&format!("{}\n\n**Xong**", printed(text))).trim_start(), format!("{text}\n\nXong").trim_start());
        }
    }
}

/// What the user runs himself, behind `!`.
#[cfg(all(test, windows))]
mod own_tests {
    use super::*;
    use crate::ask_user::tests::state_with_chat;

    fn said(chat: &str, text: &str) -> UserInput {
        UserInput { chat_id: chat.into(), text: text.into(), attachments: Vec::new(), model_preset: None, voice: false }
    }

    /// The texts of the replies and the states of the steps the bus has by now.
    fn heard(bus: &mut tokio::sync::broadcast::Receiver<crate::events::BusEvent>) -> (Vec<String>, Vec<Value>) {
        let (mut replies, mut steps) = (Vec::new(), Vec::new());
        while let Ok(e) = bus.try_recv() {
            match e.payload["side_channel"].as_bool() {
                Some(true) => replies.push(e.payload["text"].as_str().unwrap_or("").to_string()),
                _ if e.payload["kind"] == "tool_hint" => steps.push(e.payload["tool_events"][0]["status"].clone()),
                _ => {}
            }
        }
        (replies, steps)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn it_shows_that_it_runs_and_ends_with_stop() {
        let (state, chat, root) = state_with_chat();
        std::fs::create_dir_all(root.join("workspace")).unwrap();
        let mut bus = state.events.subscribe();
        let (st, input) = (state.clone(), said(&chat, "!ping -n 90 127.0.0.1"));
        let runs = tokio::spawn(async move { submit(&st, input).await });
        let step = async {
            loop {
                let e = bus.recv().await.unwrap();
                // (On a busy PC it has printed nothing yet when the step first shows.)
                if e.payload["kind"] == "tool_hint" && e.payload["text"].as_str().unwrap().matches("127.0.0.1").count() > 1 {
                    break e.payload;
                }
            }
        };
        let step = tokio::time::timeout(Duration::from_secs(40), step).await.unwrap();
        assert!(step["tool_events"][0]["status"] == "running" && step["text"].as_str().unwrap().starts_with("ping -n 90 127.0.0.1 · "), "{step}");
        // The chat takes other messages meanwhile.
        assert_eq!(submit(&state, said(&chat, "/todos")).await, Submitted::Command);
        assert!(own_runs(&chat) && !own_runs("another") && !stop_turn(&state, "another").await && !runs.is_finished());
        assert_eq!(submit(&state, said(&chat, "/stop")).await, Submitted::Command);
        let ended = tokio::time::timeout(Duration::from_secs(20), runs).await.unwrap().unwrap();
        assert!(ended == Submitted::Command && !own_runs(&chat) && !stop_turn(&state, &chat).await);
        let (replies, steps) = heard(&mut bus);
        let last = replies.iter().find(|r| r.starts_with("```")).unwrap();
        assert!(last.contains("127.0.0.1") && last.contains("Reason: terminated") && !last.ends_with("```"), "{last}");
        assert_eq!(steps.last().unwrap(), "done");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn it_has_the_time_of_the_settings() {
        let (state, chat, root) = state_with_chat();
        std::fs::create_dir_all(root.join("workspace")).unwrap();
        // As they come: far more than a minute.
        let cfg = state.config.read().await.clone();
        let id = crate::tools::shell::start_own(&state.exec_sessions, &cfg, &root.to_string_lossy(), "ping -n 30 127.0.0.1").await.unwrap();
        let p = state.exec_sessions.terminate(&id).await.unwrap();
        assert!(p.remaining_s.is_some_and(|s| s > 3_000.0), "{:?}", p.remaining_s);
        // A quick one says only what it has printed.
        let mut bus = state.events.subscribe();
        submit(&state, said(&chat, "!echo xong")).await;
        let (replies, steps) = heard(&mut bus);
        assert!(replies.len() == 1 && replies[0].starts_with("```\nxong") && replies[0].ends_with("\n```"), "{replies:?}");
        assert!(steps.iter().all(|s| s == "running" || s == "done"));
        // (Nor is it stored, unless this PC is so slow that it was shown as a step.)
        let kept = crate::sessions::thread_events(&state, &local_session_key(&chat), 9).await;
        assert_eq!(kept.is_empty(), steps.is_empty(), "{kept:?}");
        // Its time is over: that is said, and where it can be changed.
        state.config.write().await.tools.exec.max_runtime = 2;
        submit(&state, said(&chat, "!ping -n 30 127.0.0.1")).await;
        let (replies, _) = heard(&mut bus);
        assert!(replies[0].contains("Reason: max_runtime") && replies[0].contains("`tools.exec.maxRuntime`"), "{replies:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_answer_is_no_failure() {
        for (cmd, code, output, fine) in [
            (r"robocopy D:\Data E:\Backup /E", 1, "   ROBOCOPY     ::     Robust File Copy for Windows", true),
            (r"robocopy D:\Data E:\Backup /E", 9, "ERROR 5 (0x00000005) Copying File", false),
            ("grep -rn TODO src", 1, "", true),
            ("npm run build", 1, "npm error code 1", false),
            ("npm run build && robocopy dist out /E", 1, "npm error code 1", false),
        ] {
            assert_eq!(no_failure(cmd, code, output), fine, "{cmd} {code}");
        }
    }

    /// Nobody stays in one chat for as long as a build takes: it is all there when
    /// he comes back, also to a chat where nothing else was said, and its end is
    /// told once. A temporary chat keeps nothing, and a deleted one stays deleted.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn what_takes_long_is_kept_with_its_reply() {
        let (state, chat, root) = state_with_chat();
        std::fs::create_dir_all(root.join("workspace")).unwrap();
        std::fs::write(root.join("workspace").join("a.txt"), "x").unwrap();
        let (fresh, gone) = (crate::sessions::new_chat(&state, None).await, crate::sessions::new_chat(&state, None).await);
        let passing = crate::sessions::new_temporary_chat(&state).await;
        let mut bus = state.events.subscribe();
        let run = |chat: &str, cmd: &str| {
            let (st, input) = (state.clone(), said(chat, cmd));
            async move { submit(&st, input).await }
        };
        let delete = async {
            tokio::time::sleep(Duration::from_secs(4)).await;
            crate::sessions::delete(&state, &local_session_key(&gone)).await.unwrap();
        };
        tokio::join!(run(&chat, "!ping -n 6 127.0.0.1; exit 3"), run(&fresh, "!ping -n 6 127.0.0.1"), run(&passing, "!ping -n 6 127.0.0.1; robocopy . copy a.txt"), run(&gone, "!ping -n 60 127.0.0.1"), delete);
        let (mut told, mut copied) = (Vec::new(), false);
        while let Ok(e) = bus.try_recv() {
            // (robocopy says with 1 that it has copied something.)
            copied |= e.payload["chat_id"] == passing && e.payload["text"].as_str().is_some_and(|t| t.contains("Exit code: 1\n"));
            if e.payload["event"] == "notification" {
                told.push((e.payload["session_key"].as_str().unwrap().to_string(), e.payload["ended"].as_str().unwrap().to_string()));
            }
        }
        told.sort();
        let mut want = [(&chat, "failed"), (&fresh, "done"), (&passing, "done")].map(|(c, how)| (local_session_key(c), how.to_string()));
        want.sort();
        assert_eq!(told, want);
        assert!(copied);
        for (c, typed, how, says) in [(&chat, "!ping -n 6 127.0.0.1; exit 3", "error", "Exit code: 3"), (&fresh, "!ping -n 6 127.0.0.1", "done", "Exit code: 0")] {
            let kept = crate::sessions::thread_events(&state, &local_session_key(c), 9).await;
            let [asked, step, reply] = &kept[..] else { panic!("{kept:?}") };
            assert!(asked["kind"] == OWN_COMMAND && asked["text"] == typed, "{asked}");
            assert!(step["tool_events"][0]["status"] == how && step["tool_events"][0]["started_ms"].is_i64(), "{step}");
            assert!(reply["side_channel"] == true && reply["text"].as_str().unwrap().contains(says), "{reply}");
            // Nothing the model or the memory takes for his words.
            assert!(state.db.lock().unwrap().talk_since(&local_session_key(c), 0, 9).unwrap().is_empty());
        }
        let chats = crate::sessions::list(&state, false).await;
        assert!(chats.iter().any(|s| s.chat_id == fresh && s.display_title() == "!ping -n 6 127.0.0.1"));
        assert!(chats.len() == 2 && crate::sessions::thread_events(&state, &local_session_key(&passing), 9).await.is_empty(), "{}", chats.len());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn it_outlives_the_conversation_but_not_the_chat() {
        let (state, chat, root) = state_with_chat();
        let (stop, stopped) = watch::channel(false);
        OWN.lock().unwrap().push((chat.clone(), stop));
        let key = local_session_key(&chat);
        submit(&state, said(&chat, "/cancel_goal")).await;
        end_conversation(&state, &chat, &key, WIND_DOWN).await;
        assert!(own_runs(&chat) && !*stopped.borrow());
        end_conversation(&state, &chat, &key, Duration::ZERO).await;
        assert!(!own_runs(&chat) && *stopped.borrow());
        let _ = std::fs::remove_dir_all(&root);
    }
}
