//! The Dynamic Island: 岛仔 / Daozai (github.com/Renly1994/xiaotang-daozai,
//! MIT, vendored and patched in `nanobot-rs/island-daozai`), linked into the
//! same exe. punibot starts it as a child process of itself (`<exe> island
//! --punibot <port> --lang <vi|en>`, so a crash there never takes the app down
//! and the island's own GPU/DPI setup stays its own) in a kill-on-close Job
//! Object; the two talk in JSON lines over its stdin/stdout (protocol in
//! `island-daozai/src/punibot_host.rs`), and the island exits when stdin
//! closes. When the island asks to restart (after changing its renderer) or
//! dies unexpectedly, it is started again (at most 5 times in 10 minutes).
//!
//! - Daozai installs a bundled status-page plugin, "punibot", that reads
//!   `http://127.0.0.1:<port>/island/status?key=…`, served here: punibot's state
//!   (working or not) and the island conversation's recent questions and
//!   answers. Its Send button hands the question back as `ask`. The key is new
//!   at every start and goes over stdin (`page_key`): other programs can read a
//!   command line, and any web page can try the ports of this PC.
//! - Each island conversation is a local chat (`websocket:island-…`, listed
//!   in the sidebar); tool hints become the status label, the answer comes
//!   back as an island notice and in the page.
//! - The app reports turns that finished while its window was not in front
//!   as island notices (`notify`).
//! - The agent drives the island with the `island` tool (notice, focus timer,
//!   to-do, open a page).
//!
//! - The island's own settings are shown inside punibot's Settings page: the
//!   island reports its sections (`settings_tabs`), the app picks one and
//!   gives the rectangle of its content area (`embed`), and the island puts
//!   its settings window there as a child window of the app's window.
//!
//! Settings: `config.json` → `island` → `enabled` (on by default).

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use crate::events::AgentEvent;
use crate::gemini_api::http;
use crate::state::AppState;

/// Questions and answers kept for the island page.
const KEEP: usize = 8;

struct Running {
    tx: mpsc::UnboundedSender<Value>,
    stop: tokio::sync::oneshot::Sender<()>,
}

/// What the island page shows.
#[derive(Default)]
struct View {
    busy: bool,
    label: String,
    /// Newest first: (question, answer, state "running" | "done" | "error").
    items: Vec<(String, String, &'static str)>,
}

static RUNNING: LazyLock<Mutex<Option<Running>>> = LazyLock::new(Default::default);
static VIEW: LazyLock<Mutex<View>> = LazyLock::new(Default::default);
static LAST_ERROR: LazyLock<Mutex<Option<String>>> = LazyLock::new(Default::default);
static LANG: LazyLock<Mutex<String>> = LazyLock::new(|| Mutex::new("vi".into()));
/// The chat the island's questions go to.
static CHAT: LazyLock<Mutex<String>> = LazyLock::new(|| Mutex::new(new_chat_id()));
static APP_FOCUSED: AtomicBool = AtomicBool::new(true);
/// What the app does when the island asks to open it (show the window on the island chat).
#[allow(clippy::type_complexity)]
static OPEN_APP: LazyLock<Mutex<Option<Box<dyn Fn(String) + Send>>>> = LazyLock::new(Default::default);

/// One section of the island's settings, as the island lists them.
#[derive(Clone, Debug, PartialEq)]
pub struct SettingsTab {
    /// `tab:<n>` (built in) or `plugin:<id>`.
    pub id: String,
    pub label: String,
    /// The heading this section starts, if any.
    pub group: String,
    /// What it is about (`general`, `music`, `mail`, `plugin`, …), for its icon.
    pub icon: String,
}

/// Where the island's settings window goes: a child of `parent` (the app's
/// window), at `x, y, w, h` physical pixels in its client area.
#[derive(Clone, Debug, PartialEq)]
pub struct Embed {
    pub parent: isize,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub tab: String,
    pub dark: bool,
    /// The app's page colour, so the island's page blends in.
    pub bg: [u8; 3],
}

static TABS: LazyLock<Mutex<Vec<SettingsTab>>> = LazyLock::new(Default::default);
static EMBED: LazyLock<Mutex<Option<Embed>>> = LazyLock::new(Default::default);
/// A settings section the island asked the app to open.
static OPEN_SETTINGS: LazyLock<Mutex<Option<String>>> = LazyLock::new(Default::default);
#[allow(clippy::type_complexity)]
static WAKE: LazyLock<Mutex<Option<Box<dyn Fn() + Send>>>> = LazyLock::new(Default::default);

fn new_chat_id() -> String {
    format!("island-{}", chrono::Local::now().format("%Y%m%d-%H%M%S"))
}

fn vi() -> bool {
    LANG.lock().map(|l| l.as_str() != "en").unwrap_or(true)
}

/// The app's interface language is Vietnamese (`set_lang`; default yes).
/// Command lists and help in core follow it.
pub fn ui_vi() -> bool {
    vi()
}

/// Whether the island is on in the config (default: on).
pub fn enabled(cfg: &crate::config::Config) -> bool {
    cfg.extra.get("island").and_then(|v| v.get("enabled")).and_then(Value::as_bool).unwrap_or(true)
}

pub fn set_enabled(cfg: &mut crate::config::Config, on: bool) {
    let mut o = cfg.extra.get("island").and_then(Value::as_object).cloned().unwrap_or_default();
    o.insert("enabled".into(), json!(on));
    cfg.extra.insert("island".into(), Value::Object(o));
}

pub fn is_running() -> bool {
    RUNNING.lock().map(|r| r.is_some()).unwrap_or(false)
}

/// Why the island could not start.
pub fn last_error() -> Option<String> {
    LAST_ERROR.lock().ok().and_then(|e| e.clone())
}

/// Recent unplanned restarts (to stop a crash loop).
static RESTARTS: LazyLock<Mutex<Vec<std::time::Instant>>> = LazyLock::new(Default::default);

/// Send one message to the island (dropped when it is not running).
pub fn send(v: Value) -> bool {
    RUNNING.lock().ok().and_then(|r| r.as_ref().map(|r| r.tx.send(v).is_ok())).unwrap_or(false)
}

/// A notice on the island.
pub fn notify(title: &str, body: &str) -> bool {
    send(json!({ "type": "alert", "title": title, "body": body }))
}

/// UI language of the island texts punibot writes ("vi" | "en").
pub fn set_lang(lang: &str) {
    let lang = if lang.eq_ignore_ascii_case("en") { "en" } else { "vi" };
    let changed = LANG.lock().map(|mut l| {
        let changed = *l != lang;
        *l = lang.into();
        changed
    }).unwrap_or(false);
    if changed {
        send(json!({ "type": "lang", "lang": lang }));
    }
}

/// The island's settings sections (empty until it reports them).
pub fn settings_tabs() -> Vec<SettingsTab> {
    TABS.lock().map(|t| t.clone()).unwrap_or_default()
}

/// Show the island's settings inside the app's window (`None`: close them).
/// Call it every frame; it only writes to the island when something changed.
pub fn embed(e: Option<Embed>) {
    let Ok(mut cur) = EMBED.lock() else { return };
    if *cur == e {
        return;
    }
    let msg = match &e {
        Some(e) => json!({ "type": "settings_embed", "parent": e.parent as i64, "x": e.x, "y": e.y, "w": e.w, "h": e.h, "tab": e.tab, "dark": e.dark, "bg": e.bg }),
        None => json!({ "type": "settings_embed", "parent": 0 }),
    };
    if send(msg) || e.is_none() {
        *cur = e;
    }
}

/// The settings section the island asked to open, once.
pub fn take_open_settings() -> Option<String> {
    OPEN_SETTINGS.lock().ok().and_then(|mut o| o.take())
}

/// Called when the island wants the app's attention (open settings, new tabs).
pub fn on_wake(f: impl Fn() + Send + 'static) {
    if let Ok(mut g) = WAKE.lock() {
        *g = Some(Box::new(f));
    }
}

fn wake_app() {
    if let Ok(g) = WAKE.lock() {
        if let Some(f) = g.as_ref() {
            f();
        }
    }
}

fn parse_tabs(v: &Value) -> Vec<SettingsTab> {
    v["tabs"].as_array().map(|a| a.iter().filter_map(|t| {
        let id = t["id"].as_str()?.to_string();
        let label = t["label"].as_str().unwrap_or(&id).to_string();
        Some(SettingsTab {
            id,
            label,
            group: t["group"].as_str().unwrap_or("").to_string(),
            icon: t["icon"].as_str().unwrap_or("").to_string(),
        })
    }).collect()).unwrap_or_default()
}

/// The app reports whether its window is in front.
pub fn set_app_focused(focused: bool) {
    APP_FOCUSED.store(focused, Ordering::Relaxed);
}

pub fn app_focused() -> bool {
    APP_FOCUSED.load(Ordering::Relaxed)
}

/// What to do when the island asks to open punibot (gets the island chat id).
pub fn on_open_app(f: impl Fn(String) + Send + 'static) {
    if let Ok(mut g) = OPEN_APP.lock() {
        *g = Some(Box::new(f));
    }
}

/// The island's chat id (`websocket:<id>` is its session key).
pub fn chat_id() -> String {
    CHAT.lock().map(|c| c.clone()).unwrap_or_default()
}

/// One start at a time: a second one would end the first, and itself with it.
static STARTING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Start or stop the island to match the config.
pub async fn sync(state: &Arc<AppState>) {
    let _one = STARTING.lock().await;
    let on = enabled(&*state.config.read().await);
    if on == is_running() {
        return;
    }
    if !on {
        stop();
        return;
    }
    let result = start(state.clone()).await;
    if let Ok(mut e) = LAST_ERROR.lock() {
        *e = result.err();
    }
}

pub fn stop() {
    if let Some(r) = RUNNING.lock().ok().and_then(|mut g| g.take()) {
        let _ = r.stop.send(());
    }
}

/// The page's state as JSON.
fn view_json() -> Value {
    let v = VIEW.lock();
    let Ok(v) = v else { return json!({}) };
    json!({
        "lang": if vi() { "vi" } else { "en" },
        "busy": v.busy,
        "label": v.label,
        "items": v.items.iter().map(|(q, a, s)| json!({ "q": q, "a": a, "state": s })).collect::<Vec<_>>(),
    })
}

/// What the page's address answers: only who knows the key gets to read it.
fn page(req: &http::Request, key: &str) -> http::Reply {
    if req.method != "GET" || req.path != "/island/status" {
        http::Reply::text(404, "not found")
    } else if !req.query_param("key").is_some_and(|k| crate::gemini_api::constant_eq(&k, key)) {
        http::Reply::text(403, "forbidden")
    } else {
        http::Reply::json(200, &view_json())
    }
}

fn start(state: Arc<AppState>) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>> {
    Box::pin(start_inner(state))
}

async fn start_inner(state: Arc<AppState>) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    // The page's data: a loopback address only Daozai's plugin reads.
    let listener = http::bind("127.0.0.1", 0).await?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
    let (srv_stop_tx, srv_stop_rx) = tokio::sync::oneshot::channel::<()>();
    let key: Arc<str> = crate::gemini_api::new_key().into();
    let asked = key.clone();
    tokio::spawn(http::serve(
        listener,
        64 * 1024,
        false,
        move |req: http::Request| {
            let key = asked.clone();
            async move { page(&req, &key) }
        },
        async {
            let _ = srv_stop_rx.await;
        },
    ));

    let lang = if vi() { "vi" } else { "en" };
    let mut cmd = tokio::process::Command::new(&exe);
    cmd.arg("island").arg("--punibot").arg(port.to_string()).arg("--lang").arg(lang);
    cmd.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null()).kill_on_drop(true);
    if let Some(dir) = exe.parent() {
        cmd.current_dir(dir);
    }
    crate::proc::hide(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| format!("cannot start daozai.exe: {e}"))?;
    let job = crate::proc::Job::assign(&child);
    let mut stdin = child.stdin.take().ok_or("no stdin")?;
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let (tx, mut rx) = mpsc::unbounded_channel::<Value>();
    // First of all: the page is set up with it.
    let _ = tx.send(json!({ "type": "page_key", "key": &*key }));
    *RUNNING.lock().map_err(|e| e.to_string())? = Some(Running { tx: tx.clone(), stop: stop_tx });

    // Writer: messages to the island.
    tokio::spawn(async move {
        while let Some(v) = rx.recv().await {
            let line = format!("{v}\n");
            if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
                break;
            }
        }
    });

    let watcher = tokio::spawn(watch_bus(state.clone(), tx.clone()));

    // Reader: requests from the island; ends when it exits.
    tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        let mut stopped = false;
        let mut restart = false;
        loop {
            tokio::select! {
                line = lines.next_line() => match line {
                    Ok(Some(l)) => {
                        if let Ok(v) = serde_json::from_str::<Value>(l.trim()) {
                            if v["type"] == "restart" {
                                restart = true;
                            }
                            handle(&state, v).await;
                        }
                    }
                    _ => break,
                },
                _ = &mut stop_rx => {
                    stopped = true;
                    if let Some(j) = &job {
                        j.terminate();
                    }
                    let _ = child.kill().await;
                    break;
                }
            }
        }
        watcher.abort();
        let _ = srv_stop_tx.send(());
        let _ = child.wait().await;
        // (Stopped, it has been taken out already, and may have a follower.)
        if let Some(mut g) = RUNNING.lock().ok().filter(|_| !stopped) {
            *g = None;
        }
        drop(job);
        // Asked to restart, or died while still wanted: start it again (not in a loop).
        if !stopped && enabled(&*state.config.read().await) {
            let allowed = RESTARTS.lock().map(|mut r| {
                r.retain(|t| t.elapsed() < std::time::Duration::from_secs(600));
                r.push(std::time::Instant::now());
                restart || r.len() <= 5
            }).unwrap_or(false);
            if allowed {
                tokio::time::sleep(std::time::Duration::from_millis(if restart { 300 } else { 2000 })).await;
                let _one = STARTING.lock().await;
                if is_running() || !enabled(&*state.config.read().await) {
                    return;
                }
                let result = start(state.clone()).await;
                if let Ok(mut e) = LAST_ERROR.lock() {
                    *e = result.err();
                }
            }
        }
    });
    Ok(())
}

async fn handle(state: &Arc<AppState>, v: Value) {
    match v["type"].as_str().unwrap_or("") {
        "ask" => {
            let prompt = v["prompt"].as_str().unwrap_or("").trim().to_string();
            if prompt.is_empty() {
                return;
            }
            if let Ok(mut view) = VIEW.lock() {
                view.items.insert(0, (prompt.clone(), String::new(), "running"));
                view.items.truncate(KEEP);
            }
            page_changed();
            let input = crate::commands::UserInput { chat_id: chat_id(), text: prompt, attachments: Vec::new(), model_preset: None, voice: false };
            let st = state.clone();
            tokio::spawn(async move {
                if crate::commands::submit(&st, input).await == crate::commands::Submitted::Command {
                    // A slash command answers on the side channel: mark it done.
                    finish_item("OK".into(), "done");
                }
            });
        }
        "new_chat" => {
            if let Ok(mut c) = CHAT.lock() {
                *c = new_chat_id();
            }
            if let Ok(mut view) = VIEW.lock() {
                view.items.clear();
            }
        }
        // A new island process knows nothing yet: send the language and the embed again.
        "ready" => {
            send(json!({ "type": "lang", "lang": if vi() { "vi" } else { "en" } }));
            if let Ok(mut e) = EMBED.lock() {
                *e = None;
            }
            wake_app();
        }
        "settings_tabs" => {
            if let Ok(mut t) = TABS.lock() {
                *t = parse_tabs(&v);
            }
            wake_app();
        }
        "open_settings" => {
            if let Ok(mut o) = OPEN_SETTINGS.lock() {
                *o = Some(v["tab"].as_str().unwrap_or("").to_string());
            }
            wake_app();
        }
        "open_app" => {
            let id = chat_id();
            if let Ok(g) = OPEN_APP.lock() {
                if let Some(f) = g.as_ref() {
                    f(id);
                }
            }
        }
        _ => {}
    }
}

/// Fill in the answer of the newest open question.
fn finish_item(answer: String, state: &'static str) {
    if let Ok(mut view) = VIEW.lock() {
        if let Some(item) = view.items.iter_mut().find(|i| i.2 == "running") {
            item.1 = answer;
            item.2 = state;
        }
    }
    page_changed();
}

/// Ask the island to show the page's new state now.
fn page_changed() {
    send(json!({ "type": "refresh" }));
}

/// Follow the bus: progress and answers of the island chat, and whether any
/// turn is running anywhere.
async fn watch_bus(state: Arc<AppState>, tx: mpsc::UnboundedSender<Value>) {
    let mut rx = state.events.subscribe();
    let mut running: HashSet<String> = HashSet::new();
    let mut answer = String::new();
    loop {
        let ev = match rx.recv().await {
            Ok(ev) => ev,
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            Err(_) => break,
        };
        let Some(chat) = ev.chat_id.clone() else { continue };
        let island = chat == chat_id();
        let answer_phase = ev.payload.get("turn_phase").and_then(Value::as_str) == Some("answer");
        match ev.parsed() {
            AgentEvent::UserMessage { .. } => {
                running.insert(chat.clone());
                if island {
                    answer.clear();
                }
            }
            AgentEvent::Message { kind, text, tool_events, side_channel, role, .. } => {
                if island {
                    if kind.as_deref() == Some("tool_hint") {
                        let name = tool_events.first().map(|t| t.name.clone()).unwrap_or_default();
                        let label = if name.is_empty() { text } else { name };
                        let short: String = label.chars().take(24).collect();
                        if let Ok(mut view) = VIEW.lock() {
                            view.label = if vi() { format!("Đang dùng {short}…") } else { format!("Using {short}…") };
                        }
                        page_changed();
                    } else if answer_phase || side_channel || role.as_deref() == Some("assistant") {
                        if !text.trim().is_empty() {
                            answer = text;
                        }
                    }
                }
            }
            AgentEvent::StreamEnd { text, resuming, .. } => {
                if island && !resuming && !text.trim().is_empty() {
                    answer = text;
                }
            }
            AgentEvent::TurnEnd { outcome, failure_message, .. } => {
                running.remove(&chat);
                if island {
                    let (text, st) = match failure_message.filter(|m| !m.trim().is_empty()) {
                        Some(m) if answer.trim().is_empty() => (m, "error"),
                        _ if answer.trim().is_empty() && outcome == "cancelled" => ((if vi() { "Đã dừng." } else { "Stopped." }).to_string(), "error"),
                        _ => (crate::tts::strip_audio_tags(&answer).into_owned(), "done"),
                    };
                    finish_item(text.clone(), st);
                    // The answer as a notice, so it shows even with the page closed.
                    let first: String = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("").chars().take(140).collect();
                    let _ = tx.send(json!({ "type": "alert", "title": "PUNI", "body": first }));
                    answer.clear();
                }
            }
            _ => {}
        }
        let changed = VIEW.lock().map(|mut view| {
            let before = (view.busy, view.label.clone());
            view.busy = !running.is_empty();
            if !view.busy {
                view.label.clear();
            } else if view.label.is_empty() {
                view.label = (if vi() { "PUNI đang làm việc" } else { "PUNI is working" }).to_string();
            }
            before != (view.busy, view.label.clone())
        }).unwrap_or(false);
        if changed {
            page_changed();
        }
    }
}

/// The `island` tool: show something on the Dynamic Island.
pub fn tool(args: &Value) -> Result<String, String> {
    let msg = tool_message(args)?;
    if !is_running() {
        return Err("the Dynamic Island is not running (Settings → General → Dynamic Island)".into());
    }
    if send(msg) {
        Ok("shown on the Dynamic Island".into())
    } else {
        Err("the Dynamic Island did not take the message".into())
    }
}

const PAGES: &[&str] = &["punibot", "music", "focus", "water", "shelf", "todo", "mail", "quota", "calendar", "weather", "performance", "wireless"];

/// The island message for the tool's arguments.
fn tool_message(args: &Value) -> Result<Value, String> {
    let s = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let msg = match s("action").as_str() {
        "notify" => {
            let (title, body) = (s("title"), s("body"));
            if title.is_empty() && body.is_empty() {
                return Err("notify needs a title or a body".into());
            }
            json!({ "type": "alert", "title": title, "body": body })
        }
        "timer" => {
            let mins = args.get("minutes").and_then(Value::as_u64).unwrap_or(0);
            if !(1..=180).contains(&mins) {
                return Err("timer needs minutes between 1 and 180".into());
            }
            json!({ "type": "focus", "minutes": mins })
        }
        "todo" => {
            let text = s("text");
            if text.is_empty() {
                return Err("todo needs text".into());
            }
            json!({ "type": "todo", "text": text })
        }
        "open" => {
            let page = s("page");
            if !PAGES.contains(&page.as_str()) {
                return Err(format!("page must be one of: {}", PAGES.join(", ")));
            }
            json!({ "type": "page", "page": page })
        }
        other => return Err(format!("unknown action \"{other}\"; use notify, timer, todo or open")),
    };
    Ok(msg)
}

pub fn tool_definition() -> Value {
    json!({ "type": "function", "function": {
        "name": "island",
        "description": "Show something on the user's Dynamic Island (Daozai, the island at the edge of the screen): a short notice, a focus timer, a to-do item, or open one of its pages (punibot, music, focus, water, shelf, todo, mail, quota, calendar, weather, performance, wireless). Use it when the user asks for a timer or a to-do, or to flag something short and timely; keep notice text brief.",
        "parameters": {
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["notify", "timer", "todo", "open"] },
                "title": { "type": "string", "description": "notify: notice title (a few words)." },
                "body": { "type": "string", "description": "notify: notice text (one short line)." },
                "minutes": { "type": "integer", "minimum": 1, "maximum": 180, "description": "timer: focus length in minutes." },
                "text": { "type": "string", "description": "todo: the task." },
                "page": { "type": "string", "enum": PAGES, "description": "open: the page to show." }
            },
            "required": ["action"]
        }
    }})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_arguments_become_island_messages() {
        assert_eq!(tool_message(&json!({"action": "timer", "minutes": 25})).unwrap(), json!({"type": "focus", "minutes": 25}));
        assert_eq!(tool_message(&json!({"action": "todo", "text": " Gọi mẹ "})).unwrap()["text"], "Gọi mẹ");
        assert_eq!(tool_message(&json!({"action": "open", "page": "weather"})).unwrap()["page"], "weather");
        assert_eq!(tool_message(&json!({"action": "notify", "title": "Xong", "body": "Build ok"})).unwrap()["type"], "alert");
        assert!(tool_message(&json!({"action": "timer", "minutes": 0})).is_err());
        assert!(tool_message(&json!({"action": "open", "page": "nowhere"})).is_err());
        assert!(tool_message(&json!({"action": "notify"})).is_err());
        assert!(tool_message(&json!({"action": "dance"})).is_err());
        assert!(tool(&json!({"action": "todo", "text": "x"})).unwrap_err().contains("not running"));
        let mut cfg = crate::config::Config::default();
        assert!(enabled(&cfg));
        set_enabled(&mut cfg, false);
        assert!(!enabled(&cfg));
    }

    #[test]
    fn the_page_is_read_only_with_its_key() {
        let ask = |path: &str, query: &str| {
            let req = http::Request { method: "GET".into(), path: path.into(), query: query.into(), ..Default::default() };
            match page(&req, "pk-1") {
                http::Reply::Full { status, .. } => status,
                http::Reply::Stream { .. } => 0,
            }
        };
        assert_eq!(ask("/island/status", "key=pk-1"), 200);
        for query in ["", "key=", "key=pk-2", "k=pk-1"] {
            assert_eq!(ask("/island/status", query), 403, "{query}");
        }
        assert_eq!(ask("/", "key=pk-1"), 404);
    }

    #[test]
    fn the_page_state_follows_questions_and_answers() {
        if let Ok(mut v) = VIEW.lock() {
            *v = View::default();
            v.items.insert(0, ("hi".into(), String::new(), "running"));
        }
        assert_eq!(view_json()["items"][0]["state"], "running");
        finish_item("Xin chào".into(), "done");
        let j = view_json();
        assert_eq!((j["items"][0]["a"].as_str(), j["items"][0]["state"].as_str()), (Some("Xin chào"), Some("done")));
    }
}
