//! The Slack driver against a fake Socket Mode WebSocket and a fake HTTP
//! server that plays both the Slack Web API (under `/api`) and the
//! OpenAI-compatible model (always answers "pong").

use futures_util::{SinkExt, StreamExt};
use punibot_core::channels::{register_driver, ChannelState};
use punibot_core::config::{Config, ProviderConfig};
use punibot_core::db::DbStore;
use punibot_core::state::AppState;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

fn home() -> &'static PathBuf {
    static H: OnceLock<PathBuf> = OnceLock::new();
    H.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("punibot-slack-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("workspace")).unwrap();
        std::env::set_var("PUNIBOT_HOME", &dir);
        dir
    })
}

/// Who is approved stands in one file of the data folder: tests that change it
/// take turns.
static PAIRING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// ---------------------------------------------------------------------------
// Fake HTTP server

#[derive(Clone, Debug)]
struct Req {
    path: String,
    body: String,
}

impl Req {
    /// JSON body, or form fields as a JSON object.
    fn params(&self) -> Value {
        if let Ok(v) = serde_json::from_str::<Value>(&self.body) {
            return v;
        }
        let mut m = serde_json::Map::new();
        for pair in self.body.split('&') {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            let decode = |s: &str| urlencoding::decode(&s.replace('+', " ")).map(|c| c.into_owned()).unwrap_or_default();
            m.insert(decode(k), json!(decode(v)));
        }
        Value::Object(m)
    }
}

type Log = Arc<Mutex<Vec<Req>>>;

fn sse_reply(text: &str) -> String {
    format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({ "choices": [{ "delta": { "content": text } }] }),
        json!({ "choices": [{ "delta": {}, "finish_reason": "stop" }] })
    )
}

/// The model plus the Slack Web API under `/api`.
fn route(req: &Req, base: &str, ws_url: &str) -> (u16, &'static str, String) {
    if req.path.starts_with("/v1/chat/completions") {
        return (200, "text/event-stream", sse_reply("pong"));
    }
    if req.path == "/upload" {
        return (200, "text/plain", "OK".into());
    }
    if req.path == "/slow.txt" {
        return (200, "text/plain", "the report".into());
    }
    let body = match req.path.trim_start_matches("/api/") {
        "auth.test" => json!({ "ok": true, "user_id": "UBOT", "user": "punibot", "team": "Team" }),
        "apps.connections.open" => json!({ "ok": true, "url": ws_url }),
        "chat.postMessage" => json!({ "ok": true, "ts": "9.9" }),
        "conversations.replies" => json!({ "ok": true, "messages": [
            { "ts": "100.000", "user": "U2", "text": "earlier question" },
            { "ts": "101.000", "user": "U1", "text": "<@UBOT> and now?" },
        ] }),
        // An app that may not send files.
        "files.getUploadURLExternal" if req.params()["filename"] == "refused.pdf" => json!({ "ok": false, "error": "missing_scope" }),
        "files.getUploadURLExternal" => json!({ "ok": true, "upload_url": format!("{base}/upload"), "file_id": "F1" }),
        "users.info" if req.params()["user"] == "U_AN" => json!({ "ok": true, "user": { "name": "an.nguyen", "profile": { "display_name": "An Nguyễn" } } }),
        "users.info" => json!({ "ok": false, "error": "missing_scope" }),
        "users.list" => json!({ "ok": true, "members": [{ "id": "U0LAN", "name": "lan", "profile": { "display_name": "Lan Phạm" } }] }),
        "conversations.list" => json!({ "ok": true, "channels": [{ "id": "C0GEN", "name": "general" }] }),
        "conversations.open" => json!({ "ok": true, "channel": { "id": req.params()["users"].as_str().unwrap_or("").replacen('U', "D", 1) } }),
        _ => json!({ "ok": true }),
    };
    (200, "application/json", body.to_string())
}

async fn http_server(ws_url: String) -> (String, Log) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let (l, b) = (log.clone(), base.clone());
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            tokio::spawn(serve(sock, l.clone(), b.clone(), ws_url.clone()));
        }
    });
    (base, log)
}

async fn serve(mut sock: TcpStream, log: Log, base: String, ws_url: String) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    let head_end = loop {
        let n = sock.read(&mut tmp).await.unwrap_or(0);
        if n == 0 {
            return;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let len = head
        .lines()
        .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
        .unwrap_or(0);
    while buf.len() < head_end + 4 + len {
        let n = sock.read(&mut tmp).await.unwrap_or(0);
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let mut first = head.lines().next().unwrap_or("").split_whitespace();
    let req = Req {
        path: first.nth(1).unwrap_or("").to_string(),
        body: String::from_utf8_lossy(&buf[head_end + 4..(head_end + 4 + len).min(buf.len())]).to_string(),
    };
    log.lock().unwrap().push(req.clone());
    // A file that takes its time, and an answer that does.
    if req.path == "/slow.txt" || (req.path.starts_with("/v1/") && req.body.contains("SLOWLY")) {
        tokio::time::sleep(Duration::from_millis(1000)).await;
    } else if req.path.starts_with("/v1/") && req.body.contains("take your time") {
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
    let (status, ctype, body) = route(&req, &base, &ws_url);
    let resp = format!("HTTP/1.1 {status} X\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
    let _ = sock.write_all(resp.as_bytes()).await;
    let _ = sock.shutdown().await;
}

/// Parameters of every call to a Web API method.
fn calls(log: &Log, method: &str) -> Vec<Value> {
    let path = format!("/api/{method}");
    log.lock().unwrap().iter().filter(|r| r.path == path).map(Req::params).collect()
}

fn posts_to(log: &Log, channel: &str) -> Vec<Value> {
    calls(log, "chat.postMessage").into_iter().filter(|p| p["channel"] == channel).collect()
}

/// The text of the `n`th message to a channel.
async fn post(log: &Log, channel: &str, n: usize) -> String {
    wait_for("a message", || posts_to(log, channel).get(n).map(|p| p["text"].as_str().unwrap_or("").to_string())).await
}

fn model_calls(log: &Log) -> Vec<String> {
    log.lock().unwrap().iter().filter(|r| r.path.starts_with("/v1/")).map(|r| r.body.clone()).collect()
}

async fn wait_for<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(v) = check() {
            return v;
        }
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// ---------------------------------------------------------------------------
// Fake Socket Mode server

type Sock = WebSocketStream<TcpStream>;

async fn socket_server() -> (String, mpsc::UnboundedReceiver<Sock>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            if let Ok(ws) = tokio_tungstenite::accept_async(sock).await {
                let _ = tx.send(ws);
            }
        }
    });
    (format!("ws://{addr}/link"), rx)
}

/// The next Socket Mode connection, greeted with `hello`.
async fn connect(rx: &mut mpsc::UnboundedReceiver<Sock>) -> Sock {
    let mut ws = tokio::time::timeout(Duration::from_secs(20), rx.recv()).await.expect("no Socket Mode connection").unwrap();
    send(&mut ws, json!({ "type": "hello", "num_connections": 1 })).await;
    ws
}

async fn send(ws: &mut Sock, v: Value) {
    ws.send(Message::Text(v.to_string().into())).await.unwrap();
}

static ENVELOPES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Send an event and check that the client acknowledges it.
async fn event(ws: &mut Sock, event: Value) {
    envelope(ws, "events_api", json!({ "event": event })).await
}

async fn envelope(ws: &mut Sock, kind: &str, payload: Value) {
    let id = format!("env-{}", ENVELOPES.fetch_add(1, std::sync::atomic::Ordering::SeqCst));
    send(ws, json!({ "envelope_id": id, "type": kind, "payload": payload })).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        match tokio::time::timeout_at(deadline, ws.next()).await.expect("no ack") {
            Some(Ok(Message::Text(t))) => {
                let v: Value = serde_json::from_str(t.as_str()).unwrap();
                assert_eq!(v, json!({ "envelope_id": id }));
                return;
            }
            Some(Ok(_)) => {}
            other => panic!("client went away: {other:?}"),
        }
    }
}

// ---------------------------------------------------------------------------
// App state

async fn start(extra: Value) -> (Arc<AppState>, Log, mpsc::UnboundedReceiver<Sock>) {
    let (ws_url, socks) = socket_server().await;
    let (http, log) = http_server(ws_url).await;
    let root = home().join(uuid::Uuid::new_v4().simple().to_string());
    let ws = root.join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let mut cfg = Config::default();
    cfg.agents.defaults.workspace = ws.to_string_lossy().to_string();
    cfg.agents.defaults.model = "fake-model".into();
    cfg.agents.defaults.provider = "custom".into();
    cfg.providers.insert(
        "custom".into(),
        ProviderConfig { api_base: Some(format!("{http}/v1")), api_key: Some("test".into()), ..Default::default() },
    );
    let mut section = json!({ "enabled": true, "botToken": "xoxb-test", "appToken": "xapp-test", "apiBase": format!("{http}/api") });
    for (k, v) in extra.as_object().unwrap() {
        section[k] = v.clone();
    }
    cfg.channels.insert("slack".into(), section);
    let db = DbStore::open(&root.join("sessions.sqlite3")).unwrap();
    let state = AppState::new(cfg.clone(), db);
    register_driver(Arc::new(punibot_channels::slack::Factory));
    state.channels.sync_channel(&state, &cfg, "slack").await;
    (state, log, socks)
}

async fn wait_running(state: &Arc<AppState>) -> String {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let s = state.channels.status("slack").await;
        if s.state == ChannelState::Running {
            return s.detail.unwrap_or_default();
        }
        assert!(tokio::time::Instant::now() < deadline, "channel never ran: {s:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn dm(user: &str, channel: &str, text: &str, ts: &str) -> Value {
    json!({ "type": "message", "user": user, "channel": channel, "channel_type": "im", "text": text, "ts": ts })
}

// ---------------------------------------------------------------------------
// Tests

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn open_dm_gets_a_reply_with_reactions() {
    let (state, log, mut socks) = start(json!({ "dm": { "policy": "open" } })).await;
    let mut ws = connect(&mut socks).await;
    assert_eq!(wait_running(&state).await, "bot @punibot in Team");

    event(&mut ws, dm("U1", "D0X1", "ping", "1700.0001")).await;
    let posts = wait_for("the reply", || Some(posts_to(&log, "D0X1")).filter(|p| !p.is_empty())).await;
    assert_eq!(posts[0]["text"], "pong");
    assert!(posts[0].get("thread_ts").is_none(), "DM roots are not threaded: {posts:?}");
    // 👀 while working, ✅ when done.
    wait_for("the done reaction", || {
        calls(&log, "reactions.add").iter().any(|p| p["name"] == "white_check_mark" && p["timestamp"] == "1700.0001").then_some(())
    })
    .await;
    assert!(calls(&log, "reactions.add").iter().any(|p| p["name"] == "eyes"));
    assert!(calls(&log, "reactions.remove").iter().any(|p| p["name"] == "eyes"));
    state.channels.stop_all().await;
}

/// The owner filled in the two tokens and nothing else, or picked the default
/// from the list: colleagues are asked for a pairing code, as on every other
/// channel.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nobody_is_let_in_unseen_by_default() {
    let _turn = PAIRING.lock().await;
    for (who, access) in [("U_NEW", json!({})), ("U_NEWER", json!({ "groupPolicy": "mention" }))] {
        let (state, log, mut socks) = start(access).await;
        let mut ws = connect(&mut socks).await;
        wait_running(&state).await;

        // The mention first: were it answered, that would show before the DM's reply.
        event(&mut ws, json!({ "type": "app_mention", "user": who, "channel": "C0X5", "text": "<@UBOT> what is in the owner's mail?", "ts": "5.0" })).await;
        event(&mut ws, dm(who, "D0X5", "hello?", "5.1")).await;
        let posts = wait_for("the pairing reply", || Some(posts_to(&log, "D0X5")).filter(|p| !p.is_empty())).await;
        let text = posts[0]["text"].as_str().unwrap();
        assert!(text.contains("pairing code") && !text.contains("/pairing"), "{text}");
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert!(model_calls(&log).is_empty() && posts_to(&log, "C0X5").is_empty(), "{:?}", posts_to(&log, "C0X5"));

        // Once the owner has approved the code, both are answered.
        let waiting = punibot_core::pairing::list_payload();
        let code = waiting["requests"].as_array().unwrap().iter().find(|r| r["sender_id"] == who).unwrap()["code"].as_str().unwrap().to_string();
        punibot_core::pairing::approve_code(&code).unwrap();
        event(&mut ws, dm(who, "D0X5", "hello again", "5.2")).await;
        wait_for("the reply", || posts_to(&log, "D0X5").iter().any(|p| p["text"] == "pong").then_some(())).await;
        event(&mut ws, json!({ "type": "app_mention", "user": who, "channel": "C0X5", "text": "<@UBOT> hi", "ts": "5.3" })).await;
        wait_for("the reply in the channel", || posts_to(&log, "C0X5").iter().any(|p| p["text"] == "pong").then_some(())).await;
        state.channels.stop_all().await;
    }
}

/// `*` and `open` are everybody, and a channel the owner names is let in as a whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn everybody_is_let_in_when_the_owner_says_so() {
    for (i, access) in [json!({ "allowFrom": ["*"] }), json!({ "groupPolicy": "open", "dm": { "policy": "open" } }), json!({ "groupPolicy": "allowlist", "groupAllowFrom": ["C0Y1"], "dm": { "allowFrom": ["*"] } })].into_iter().enumerate() {
        let (state, log, mut socks) = start(access.clone()).await;
        let mut ws = connect(&mut socks).await;
        wait_running(&state).await;
        event(&mut ws, dm("U_ANY", "D0Y1", "ping", &format!("6{i}.0"))).await;
        event(&mut ws, json!({ "type": "app_mention", "user": "U_ANY", "channel": "C0Y1", "text": "<@UBOT> ping", "ts": format!("6{i}.1") })).await;
        for channel in ["D0Y1", "C0Y1"] {
            let posts = wait_for("the reply", || Some(posts_to(&log, channel)).filter(|p| !p.is_empty())).await;
            assert_eq!(posts[0]["text"], "pong", "{access} in {channel}");
        }
        state.channels.stop_all().await;
    }
}

/// A channel that is let in as a whole does not decide who else gets in.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pairing_is_not_for_a_channel() {
    punibot_core::island::set_lang("en");
    let _turn = PAIRING.lock().await;
    let (state, log, mut socks) = start(json!({ "groupPolicy": "allowlist", "groupAllowFrom": ["C0Z1"], "dm": { "allowFrom": ["U_BOSS"] } })).await;
    let mut ws = connect(&mut socks).await;
    wait_running(&state).await;
    let code = punibot_core::pairing::generate_or_get_code("slack", "U_MATE");

    event(&mut ws, json!({ "type": "message", "user": "U_MATE", "channel": "C0Z1", "channel_type": "channel", "text": format!("/pairing approve {code}"), "ts": "7.0" })).await;
    let refused = post(&log, "C0Z1", 0).await;
    assert!(refused.contains("PUNI app") && !refused.contains(&code), "{refused}");
    assert!(!punibot_core::pairing::is_approved("slack", "U_MATE"));

    // The boss, whose id stands in `dm.allowFrom`, can do it in private.
    event(&mut ws, dm("U_BOSS", "D0Z1", &format!("/pairing approve {code}"), "7.1")).await;
    assert!(post(&log, "D0Z1", 0).await.contains("approved"));
    assert!(punibot_core::pairing::is_approved("slack", "U_MATE"));
    assert!(model_calls(&log).is_empty());
    state.channels.stop_all().await;
}

/// What Settings shows as the default is what the driver does.
#[test]
fn the_form_shows_the_real_defaults() {
    let m = punibot_core::channels::settings::manifest("slack").unwrap();
    let of = |field: &str| m.fields.iter().find(|f| f.field == field).unwrap();
    assert_eq!(of("dm.policy").default_text(), "allowlist");
    assert_eq!(of("groupPolicy").default_text(), "mention");
    assert_eq!(of("groupPolicy").choices, ["allowlist", "mention", "open"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_dm_sender_gets_a_pairing_code() {
    let _turn = PAIRING.lock().await;
    let (state, log, mut socks) = start(json!({ "dm": { "policy": "allowlist", "allowFrom": ["U_OK"] } })).await;
    let mut ws = connect(&mut socks).await;
    wait_running(&state).await;

    event(&mut ws, dm("U_STRANGER", "D0X2", "hello?", "1700.0002")).await;
    let posts = wait_for("the pairing reply", || Some(posts_to(&log, "D0X2")).filter(|p| !p.is_empty())).await;
    assert!(posts[0]["text"].as_str().unwrap().contains("pairing code"), "{posts:?}");
    assert!(model_calls(&log).is_empty());
    state.channels.stop_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn channel_messages_need_a_mention_and_are_answered_once_in_a_thread() {
    let (state, log, mut socks) = start(json!({ "allowFrom": ["U1"] })).await;
    let mut ws = connect(&mut socks).await;
    wait_running(&state).await;

    let plain = json!({ "type": "message", "user": "U1", "channel": "C0X1", "channel_type": "channel", "text": "just chatting", "ts": "1.0" });
    event(&mut ws, plain).await;
    // Slack sends both events for one mention.
    let text = "<@UBOT> what's up";
    event(&mut ws, json!({ "type": "message", "user": "U1", "channel": "C0X1", "channel_type": "channel", "text": text, "ts": "2.0" })).await;
    event(&mut ws, json!({ "type": "app_mention", "user": "U1", "channel": "C0X1", "text": text, "ts": "2.0" })).await;

    let posts = wait_for("the reply", || Some(posts_to(&log, "C0X1")).filter(|p| !p.is_empty())).await;
    assert_eq!(posts[0]["text"], "pong");
    assert_eq!(posts[0]["thread_ts"], "2.0");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(posts_to(&log, "C0X1").len(), 1);
    let prompts = model_calls(&log);
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].contains("what's up") && !prompts[0].contains("<@UBOT>") && !prompts[0].contains("just chatting"));
    state.channels.stop_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn joining_a_thread_brings_its_context() {
    let (state, log, mut socks) = start(json!({ "groupPolicy": "open" })).await;
    let mut ws = connect(&mut socks).await;
    wait_running(&state).await;

    let ev = json!({ "type": "app_mention", "user": "U1", "channel": "C0X2", "text": "<@UBOT> and now?", "ts": "101.000", "thread_ts": "100.000" });
    event(&mut ws, ev).await;
    let posts = wait_for("the reply", || Some(posts_to(&log, "C0X2")).filter(|p| !p.is_empty())).await;
    assert_eq!(posts[0]["thread_ts"], "100.000");
    let replies = calls(&log, "conversations.replies");
    assert_eq!(replies[0]["ts"], "100.000");
    assert_eq!(replies[0]["limit"], "20");
    let prompt = &model_calls(&log)[0];
    assert!(prompt.contains("Slack thread context before this mention:") && prompt.contains("- <@U2>: earlier question"), "{prompt}");
    state.channels.stop_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnect_message_reconnects() {
    let (state, log, mut socks) = start(json!({ "allowFrom": ["U1"] })).await;
    let mut ws = connect(&mut socks).await;
    wait_running(&state).await;
    send(&mut ws, json!({ "type": "disconnect", "reason": "refresh_requested" })).await;

    let mut ws2 = connect(&mut socks).await;
    assert_eq!(calls(&log, "apps.connections.open").len(), 2);
    event(&mut ws2, dm("U1", "D0X3", "ping", "3.0")).await;
    let posts = wait_for("the reply", || Some(posts_to(&log, "D0X3")).filter(|p| !p.is_empty())).await;
    assert_eq!(posts[0]["text"], "pong");
    drop(ws);
    state.channels.stop_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn files_use_the_external_upload_flow() {
    let (state, log, mut socks) = start(json!({})).await;
    let _ws = connect(&mut socks).await;
    wait_running(&state).await;
    let file = home().join(format!("{}.txt", uuid::Uuid::new_v4().simple()));
    std::fs::write(&file, "report").unwrap();

    let sent = punibot_core::channels::send_outbound(&state, "slack", "C0X9", "**Here** it is", &[file], &[vec!["OK".into()]]).await;
    assert!(sent.is_ok(), "{sent:?}");
    let posts = posts_to(&log, "C0X9");
    assert_eq!(posts[0]["text"], "*Here* it is");
    assert_eq!(posts[0]["blocks"][1]["elements"][0]["value"], "OK");
    assert_eq!(calls(&log, "files.getUploadURLExternal")[0]["length"], "6");
    assert!(log.lock().unwrap().iter().any(|r| r.path == "/upload" && r.body.contains("report")));
    let done = &calls(&log, "files.completeUploadExternal")[0];
    assert_eq!(done["channel_id"], "C0X9");
    assert!(done["files"].as_str().unwrap().contains("F1"));
    state.channels.stop_all().await;
}

/// The words are there, the file is not: whoever sent it hears why, once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_that_cannot_go_is_told() {
    let (state, log, mut socks) = start(json!({})).await;
    let _ws = connect(&mut socks).await;
    wait_running(&state).await;
    let dir = home().join(uuid::Uuid::new_v4().simple().to_string());
    std::fs::create_dir_all(&dir).unwrap();
    let files = [dir.join("refused.pdf"), dir.join("small.txt")];
    for f in &files {
        std::fs::write(f, "x").unwrap();
    }
    let e = punibot_core::channels::send_outbound(&state, "slack", "C0XA", "Here is the report", &files, &[]).await.unwrap_err();
    assert!(e.starts_with("The message went out, but without refused.pdf (") && e.contains("files:write") && !e.contains("small.txt"), "{e}");
    assert_eq!((posts_to(&log, "C0XA").len(), calls(&log, "files.completeUploadExternal").len()), (1, 1));
    let e = punibot_core::channels::send_outbound(&state, "slack", "C0XB", "", &files[..1], &[]).await.unwrap_err();
    assert!(e.starts_with("Nothing was sent: refused.pdf (") && posts_to(&log, "C0XB").is_empty(), "{e}");
    state.channels.stop_all().await;
}

/// A question that comes right behind a file is about that file, and the model
/// reads it as it was typed (Slack sends `&amp;` for `&`). `/stop` waits for no
/// file: where nothing runs, neither the file nor the order from before it goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_question_comes_behind_its_file_and_as_typed() {
    punibot_core::island::set_lang("en");
    let (state, log, mut socks) = start(json!({ "allowFrom": ["U1"] })).await;
    let mut ws = connect(&mut socks).await;
    wait_running(&state).await;
    let api = state.config.read().await.channels["slack"]["apiBase"].as_str().unwrap().to_string();
    let file = |mut event: Value| {
        event["subtype"] = json!("file_share");
        event["files"] = json!([{ "id": "F9", "name": "report.txt", "url_private_download": format!("{}/slow.txt", api.trim_end_matches("/api")) }]);
        event
    };
    event(&mut ws, file(dm("U1", "D0F1", "the figures of May", "30.0"))).await;
    event(&mut ws, dm("U1", "D0F1", "is a &lt; b &amp;&amp; c in it? See <https://x.io/?a=1&amp;b=2>", "30.1")).await;
    event(&mut ws, file(dm("U1", "D0F2", "the figures of June", "31.0"))).await;
    event(&mut ws, dm("U1", "D0F2", "tidy up by them", "31.1")).await;
    event(&mut ws, dm("U1", "D0F2", "/stop", "31.2")).await;
    event(&mut ws, dm("U1", "D0F2", "how are you?", "31.3")).await;
    // In a thread a stranger wants to stop it: his word is not heard.
    let thread = |user: &str, text: &str, ts: &str| json!({ "type": "app_mention", "user": user, "channel": "C0F3", "text": format!("<@UBOT> {text}"), "ts": ts, "thread_ts": "32.0" });
    event(&mut ws, file(thread("U1", "the figures of July", "32.1"))).await;
    event(&mut ws, thread("U1", "sum them up", "32.2")).await;
    event(&mut ws, thread("U2", "/stop", "32.3")).await;

    for (file, question) in [("the figures of May", "is a < b && c in it? See"), ("the figures of July", "sum them up")] {
        let asked = wait_for("the question", || model_calls(&log).into_iter().find(|c| c.contains(question))).await;
        let at = |words: &str| asked.find(words).unwrap_or_else(|| panic!("no {words}: {asked}"));
        assert!(at(file) < at(question) && at("report.txt") < at(question), "{asked}");
        assert!(!question.ends_with("See") || at("https://x.io/?a=1&b=2") > at(question), "{asked}");
    }
    // (Answered before the file was there.)
    let first = post(&log, "D0F2", 0).await;
    assert!(first.starts_with("Stopped. Messages sent earlier"), "{first}");
    wait_for("the next question", || model_calls(&log).iter().any(|c| c.contains("how are you?")).then_some(())).await;
    assert!(model_calls(&log).iter().all(|c| !c.contains("tidy up by them") && !c.contains("the figures of June")));
    assert!(posts_to(&log, "C0F3").iter().all(|p| p["text"] == "pong"));
    state.channels.stop_all().await;
}

async fn at_work(state: &Arc<AppState>, thread: &str) -> bool {
    punibot_core::sessions::is_running(state, &format!("slack:C0S1:{thread}")).await
}

async fn has_ended(state: &Arc<AppState>, thread: &str) {
    for _ in 0..500 {
        if !at_work(state, thread).await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{thread} goes on");
}

/// Every message at the top of a channel begins a thread of its own. A command there
/// is about the work that runs beside it, one in a thread about that thread.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_at_the_top_of_a_channel() {
    use punibot_core::goals;
    punibot_core::island::set_lang("en");
    let (state, log, mut socks) = start(json!({ "allowFrom": ["*"] })).await;
    let mut ws = connect(&mut socks).await;
    wait_running(&state).await;
    let says = |who: &str, words: &str, ts: &str, thread: Option<&str>| json!({ "type": "app_mention", "user": who, "channel": "C0S1", "text": format!("<@UBOT> {words}"), "ts": ts, "thread_ts": thread });
    let heard = async |thread: &str, part: &str| {
        let here = |p: &Value| p["thread_ts"] == thread && p["text"].as_str().is_some_and(|t| t.contains(part));
        wait_for(part, || posts_to(&log, "C0S1").into_iter().find(here)).await["text"].as_str().unwrap().to_string()
    };

    event(&mut ws, says("U_AN", "tidy the reports, take your time", "50.1", None)).await;
    event(&mut ws, says("U_BINH", "write the letter, take your time", "50.2", None)).await;
    for order in ["tidy the reports", "write the letter"] {
        wait_for(order, || model_calls(&log).iter().any(|c| c.contains(order)).then_some(())).await;
    }
    // Somebody else has to say which of the two he means.
    event(&mut ws, says("U_NEW", "/stop", "50.3", None)).await;
    let list = heard("50.3", "PUNI is working on 2 things here").await;
    for part in ["An Nguyễn: tidy the reports", "write the letter", "write in its thread: @punibot /stop"] {
        assert!(list.contains(part), "{part}: {list}");
    }
    assert!(at_work(&state, "50.1").await && at_work(&state, "50.2").await);
    event(&mut ws, says("U_NEW", "/stop", "50.4", Some("50.2"))).await;
    heard("50.2", "Stopped.").await;
    has_ended(&state, "50.2").await;
    assert!(at_work(&state, "50.1").await);
    // An stops his own from the top. His thread keeps the way to it.
    event(&mut ws, says("U_AN", "/stop", "50.5", None)).await;
    heard("50.5", "Stopped.").await;
    has_ended(&state, "50.1").await;
    let target = punibot_core::channels::stored_target(&state, "slack:C0S1:50.1").unwrap();
    assert_eq!((target.meta_str("thread_ts"), target.meta_str("sender_id")), (Some("50.1"), Some("U_AN")));

    // Nothing runs any more, and an order begins a thread of its own as before.
    event(&mut ws, says("U_AN", "/stop", "50.6", None)).await;
    heard("50.6", "Nothing is running.").await;
    event(&mut ws, says("U_AN", "hello", "50.7", None)).await;
    heard("50.7", "pong").await;
    let asked = model_calls(&log).into_iter().find(|c| c.contains("[from An Nguyễn] hello")).unwrap();
    assert!(!asked.contains("take your time"), "{asked}");
    has_ended(&state, "50.7").await;

    // Below PUNI's reply to a command nobody has talked yet: there it is about the work
    // beside it as well, but `/new` empties nothing. In a talk it is about that one.
    event(&mut ws, says("U_AN", "sort the photos, take your time", "50.8", None)).await;
    wait_for("the photos", || model_calls(&log).iter().any(|c| c.contains("sort the photos")).then_some(())).await;
    let goal = goals::Goal { objective: "tidy the reports".into(), status: "blocked".into(), ..Default::default() };
    goals::write_goal(&state, "slack:C0S1:50.1", Some(&goal));
    event(&mut ws, says("U_AN", "/goal", "50.9", None)).await;
    heard("50.9", "Goal (blocked): tidy the reports").await;
    event(&mut ws, says("U_AN", "/stop", "51.1", Some("50.7"))).await;
    heard("50.7", "Nothing is running.").await;
    event(&mut ws, says("U_AN", "/cancel_goal", "51.2", Some("50.9"))).await;
    heard("50.9", "Goal cancelled.").await;
    assert!(goals::read_goal(&state, "slack:C0S1:50.1").is_none());
    event(&mut ws, says("U_AN", "/new", "51.3", Some("50.9"))).await;
    heard("50.9", "New conversation started.").await;
    assert!(at_work(&state, "50.8").await);
    event(&mut ws, says("U_AN", "/stop", "51.4", Some("50.9"))).await;
    heard("50.9", "Stopped.").await;
    has_ended(&state, "50.8").await;
    state.channels.stop_all().await;
}

/// Two threads of a channel are answered side by side, and each question keeps
/// its own mark, also when more was written below it meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_thread_has_its_own_mark() {
    let (state, log, mut socks) = start(json!({ "allowFrom": ["U1"] })).await;
    let mut ws = connect(&mut socks).await;
    wait_running(&state).await;
    for (text, ts, thread) in [("SLOWLY one", "40.1", None), ("SLOWLY two", "40.2", None), ("and this", "40.3", Some("40.1"))] {
        event(&mut ws, json!({ "type": "app_mention", "user": "U1", "channel": "C0M1", "text": format!("<@UBOT> {text}"), "ts": ts, "thread_ts": thread })).await;
    }
    let marks = |method: &str, name: &str| -> Vec<String> {
        let mut of: Vec<String> = calls(&log, method).iter().filter(|p| p["name"] == name).map(|p| p["timestamp"].as_str().unwrap_or("").to_string()).collect();
        of.sort();
        of
    };
    wait_for("both marks", || (marks("reactions.add", "white_check_mark").len() > 1).then_some(())).await;
    assert_eq!(marks("reactions.add", "white_check_mark"), ["40.1", "40.2"]);
    assert_eq!(marks("reactions.remove", "eyes"), ["40.1", "40.2"]);
    state.channels.stop_all().await;
}

/// A button answers in the conversation that offered it. In a direct message it
/// began a new one, where nobody knew what "Yes" was about.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_button_answers_where_it_was_offered() {
    let mention = |channel: &str| json!({ "type": "app_mention", "user": "U1", "channel": channel, "text": "<@UBOT> tidy up", "ts": "20.0" });
    for (settings, said, chat, thread) in [
        (json!({ "allowFrom": ["U1"] }), dm("U1", "D0B1", "tidy up", "20.0"), "D0B1", None),
        (json!({ "allowFrom": ["U1"] }), mention("C0B1"), "C0B1:20.0", Some("20.0")),
        (json!({ "allowFrom": ["U1"], "replyInThread": false }), mention("C0B2"), "C0B2", None),
    ] {
        let (state, log, mut socks) = start(settings).await;
        let mut ws = connect(&mut socks).await;
        wait_running(&state).await;
        let channel = chat.split(':').next().unwrap();
        event(&mut ws, said).await;
        assert_eq!(post(&log, channel, 0).await, "pong");
        let buttons = [vec!["Yes".to_string(), "No".to_string()]];
        punibot_core::channels::send_outbound(&state, "slack", chat, "Delete the old files?", &[], &buttons).await.unwrap();
        let offer = posts_to(&log, channel)[1].clone();
        assert_eq!(offer["thread_ts"].as_str(), thread, "{chat}");
        let row = offer["blocks"].as_array().unwrap().last().unwrap().clone();
        let mut message = json!({ "ts": "20.5" });
        if let Some(t) = thread {
            message["thread_ts"] = json!(t);
        }
        let press = |who: &str, block: &Value| {
            json!({ "type": "block_actions", "user": { "id": who }, "channel": { "id": channel }, "message": message,
                "actions": [{ "type": "button", "block_id": block, "value": row["elements"][0]["value"] }] })
        };
        // It is not there for everybody.
        envelope(&mut ws, "interactive", press("U_NO", &row["block_id"])).await;
        envelope(&mut ws, "interactive", press("U1", &row["block_id"])).await;
        assert_eq!(post(&log, channel, 2).await, "pong");
        assert_eq!(posts_to(&log, channel)[2]["thread_ts"].as_str(), thread, "{chat}");
        let last = model_calls(&log).last().cloned().unwrap();
        assert!(last.contains("tidy up") && last.contains("Yes"), "{chat}: {last}");
        // A message of an older PUNI says nothing: a thread under it, as before.
        envelope(&mut ws, "interactive", press("U1", &json!("b7X"))).await;
        post(&log, channel, 3).await;
        let posts = posts_to(&log, channel);
        assert_eq!((posts.len(), posts[3]["thread_ts"].as_str()), (4, Some(thread.unwrap_or("20.5"))), "{chat}");
        state.channels.stop_all().await;
    }
}

/// Slack's events have only ids: the names are asked for, once for each person.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_model_reads_names_in_a_channel() {
    let (state, log, mut socks) = start(json!({ "allowFrom": ["*"] })).await;
    let mut ws = connect(&mut socks).await;
    wait_running(&state).await;
    for (i, (who, name)) in [("U_AN", "An Nguyễn"), ("U_AN", "An Nguyễn"), ("U_BINH", "U_BINH"), ("U_BINH", "U_BINH")].into_iter().enumerate() {
        event(&mut ws, json!({ "type": "app_mention", "user": who, "channel": "C0N1", "text": "<@UBOT> hi", "ts": format!("8.{i}") })).await;
        wait_for("the reply", || (posts_to(&log, "C0N1").len() > i).then_some(())).await;
        let last = model_calls(&log).last().cloned().unwrap();
        assert!(last.contains(&format!("[from {name}] hi")), "{last}");
    }
    // A button says only what his account is called: he keeps the name he had.
    let press = json!({ "type": "block_actions", "user": { "id": "U_AN", "name": "an.nguyen" }, "channel": { "id": "C0N1" }, "message": { "ts": "8.5" },
        "actions": [{ "type": "button", "block_id": "puni:", "value": "Phòng 2" }] });
    envelope(&mut ws, "interactive", press).await;
    wait_for("the reply", || (posts_to(&log, "C0N1").len() > 4).then_some(())).await;
    let last = model_calls(&log).last().cloned().unwrap();
    assert!(last.contains("[from An Nguyễn] Phòng 2"), "{last}");
    assert_eq!(calls(&log, "users.info").len(), 2);
    // In private there is nobody to tell apart.
    event(&mut ws, dm("U_AN", "D0N1", "ping", "9.0")).await;
    wait_for("the reply", || (!posts_to(&log, "D0N1").is_empty()).then_some(())).await;
    assert!(!model_calls(&log).last().unwrap().contains("[from "));
    state.channels.stop_all().await;
}

/// A message to somebody by name or id belongs to the chat he answers in. In a
/// channel the answer stands in a thread of its own; only a click comes back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_name_leads_to_the_chat_of_the_answer() {
    for (settings, answers) in [(json!({}), None), (json!({ "replyInThread": false }), Some("C0GEN"))] {
        let (state, log, mut socks) = start(settings).await;
        let _ws = connect(&mut socks).await;
        wait_running(&state).await;
        let (slack, _) = state.channels.get("slack").await.unwrap();
        for to in ["@lan", "Lan Phạm", "U0LAN", "<@U0LAN>", "D0LAN"] {
            assert_eq!(slack.chat_of(to, false).await.as_deref(), Some("D0LAN"), "{to}");
            punibot_core::channels::send_outbound(&state, "slack", to, "Mai 9h?", &[], &[]).await.unwrap();
        }
        assert_eq!(posts_to(&log, "D0LAN").len(), 5);
        for to in ["#general", "general", "<#C0GEN|general>", "C0GEN"] {
            assert_eq!(slack.chat_of(to, false).await.as_deref(), answers, "{to}");
            assert_eq!(slack.chat_of(to, true).await.as_deref(), Some("C0GEN"), "{to}");
            punibot_core::channels::send_outbound(&state, "slack", to, "Mai 9h?", &[], &[]).await.unwrap();
        }
        assert_eq!(posts_to(&log, "C0GEN").len(), 4);
        assert_eq!(slack.chat_of("nobody", false).await, None);
        assert!(punibot_core::channels::send_outbound(&state, "slack", "nobody", "Mai 9h?", &[], &[]).await.unwrap_err().contains("was not found"));
        state.channels.stop_all().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verify_checks_both_tokens() {
    let (state, log, _socks) = start(json!({ "enabled": false })).await;
    let cfg = state.config.read().await.clone();
    let section = cfg.channels["slack"].as_object().unwrap().clone();
    let ctx = punibot_core::channels::ChannelContext::new(state.clone(), "slack", section, &cfg);
    let factory = punibot_core::channels::driver("slack").unwrap();
    assert_eq!(factory.verify(&ctx).await.unwrap(), "bot @punibot in Team");
    assert_eq!(calls(&log, "apps.connections.open").len(), 1);
}
