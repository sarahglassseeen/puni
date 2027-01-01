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
//!   as island notices (`notify`); their button opens the app at that chat.
//! - The island has no tray icon of its own, so what it wants to show in
//!   Windows (a to-do that is due, a meeting) comes here (`notify`) and the
//!   app shows it (`take_notices`).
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

/// The most characters of an answer the page gets, the word that there is more
/// included. The island copies no more than this either, and refuses a page of
/// over 128 KB: it would count as offline until PUNI starts again.
const ANSWER_CHARS: usize = 2000;
/// The same for a question (the page's field takes 200).
const QUESTION_CHARS: usize = 300;

struct Running {
    tx: mpsc::UnboundedSender<Value>,
    stop: tokio::sync::oneshot::Sender<()>,
}

/// What the island page shows.
#[derive(Default)]
struct View {
    busy: bool,
    label: String,
    /// Newest first: (question, answer, state "running" | "read" | "done" | "error").
    /// "read": the turn at work has it, so the end of that turn answers it.
    items: Vec<(String, String, &'static str)>,
    /// What waits for the turn at work: (input id, the words). It can be taken
    /// back in PUNI's window, and then no turn ever reads it.
    waiting: Vec<(String, String)>,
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
/// Windows notifications the island asked for, until the app shows them.
static NOTICES: LazyLock<Mutex<Vec<Notice>>> = LazyLock::new(Default::default);
#[allow(clippy::type_complexity)]
static WAKE: LazyLock<Mutex<Option<Box<dyn Fn() + Send>>>> = LazyLock::new(Default::default);

/// A Windows notification of the island: a to-do, a meeting, the focus timer, the battery.
#[derive(Clone, Debug, PartialEq)]
pub struct Notice {
    pub title: String,
    pub body: String,
    /// "Windows + Sound" is chosen on the island.
    pub sound: bool,
}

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

/// A notice on the island; its button opens the app, at `chat` when the notice is about one.
pub fn notify(title: &str, body: &str, chat: Option<&str>) -> bool {
    send(json!({ "type": "alert", "title": title, "body": body, "chat": chat.unwrap_or_default() }))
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

/// The Windows notifications the island asked for since the last call.
pub fn take_notices() -> Vec<Notice> {
    NOTICES.lock().map(|mut n| std::mem::take(&mut *n)).unwrap_or_default()
}

fn parse_notice(v: &Value) -> Option<Notice> {
    let s = |k: &str| v[k].as_str().unwrap_or("").trim().to_string();
    let (title, body) = (s("title"), s("body"));
    (!title.is_empty() || !body.is_empty()).then(|| Notice { title, body, sound: v["sound"] == true })
}

/// The chat an `open_app` of the island means: the one of the notice whose button
/// was pressed ("" = none), else the island's own.
fn chat_to_open(v: &Value) -> String {
    v["chat"].as_str().map_or_else(chat_id, str::to_string)
}

/// Called when the island wants the app's attention (open settings, new tabs, a notification).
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

/// What to do when the island asks to open punibot (gets the chat to show, "" = none).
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

/// `text` as the page gets it, and whether it is only the first part.
fn for_page(text: &str, max: usize) -> (String, bool) {
    shortened(text, max, if vi() { "(Phần còn lại ở trong app PUNI.)" } else { "(The rest is in the PUNI app.)" })
}

/// The first part says at its end where the rest is (`more`). (Without control
/// characters: the island would refuse the whole page for one.)
fn shortened(text: &str, max: usize, more: &str) -> (String, bool) {
    let clean = || text.chars().filter(|c| !c.is_control() || matches!(c, '\n' | '\t'));
    if clean().nth(max).is_none() {
        return (clean().collect(), false);
    }
    let more = format!("…\n\n{more}");
    (clean().take(max - more.chars().count()).chain(more.chars()).collect(), true)
}

/// The page's state as JSON.
fn view_json() -> Value {
    let v = VIEW.lock();
    let Ok(v) = v else { return json!({}) };
    let item = |(q, a, s): &(String, String, &'static str)| {
        let (answer, part) = for_page(a, ANSWER_CHARS);
        let mut item = json!({ "q": for_page(q, QUESTION_CHARS).0, "a": answer, "state": s });
        if part {
            item["part"] = json!(true);
        }
        item
    };
    json!({
        "lang": if vi() { "vi" } else { "en" },
        "busy": v.busy,
        "label": v.label,
        "items": v.items.iter().map(item).collect::<Vec<_>>(),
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
                let (chat, said) = (input.chat_id.clone(), input.text.clone());
                let mut bus = st.events.subscribe();
                match crate::commands::submit(&st, input).await {
                    // No turn answers a command: what it says itself is the answer.
                    crate::commands::Submitted::Command => close_item(&said, &command_reply(&mut bus, &chat, &said)),
                    // PUNI had asked: what it does with this stands with the question it works on.
                    crate::commands::Submitted::Answered => close_item(&said, if vi() { "PUNI đã nhận câu trả lời này." } else { "PUNI has got this answer." }),
                    crate::commands::Submitted::Turn(_) | crate::commands::Submitted::Queued => {}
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
        "notify" => {
            if let (Some(notice), Ok(mut n)) = (parse_notice(&v), NOTICES.lock()) {
                n.push(notice);
            }
            wake_app();
        }
        "open_app" => {
            let id = chat_to_open(&v);
            if let Ok(g) = OPEN_APP.lock() {
                if let Some(f) = g.as_ref() {
                    f(id);
                }
            }
        }
        _ => {}
    }
}

/// What `command`, which has just ended, said in `chat`, for the page ("OK" when it
/// said nothing). The last reply counts: `/compact` tells first that it begins.
fn command_reply(bus: &mut tokio::sync::broadcast::Receiver<crate::events::BusEvent>, chat: &str, command: &str) -> String {
    use tokio::sync::broadcast::error::TryRecvError;
    let mut last = Value::Null;
    loop {
        match bus.try_recv() {
            Ok(ev) if ev.chat_id.as_deref() == Some(chat) && ev.payload["side_channel"] == true => last = ev.payload,
            Ok(_) | Err(TryRecvError::Lagged(_)) => {}
            Err(_) => break,
        }
    }
    let text = plain(last["text"].as_str().unwrap_or_default());
    if text.is_empty() {
        return "OK".into();
    }
    // The chat keeps only the reply of a command that took long (that one has an
    // id). Of the others the rest is nowhere, so nobody is sent to look for it.
    if last["id"].is_string() {
        return text;
    }
    let more = if only_shows(command) {
        if vi() { "(Muốn xem hết, hãy gõ lệnh này trong app PUNI.)" } else { "(To see it all, type this command in the PUNI app.)" }
    } else if vi() {
        "(Đây chỉ là phần đầu.)"
    } else {
        "(This is only the first part.)"
    };
    shortened(&text, ANSWER_CHARS, more).0
}

/// Whether typing `command` once more, in any chat, does nothing but show the same
/// again. One that is not named here may have done something, which would then be
/// done twice.
fn only_shows(command: &str) -> bool {
    let (name, arg) = command.trim().split_once(char::is_whitespace).unwrap_or((command.trim(), ""));
    match name {
        "/help" | "/agents" | "/commands" | "/dream-log" | "/usage" => true,
        "/memory" => arg.trim() != "undo",
        "/import" | "/rules" | "/skill" => arg.trim().is_empty(),
        _ => false,
    }
}

/// The reply of a command without the marks of Markdown, which the page would draw
/// as they are. What a program has printed (between fences) and names in backticks
/// keep their stars.
pub(crate) fn plain(reply: &str) -> String {
    // What `!` has printed stands in front, up to the last line that is its fence:
    // a README has fences of its own.
    let fence = &reply[..reply.len() - reply.trim_start_matches('`').len()];
    let end = reply.lines().enumerate().filter(|(_, l)| fence.len() >= 3 && *l == fence).last().map_or(0, |(n, _)| n);
    let (mut lines, mut printed) = (Vec::new(), false);
    for (n, line) in reply.lines().enumerate() {
        if (1..end).contains(&n) {
            lines.push(line.to_string());
        } else if line.starts_with("```") {
            printed = !printed;
        } else if printed {
            lines.push(line.to_string());
        } else {
            let parts = line.trim_end().split('`').enumerate();
            lines.push(parts.map(|(i, part)| if i % 2 == 0 { part.replace("**", "") } else { part.to_string() }).collect());
        }
    }
    lines.join("\n").trim_matches('\n').to_string()
}

/// This question needs no turn: `answer` is all there is to say.
fn close_item(question: &str, answer: &str) {
    if let Ok(mut view) = VIEW.lock() {
        if let Some(item) = view.items.iter_mut().find(|i| matches!(i.2, "running" | "read") && i.0 == question) {
            (item.1, item.2) = (answer.to_string(), "done");
        }
    }
    page_changed();
}

/// Whether `text` is what a turn gets of this question. (Behind `/goal` and
/// `/plan` that is only the task.)
fn is_asked(question: &str, text: &str) -> bool {
    let text = text.trim();
    question == text || (!text.is_empty() && question.starts_with('/') && question.ends_with(text))
}

/// The turn at work has read `text`. (Of the same words sent twice the older
/// ones come first.)
fn read_item(text: &str) {
    let Ok(mut view) = VIEW.lock() else { return };
    if let Some(item) = view.items.iter_mut().rev().find(|i| i.2 == "running" && is_asked(&i.0, text)) {
        item.2 = "read";
    }
}

/// No turn will read this question that waited (by its input id): it leaves the
/// page, as it leaves the chat in PUNI's window, or it would look busy for good.
fn taken_back(gone: &str) {
    if let Ok(mut view) = VIEW.lock() {
        let View { items, waiting, .. } = &mut *view;
        waiting.retain(|(id, text)| {
            let stays = id != gone;
            if let Some(n) = items.iter().position(|i| !stays && i.2 == "running" && is_asked(&i.0, text)) {
                items.remove(n);
            }
            stays
        });
    }
    page_changed();
}

/// `answer` is for all the turn has read. It stands with the newest question;
/// those before it say so, or they would look as if PUNI still worked on them.
/// What it has not read is left alone: a command that still runs tells its own
/// end, and what waits is answered by the turn that reads it.
fn finish_read(answer: String, state: &'static str) {
    let mut answer = Some((answer, state));
    if let Ok(mut view) = VIEW.lock() {
        for item in view.items.iter_mut().filter(|i| i.2 == "read") {
            let with_the_next = if vi() { "Câu trả lời nằm ở câu hỏi ngay sau." } else { "The answer is with the next question." };
            (item.1, item.2) = answer.take().unwrap_or_else(|| (with_the_next.to_string(), "done"));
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
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                // What was read meanwhile went by unseen: the end of the turn closes all.
                if let Ok(mut view) = VIEW.lock() {
                    view.items.iter_mut().filter(|i| i.2 == "running").for_each(|i| i.2 = "read");
                }
                continue;
            }
            Err(_) => break,
        };
        let Some(chat) = ev.chat_id.clone() else { continue };
        let island = chat == chat_id();
        let answer_phase = ev.payload.get("turn_phase").and_then(Value::as_str) == Some("answer");
        match ev.parsed() {
            AgentEvent::InputQueued { input_id, text } if island => {
                if let Ok(mut view) = VIEW.lock() {
                    view.waiting.push((input_id, text));
                }
            }
            AgentEvent::InputUnqueued { input_id } if island => taken_back(&input_id),
            AgentEvent::UserMessage { text, input_id, .. } => {
                running.insert(chat.clone());
                if island {
                    if let Ok(mut view) = VIEW.lock() {
                        view.waiting.retain(|(id, _)| *id != input_id);
                    }
                    // What was asked before has its own answer already.
                    if !answer.trim().is_empty() {
                        finish_read(crate::tts::strip_audio_tags(&answer).into_owned(), "done");
                    }
                    read_item(&text);
                    answer.clear();
                }
            }
            // (What a command says is no answer to the question the turn works on.)
            AgentEvent::Message { kind, text, tool_events, side_channel: false, role, .. } => {
                if island {
                    if kind.as_deref() == Some("tool_hint") {
                        let name = tool_events.first().map(|t| t.name.clone()).unwrap_or_default();
                        let label = if name.is_empty() { text } else { name };
                        let short: String = label.chars().take(24).collect();
                        if let Ok(mut view) = VIEW.lock() {
                            view.label = if vi() { format!("Đang dùng {short}…") } else { format!("Using {short}…") };
                        }
                        page_changed();
                    } else if answer_phase || role.as_deref() == Some("assistant") {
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
                    finish_read(text.clone(), st);
                    // The answer as a notice, so it shows even with the page closed.
                    let first: String = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("").chars().take(140).collect();
                    // (Its button leads to the page it was asked on.)
                    let _ = tx.send(json!({ "type": "alert", "title": "PUNI", "body": first, "page": "punibot" }));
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
    fn a_notice_opens_its_chat_and_the_page_the_islands() {
        assert_eq!(chat_to_open(&json!({"type": "open_app", "chat": "chat-1"})), "chat-1");
        assert_eq!(chat_to_open(&json!({"type": "open_app", "chat": ""})), "");
        assert!(chat_to_open(&json!({"type": "open_app"})).starts_with("island-"));
    }

    #[test]
    fn windows_notifications_of_the_island_are_read() {
        let notice = |title: &str, body: &str, sound| Notice { title: title.into(), body: body.into(), sound };
        assert_eq!(parse_notice(&json!({"type": "notify", "title": "Việc đến hạn", "body": "Gọi mẹ", "sound": true})), Some(notice("Việc đến hạn", "Gọi mẹ", true)));
        assert_eq!(parse_notice(&json!({"type": "notify", "title": "Nhắc họp", "body": "", "sound": false})), Some(notice("Nhắc họp", "", false)));
        assert_eq!(parse_notice(&json!({"type": "notify", "title": " "})), None);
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

    /// There is one page: the tests that look at it take turns.
    static ONE_PAGE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// The page with these questions, the newest last, as `handle` lays them down.
    fn asked(questions: &[&str]) {
        let mut v = VIEW.lock().unwrap();
        *v = View::default();
        for q in questions {
            v.items.insert(0, (q.to_string(), String::new(), "running"));
        }
    }

    /// Something that listens to the bus of a state of its own.
    async fn watched() -> (Arc<AppState>, mpsc::UnboundedReceiver<Value>, tokio::task::JoinHandle<()>) {
        let db = crate::db::DbStore::open(std::path::Path::new(":memory:")).unwrap();
        let state = AppState::new(crate::config::Config::default(), db);
        let (tx, notices) = mpsc::unbounded_channel();
        let watcher = tokio::spawn(watch_bus(state.clone(), tx));
        while state.events.receiver_count() == 0 {
            tokio::task::yield_now().await;
        }
        (state, notices, watcher)
    }

    fn reads(text: &str) -> Value {
        json!({ "event": "user_message", "text": text })
    }

    fn says(text: &str) -> Value {
        json!({ "event": "stream_end", "text": text })
    }

    fn ends() -> Value {
        json!({ "event": "turn_end", "outcome": "completed" })
    }

    /// The answers on the page, the newest first, once these events are through.
    async fn answers(questions: &[&str], events: Vec<Value>) -> Vec<(String, String)> {
        asked(questions);
        let (state, mut notices, watcher) = watched().await;
        for ev in &events {
            state.send_to_chat(&chat_id(), ev).await;
        }
        // Each end of a turn is told once it has been dealt with.
        for _ in events.iter().filter(|e| e["event"] == "turn_end") {
            tokio::time::timeout(std::time::Duration::from_secs(5), notices.recv()).await.unwrap().unwrap();
        }
        watcher.abort();
        let s = |v: &Value| v.as_str().unwrap().to_string();
        view_json()["items"].as_array().unwrap().iter().map(|i| (s(&i["a"]), s(&i["state"]))).collect()
    }

    #[tokio::test]
    async fn the_page_state_follows_questions_and_answers() {
        let _one = ONE_PAGE.lock().await;
        asked(&["hi"]);
        assert_eq!(view_json()["items"][0]["state"], "running");
        // An answer comes without the words for a voice, also where none is set up,
        // and with its own words in brackets.
        let (state, mut notices, watcher) = watched().await;
        for ev in [reads("hi"), says("[laughs] Dear [name]"), ends()] {
            state.send_to_chat(&chat_id(), &ev).await;
        }
        assert_eq!(notices.recv().await.unwrap()["body"], "Dear [name]");
        watcher.abort();
        assert_eq!(view_json()["items"][0], json!({ "q": "hi", "a": "Dear [name]", "state": "done" }));
    }

    #[tokio::test]
    async fn the_end_of_a_turn_leaves_no_question_open() {
        let _one = ONE_PAGE.lock().await;
        let pair = |a: &str, s: &str| (a.to_string(), s.to_string());
        let points_on = |i: &(String, String)| i.1 == "done" && (i.0.contains("câu hỏi ngay sau") || i.0.contains("the next question"));

        // Both read before the answer: it stands with the newest one.
        let got = answers(&["Q1", "Q2", "Q3"], vec![reads("Q1"), reads("Q2"), reads("Q3"), says("Cả ba."), ends()]).await;
        assert_eq!(got[0], pair("Cả ba.", "done"));
        assert!(points_on(&got[1]) && points_on(&got[2]), "{got:?}");

        // Sent while the answer to the first was written: each has its own.
        // What a command says in between is not one.
        let status = json!({ "event": "message", "side_channel": true, "text": "Model: x" });
        let got = answers(&["Q1", "Q2"], vec![reads("Q1"), status, says("Một."), reads("Q2"), says("Hai."), ends()]).await;
        assert_eq!(got, [pair("Hai.", "done"), pair("Một.", "done")]);

        // Sent too late for the turn: it waits for the next one, which answers it.
        let first = vec![reads("Q1"), says("Một."), ends()];
        assert_eq!(answers(&["Q1", "Q2"], first.clone()).await, [pair("", "running"), pair("Một.", "done")]);
        let both = [first, vec![reads("Q2"), says("Hai."), ends()]].concat();
        assert_eq!(answers(&["Q1", "Q2"], both).await, [pair("Hai.", "done"), pair("Một.", "done")]);

        // The same words twice, a task behind a command, and words said to this
        // chat in PUNI's own window.
        let got = answers(&["tiếp", "tiếp", "/goal viết báo cáo"], vec![reads("tiếp"), says("1"), reads("tiếp"), says("2"), reads("viết báo cáo"), says("3"), ends()]).await;
        assert_eq!(got, [pair("3", "done"), pair("2", "done"), pair("1", "done")]);
        let got = answers(&["Q1"], vec![reads("Q1"), reads("thêm nữa"), says("Xong."), ends()]).await;
        assert_eq!(got, [pair("Xong.", "done")]);

        // A command that still runs has no part in the turn of a later question:
        // its own end comes. One that is still filled in is read by the next turn.
        let second = vec![reads("Q2"), says("Hai."), ends()];
        assert_eq!(answers(&["!npm run build", "Q2"], second.clone()).await, [pair("Hai.", "done"), pair("", "running")]);
        close_item("!npm run build", "OK");
        assert_eq!(view_json()["items"][1], json!({ "q": "!npm run build", "a": "OK", "state": "done" }));
        let filled_in = [second, vec![reads("/bao-cao T7"), says("Báo cáo."), ends()]].concat();
        assert_eq!(answers(&["/bao-cao T7", "Q2"], filled_in).await, [pair("Hai.", "done"), pair("Báo cáo.", "done")]);

        // Taken back in PUNI's window while it waited: it is gone, the others stay.
        let waits = |id: &str, text: &str| json!({ "event": "input_queued", "input_id": id, "text": text });
        let back = json!({ "event": "input_unqueued", "input_id": "b" });
        let got = answers(&["Q1", "/plan Q2", "Q3"], vec![reads("Q1"), waits("b", "Q2"), waits("c", "Q3"), back, says("Một."), ends()]).await;
        assert_eq!(got, [pair("", "running"), pair("Một.", "done")]);
        assert_eq!(view_json()["items"][0]["q"], "Q3");

        // Stopped, and failed.
        let stop = json!({ "event": "turn_end", "outcome": "cancelled" });
        let got = answers(&["Q1", "Q2"], vec![reads("Q1"), reads("Q2"), stop]).await;
        assert!(got[0].1 == "error" && points_on(&got[1]), "{got:?}");
        let fail = json!({ "event": "turn_end", "outcome": "failed", "failure_message": "Mất mạng" });
        assert_eq!(answers(&["Q1"], vec![reads("Q1"), fail]).await, [pair("Mất mạng", "error")]);
    }

    /// A question of PUNI's that waits takes what is written on the island: no
    /// turn ends for it, and the question before it goes on. So does a command.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_answer_to_puni_and_a_command_leave_nothing_running() {
        let _one = ONE_PAGE.lock().await;
        asked(&["Q1"]);
        let (state, mut notices, watcher) = watched().await;
        let chat = chat_id();
        state.send_to_chat(&chat, &reads("Q1")).await;
        let (_never, stop) = tokio::sync::watch::channel(false);
        let (st, ch) = (state.clone(), chat.clone());
        let question = tokio::spawn(async move {
            crate::ask_user::run(&st, &ch, &json!({ "questions": [{ "question": "Tệp nào?", "options": ["a.txt", "b.txt"] }] }), stop).await
        });
        while crate::ask_user::pending(&chat).is_empty() {
            tokio::task::yield_now().await;
        }
        for said in ["cái thứ hai", "/todos"] {
            handle(&state, json!({ "type": "ask", "prompt": said })).await;
            for _ in 0..500 {
                if view_json()["items"][0]["state"] == "done" {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            let newest = view_json()["items"][0].clone();
            assert!(newest["q"] == said && newest["state"] == "done" && newest["a"] != "", "{newest}");
        }
        assert!(question.await.unwrap().unwrap().contains("cái thứ hai"));
        for ev in [says("Xong."), ends()] {
            state.send_to_chat(&chat, &ev).await;
        }
        notices.recv().await.unwrap();
        watcher.abort();
        let items = view_json()["items"].clone();
        assert_eq!(items[2], json!({ "q": "Q1", "a": "Xong.", "state": "done" }));
        assert!(items[1]["a"] != "Xong." && (items[0]["a"] == "Chat này chưa có danh sách việc." || items[0]["a"] == "This chat has no task list."), "{items}");
    }

    /// It is seen nowhere else: PUNI's window shows it only while this chat is open.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_command_says_its_reply_on_the_page() {
        let _one = ONE_PAGE.lock().await;
        asked(&[]);
        let (state, _notices, watcher) = watched().await;
        watcher.abort();
        let mut replies = Vec::new();
        for command in ["/model", "/help", "/new"] {
            handle(&state, json!({ "type": "ask", "prompt": command })).await;
            for _ in 0..500 {
                if view_json()["items"][0]["state"] == "done" {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            replies.push(view_json()["items"][0]["a"].as_str().unwrap().to_string());
        }
        let [model, help, new] = &replies[..] else { panic!() };
        assert!((model.starts_with("Preset đang dùng: ") || model.starts_with("Active preset: ")) && !model.contains('`'), "{model}");
        // A long one ends with what to do for the rest, and has none of the marks.
        assert!(help.chars().count() == ANSWER_CHARS && (help.ends_with("PUNI.)") || help.ends_with("app.)")), "{help}");
        assert!(help.contains("\n/new: ") && !help.contains("**") && !help.contains('`') && !help.contains(" \n"), "{help}");
        assert_eq!(new, "OK", "it says nothing");
        asked(&[]);
    }

    #[test]
    fn the_last_reply_of_a_command_is_taken() {
        let (tx, mut rx) = tokio::sync::broadcast::channel(8);
        let mut hear = |events: Vec<(&str, Value)>| {
            for (chat, payload) in events {
                let _ = tx.send(crate::events::BusEvent { chat_id: Some(chat.into()), payload });
            }
            command_reply(&mut rx, "island-1", "/help")
        };
        let says = |text: &str| json!({ "event": "message", "side_channel": true, "text": text });
        let step = json!({ "event": "message", "kind": "tool_hint", "text": "ping" });
        assert_eq!(hear(vec![("island-1", says("Đang tóm tắt…")), ("chat-2", says("Khác")), ("island-1", says("Đã tóm tắt.")), ("chat-2", says("Khác")), ("island-1", step)]), "Đã tóm tắt.");
        assert_eq!(hear(vec![("chat-2", says("Khác"))]), "OK");
        // Also when much was said meanwhile, more than the bus holds.
        let many = (0..40).map(|_| ("chat-2", says("Khác"))).chain([("island-1", says("Xong."))]).collect();
        assert_eq!(hear(many), "Xong.");
        // The rest of one that is kept in the chat is there; the page says so itself.
        let long = "dài ".repeat(1_000);
        assert!(hear(vec![("island-1", says(&long))]).chars().count() == ANSWER_CHARS);
        let mut kept = says(&long);
        kept["id"] = json!("cmd-1");
        assert_eq!(hear(vec![("island-1", kept)]).len(), long.trim_end().len());
    }

    /// Typed again, `!deploy.bat` would send everything a second time.
    #[test]
    fn only_what_shows_something_is_to_be_typed_again() {
        for (command, again) in [
            ("/help", true),
            ("/skill", true),
            ("/rules", true),
            ("/memory", true),
            ("/memory tìm hoá đơn", true),
            ("/memory  undo ", false),
            ("/import", true),
            ("/import 3", false),
            ("/import sync", false),
            ("/skill disable pdf", false),
            ("/compact", false),
            ("/dream", false),
            ("/rewind 1", false),
            ("!type notes.md", false),
            ("!gui-thu.bat /help", false),
        ] {
            let (tx, mut rx) = tokio::sync::broadcast::channel(2);
            let mut says = |text: String| {
                let payload = json!({ "event": "message", "side_channel": true, "text": text });
                let _ = tx.send(crate::events::BusEvent { chat_id: Some("island-1".into()), payload });
                command_reply(&mut rx, "island-1", command)
            };
            let page = says("dài ".repeat(1_000));
            let (ends, other) = (["(Muốn xem hết, hãy gõ lệnh này trong app PUNI.)", "(To see it all, type this command in the PUNI app.)"], ["(Đây chỉ là phần đầu.)", "(This is only the first part.)"]);
            assert!(page.chars().count() == ANSWER_CHARS && (if again { ends } else { other }).iter().any(|e| page.ends_with(e)), "{command}: {page}");
            // One that is not cut says nothing of the kind.
            assert_eq!(says("ngắn".into()), "ngắn", "{command}");
        }
    }

    #[test]
    fn a_reply_loses_its_marks_and_nothing_else() {
        for (reply, page) in [
            ("Preset đang dùng: `main`. Có sẵn: main", "Preset đang dùng: main. Có sẵn: main"),
            ("**Cách dùng.** Gõ `/`  \n`/new`: mới", "Cách dùng. Gõ /\n/new: mới"),
            ("- [x] Một\n- [ ] Hai", "- [x] Một\n- [ ] Hai"),
            ("- Không sửa `src/**/*.rs`", "- Không sửa src/**/*.rs"),
            // What a program has printed stays as it is.
            ("```\n  **đậm** `x`  \n    a.txt\n```\n\nĐã dừng lệnh này.", "  **đậm** `x`  \n    a.txt\n\nĐã dừng lệnh này."),
            ("```\n\n```", ""),
            // Also when that has fences itself, one of them open, or a longer one around it.
            ("```\n# Ghi chú\n```python\nreturn 2**3\n```\n**Hết.**\nExit code: 0\n```\n\nĐã dừng `x`.", "# Ghi chú\n```python\nreturn 2**3\n```\n**Hết.**\nExit code: 0\n\nĐã dừng x."),
            ("```\n**a**\n```\n```", "**a**\n```"),
            ("````\n```\n**a**\n```\n````\n\n**Xong**", "```\n**a**\n```\n\nXong"),
            // An example inside a reply is no such print.
            ("Gọi **nó**:\n\n```\nx ** y\n```\n**Hết**", "Gọi nó:\n\nx ** y\nHết"),
            ("`/new`: **mới**", "/new: mới"),
        ] {
            assert_eq!(plain(reply), page);
        }
    }

    /// What waits goes with the conversation, whoever ends that; a command that runs
    /// goes on there.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_new_conversation_leaves_no_question_waiting() {
        let _one = ONE_PAGE.lock().await;
        let (state, _notices, watcher) = watched().await;
        let chat = chat_id();
        let page = || -> Vec<(String, String)> {
            let words = |v: &Value| v.as_str().unwrap().to_string();
            view_json()["items"].as_array().unwrap().iter().map(|i| (words(&i["q"]), words(&i["state"]))).collect()
        };
        for on_the_island in [true, false] {
            asked(&["!npm run build", "Q1", "Q2"]);
            for text in ["Q1", "Q2"] {
                let input = crate::agent::TurnInput::user(text.into(), vec![], vec![]);
                let queued = json!({ "event": "input_queued", "input_id": input.input_id.clone(), "text": text });
                state.pending.lock().unwrap().entry(chat.clone()).or_default().push(input);
                state.send_to_chat(&chat, &queued).await;
            }
            let mut left = vec![("!npm run build".to_string(), "running".to_string())];
            if on_the_island {
                handle(&state, json!({ "type": "ask", "prompt": "/new" })).await;
                left.insert(0, ("/new".into(), "done".into()));
            } else {
                crate::commands::end_conversation(&state, &chat, &crate::events::local_session_key(&chat), std::time::Duration::ZERO).await;
            }
            for _ in 0..500 {
                if page() == left {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert_eq!(page(), left);
        }
        watcher.abort();
        asked(&[]);
    }

    /// `MAX_BYTES` in island-daozai/spike/source_read.rs is 128 KB: a longer page
    /// counts as offline, and nothing could be asked there any more.
    #[tokio::test]
    async fn the_page_stays_small_whatever_the_answers_are() {
        let _one = ONE_PAGE.lock().await;
        let size = |answer: &str| {
            asked(&["?"; KEEP]);
            for item in VIEW.lock().unwrap().items.iter_mut() {
                (item.0, item.1, item.2) = ("câu hỏi \"dài\"\n".repeat(400), answer.to_string(), "done");
            }
            let req = http::Request { method: "GET".into(), path: "/island/status".into(), query: "key=k".into(), ..Default::default() };
            let http::Reply::Full { status: 200, body, .. } = page(&req, "k") else { panic!("no page") };
            (body.len(), view_json()["items"][0].clone())
        };
        for answer in ["Một câu trả lời dài. ", "\"\\\n", "🦊", "\u{1b}[1m\u{7}x"] {
            let (bytes, item) = size(&answer.repeat(3_000));
            assert!(bytes < 96 * 1024, "{bytes} bytes of {answer:?}");
            let text = item["a"].as_str().unwrap();
            assert!(text.chars().count() <= ANSWER_CHARS && item["part"] == true);
            assert!(text.ends_with("PUNI.)") || text.ends_with("app.)"), "it says where the rest is");
            assert!(!text.contains(|c: char| c.is_control() && c != '\n'), "the island refuses those");
        }
        // One that fits goes as it is.
        let whole = "Dòng một\n\n- hai\t3\n".repeat(100);
        let item = size(&whole).1;
        assert!(item["a"] == whole.as_str() && item["part"].is_null());
        asked(&[]);
    }
}
