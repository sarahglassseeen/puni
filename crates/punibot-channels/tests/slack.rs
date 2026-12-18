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
    let body = match req.path.trim_start_matches("/api/") {
        "auth.test" => json!({ "ok": true, "user_id": "UBOT", "user": "punibot", "team": "Team" }),
        "apps.connections.open" => json!({ "ok": true, "url": ws_url }),
        "chat.postMessage" => json!({ "ok": true, "ts": "9.9" }),
        "conversations.replies" => json!({ "ok": true, "messages": [
            { "ts": "100.000", "user": "U2", "text": "earlier question" },
            { "ts": "101.000", "user": "U1", "text": "<@UBOT> and now?" },
        ] }),
        "files.getUploadURLExternal" => json!({ "ok": true, "upload_url": format!("{base}/upload"), "file_id": "F1" }),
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
    let id = format!("env-{}", ENVELOPES.fetch_add(1, std::sync::atomic::Ordering::SeqCst));
    send(ws, json!({ "envelope_id": id, "type": "events_api", "payload": { "event": event } })).await;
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
    let (state, log, mut socks) = start(json!({})).await;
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_dm_sender_gets_a_pairing_code() {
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
    let (state, log, mut socks) = start(json!({})).await;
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
    let (state, log, mut socks) = start(json!({})).await;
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
