//! The Discord driver against a fake gateway (WebSocket) and a fake HTTP
//! server that plays both the Discord REST API and the OpenAI-compatible
//! model (always answers "pong").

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
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

const BOT_ID: &str = "999";

fn home() -> &'static PathBuf {
    static H: OnceLock<PathBuf> = OnceLock::new();
    H.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("punibot-discord-test-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("workspace")).unwrap();
        std::env::set_var("PUNIBOT_HOME", &dir);
        dir
    })
}

// ---------------------------------------------------------------------------
// Fake HTTP server

#[derive(Clone, Debug)]
struct Req {
    method: String,
    path: String,
    body: String,
}

impl Req {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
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

/// The model plus the Discord REST API under `/api/v10`.
fn route(req: &Req, n: usize) -> (u16, &'static str, String) {
    if req.path.starts_with("/v1/chat/completions") {
        return (200, "text/event-stream", sse_reply("pong"));
    }
    let path = req.path.trim_start_matches("/api/v10");
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    match (req.method.as_str(), parts.as_slice()) {
        ("GET", ["channels", id]) => (200, "application/json", json!({ "id": id, "type": 0 }).to_string()),
        ("GET", ["users", "@me"]) => (200, "application/json", json!({ "id": BOT_ID, "username": "punitest" }).to_string()),
        // Too many changes of a message: twice "not yet", then it goes through.
        ("PATCH", ["channels", "C429", ..]) => {
            static ASKED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            match ASKED.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                0 | 1 => (429, "application/json", json!({ "message": "You are being rate limited.", "retry_after": 0.4 }).to_string()),
                _ => (200, "application/json", "{}".into()),
            }
        }
        // Somebody has deleted it meanwhile.
        ("PATCH", ["channels", "C404", ..]) => (404, "application/json", json!({ "message": "Unknown Message" }).to_string()),
        ("POST", ["channels", _, "messages"]) => (200, "application/json", json!({ "id": format!("m{n}") }).to_string()),
        _ => (204, "application/json", String::new()),
    }
}

async fn http_server() -> (String, Log) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let l = log.clone();
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            tokio::spawn(serve(sock, l.clone()));
        }
    });
    (format!("http://{addr}"), log)
}

async fn serve(mut sock: TcpStream, log: Log) {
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
        method: first.next().unwrap_or("").to_string(),
        path: first.next().unwrap_or("").to_string(),
        body: String::from_utf8_lossy(&buf[head_end + 4..(head_end + 4 + len).min(buf.len())]).to_string(),
    };
    let n = {
        let mut l = log.lock().unwrap();
        l.push(req.clone());
        l.len()
    };
    let (status, ctype, body) = route(&req, n);
    let resp = format!("HTTP/1.1 {status} X\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
    let _ = sock.write_all(resp.as_bytes()).await;
    let _ = sock.shutdown().await;
}

/// Message posts to a channel (the `content` of each).
fn posts(log: &Log, channel: &str) -> Vec<String> {
    let path = format!("/api/v10/channels/{channel}/messages");
    log.lock().unwrap().iter().filter(|r| r.method == "POST" && r.path == path).map(|r| r.json()["content"].as_str().unwrap_or("").to_string()).collect()
}

fn model_calls(log: &Log) -> Vec<Value> {
    log.lock().unwrap().iter().filter(|r| r.path.starts_with("/v1/")).map(Req::json).collect()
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
// Fake gateway

type Gw = WebSocketStream<TcpStream>;

async fn gateway() -> (String, mpsc::UnboundedReceiver<Gw>) {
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
    (format!("ws://{addr}"), rx)
}

async fn next_conn(rx: &mut mpsc::UnboundedReceiver<Gw>) -> Gw {
    tokio::time::timeout(Duration::from_secs(20), rx.recv()).await.expect("no gateway connection").unwrap()
}

async fn send(ws: &mut Gw, v: Value) {
    ws.send(Message::Text(v.to_string().into())).await.unwrap();
}

/// The next payload with this op (others, like heartbeats, are skipped).
async fn recv_op(ws: &mut Gw, op: u64) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let frame = tokio::time::timeout_at(deadline, ws.next()).await.unwrap_or_else(|_| panic!("no op {op} from the client"));
        match frame {
            Some(Ok(Message::Text(t))) => {
                let v: Value = serde_json::from_str(t.as_str()).unwrap();
                if v["op"] == op {
                    return v;
                }
            }
            Some(Ok(_)) => {}
            other => panic!("client went away waiting for op {op}: {other:?}"),
        }
    }
}

/// HELLO, then the client's IDENTIFY (op 2) or RESUME (op 6).
async fn hello(ws: &mut Gw, interval_ms: u64, expect_op: u64) -> Value {
    send(ws, json!({ "op": 10, "d": { "heartbeat_interval": interval_ms } })).await;
    recv_op(ws, expect_op).await
}

async fn ready(ws: &mut Gw, resume_url: &str) {
    let d = json!({ "session_id": "sess-1", "resume_gateway_url": resume_url, "user": { "id": BOT_ID, "username": "punitest" } });
    send(ws, json!({ "op": 0, "s": 1, "t": "READY", "d": d })).await;
}

fn message(seq: u64, id: &str, channel: &str, author: &str, content: &str, guild: Option<&str>, mentions: &[&str]) -> Value {
    let mentions: Vec<Value> = mentions.iter().map(|m| json!({ "id": m })).collect();
    let mut d = json!({
        "id": id, "type": 0, "channel_id": channel, "content": content, "mentions": mentions,
        "author": { "id": author, "username": format!("user{author}") }, "attachments": [],
    });
    if let Some(g) = guild {
        d["guild_id"] = json!(g);
    }
    json!({ "op": 0, "s": seq, "t": "MESSAGE_CREATE", "d": d })
}

// ---------------------------------------------------------------------------
// App state

async fn start(http: &str, gw: &str, extra: Value) -> Arc<AppState> {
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
    let mut section = json!({ "enabled": true, "token": "tok", "apiBase": format!("{http}/api/v10"), "gatewayUrl": gw, "allowFrom": ["42"] });
    for (k, v) in extra.as_object().unwrap() {
        section[k] = v.clone();
    }
    cfg.channels.insert("discord".into(), section);
    let db = DbStore::open(&root.join("sessions.sqlite3")).unwrap();
    let state = AppState::new(cfg.clone(), db);
    register_driver(Arc::new(punibot_channels::discord::Factory));
    state.channels.sync_channel(&state, &cfg, "discord").await;
    state
}

async fn wait_state(state: &Arc<AppState>, want: ChannelState) -> Option<String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let s = state.channels.status("discord").await;
        if s.state == want {
            return s.error.or(s.detail);
        }
        assert!(tokio::time::Instant::now() < deadline, "channel never reached {want:?}: {s:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// ---------------------------------------------------------------------------
// Tests

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn allowed_dm_gets_a_reply() {
    let (http, log) = http_server().await;
    let (gw_url, mut conns) = gateway().await;
    let state = start(&http, &gw_url, json!({ "streaming": false })).await;
    let mut ws = next_conn(&mut conns).await;
    let identify = hello(&mut ws, 45_000, 2).await;
    assert_eq!(identify["d"]["token"], "tok");
    assert_eq!(identify["d"]["intents"], 37377);
    ready(&mut ws, &gw_url).await;
    assert_eq!(wait_state(&state, ChannelState::Running).await.as_deref(), Some("bot @punitest"));

    send(&mut ws, message(2, "500", "DM1", "42", "ping", None, &[])).await;
    let replies = wait_for("the reply", || Some(posts(&log, "DM1")).filter(|p| !p.is_empty())).await;
    assert_eq!(replies, vec!["pong".to_string()]);
    let calls = model_calls(&log);
    assert!(calls[0].to_string().contains("ping"));
    state.channels.stop_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_dm_sender_gets_a_pairing_code() {
    let (http, log) = http_server().await;
    let (gw_url, mut conns) = gateway().await;
    let state = start(&http, &gw_url, json!({})).await;
    let mut ws = next_conn(&mut conns).await;
    hello(&mut ws, 45_000, 2).await;
    ready(&mut ws, &gw_url).await;

    send(&mut ws, message(2, "501", "DM2", "7001", "hello?", None, &[])).await;
    let replies = wait_for("the pairing reply", || Some(posts(&log, "DM2")).filter(|p| !p.is_empty())).await;
    assert!(replies[0].contains("pairing code"), "{replies:?}");
    assert!(model_calls(&log).is_empty());
    state.channels.stop_all().await;
}

/// A server is no place to decide who gets in, also for somebody who may do so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pairing_works_in_private_only() {
    punibot_core::island::set_lang("en");
    let (http, log) = http_server().await;
    let (gw_url, mut conns) = gateway().await;
    let state = start(&http, &gw_url, json!({ "groupPolicy": "open" })).await;
    let mut ws = next_conn(&mut conns).await;
    hello(&mut ws, 45_000, 2).await;
    ready(&mut ws, &gw_url).await;

    send(&mut ws, message(2, "610", "G5", "42", "/pairing list", Some("guild"), &[])).await;
    let replies = wait_for("the answer in the server", || Some(posts(&log, "G5")).filter(|p| !p.is_empty())).await;
    assert!(replies[0].contains("PUNI app") && !replies[0].contains("Pending"), "{replies:?}");
    send(&mut ws, message(3, "611", "DM5", "42", "/pairing list", None, &[])).await;
    let replies = wait_for("the answer in private", || Some(posts(&log, "DM5")).filter(|p| !p.is_empty())).await;
    assert!(replies[0].contains("Pending"), "{replies:?}");
    assert!(model_calls(&log).is_empty());
    state.channels.stop_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guild_messages_need_a_mention() {
    let (http, log) = http_server().await;
    let (gw_url, mut conns) = gateway().await;
    let state = start(&http, &gw_url, json!({})).await;
    let mut ws = next_conn(&mut conns).await;
    hello(&mut ws, 45_000, 2).await;
    ready(&mut ws, &gw_url).await;

    // Not addressed to the bot: ignored. Unknown sender in a guild: ignored.
    send(&mut ws, message(2, "600", "G1", "42", "just chatting", Some("guild"), &[])).await;
    send(&mut ws, message(3, "601", "G1", "7002", "<@999> hi", Some("guild"), &[BOT_ID])).await;
    // Mentioned: answered (streamed, so the reply is posted then edited).
    send(&mut ws, message(4, "602", "G1", "42", "<@999> what's up", Some("guild"), &[BOT_ID])).await;
    let replies = wait_for("the reply", || Some(posts(&log, "G1")).filter(|p| !p.is_empty())).await;
    assert_eq!(replies, vec!["pong".to_string()]);
    let calls = model_calls(&log);
    assert_eq!(calls.len(), 1);
    let prompt = calls[0].to_string();
    assert!(prompt.contains("what's up") && !prompt.contains("<@999>") && !prompt.contains("just chatting"), "{prompt}");
    // The triggering message got the read receipt.
    wait_for("the reaction", || {
        log.lock().unwrap().iter().any(|r| r.method == "PUT" && r.path.starts_with("/api/v10/channels/G1/messages/602/reactions/")).then_some(())
    })
    .await;
    state.channels.stop_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resumes_after_the_server_closes_the_socket() {
    let (http, log) = http_server().await;
    let (gw_url, mut conns) = gateway().await;
    let state = start(&http, &gw_url, json!({ "streaming": false })).await;
    let mut ws = next_conn(&mut conns).await;
    hello(&mut ws, 45_000, 2).await;
    ready(&mut ws, &gw_url).await;
    wait_state(&state, ChannelState::Running).await;
    ws.close(Some(CloseFrame { code: CloseCode::from(4000), reason: "bye".into() })).await.unwrap();

    let mut ws = next_conn(&mut conns).await;
    let resume = hello(&mut ws, 45_000, 6).await;
    assert_eq!(resume["d"], json!({ "token": "tok", "session_id": "sess-1", "seq": 1 }));
    send(&mut ws, json!({ "op": 0, "s": 2, "t": "RESUMED", "d": null })).await;
    wait_state(&state, ChannelState::Running).await;
    send(&mut ws, message(3, "700", "DM3", "42", "still there?", None, &[])).await;
    let replies = wait_for("the reply after resuming", || Some(posts(&log, "DM3")).filter(|p| !p.is_empty())).await;
    assert_eq!(replies, vec!["pong".to_string()]);
    state.channels.stop_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_heartbeat_ack_reconnects_and_resumes() {
    let (http, _log) = http_server().await;
    let (gw_url, mut conns) = gateway().await;
    let state = start(&http, &gw_url, json!({})).await;
    let mut ws = next_conn(&mut conns).await;
    hello(&mut ws, 200, 2).await;
    ready(&mut ws, &gw_url).await;
    // A heartbeat carries the last sequence; we never ACK it.
    let beat = recv_op(&mut ws, 1).await;
    assert!(beat["d"] == 1 || beat["d"].is_null(), "{beat}");
    let mut ws2 = next_conn(&mut conns).await;
    let resume = hello(&mut ws2, 45_000, 6).await;
    assert_eq!(resume["d"]["session_id"], "sess-1");
    drop(ws);
    state.channels.stop_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_session_identifies_again() {
    let (http, _log) = http_server().await;
    let (gw_url, mut conns) = gateway().await;
    let state = start(&http, &gw_url, json!({})).await;
    let mut ws = next_conn(&mut conns).await;
    hello(&mut ws, 45_000, 2).await;
    ready(&mut ws, &gw_url).await;
    send(&mut ws, json!({ "op": 9, "d": false })).await;
    let mut ws = next_conn(&mut conns).await;
    let login = hello(&mut ws, 45_000, 2).await;
    assert_eq!(login["d"]["token"], "tok");
    state.channels.stop_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_token_and_intents_fail_the_channel() {
    for (code, needle) in [(4004u16, "token"), (4014, "Message Content Intent")] {
        let (http, _log) = http_server().await;
        let (gw_url, mut conns) = gateway().await;
        let state = start(&http, &gw_url, json!({})).await;
        let mut ws = next_conn(&mut conns).await;
        hello(&mut ws, 45_000, 2).await;
        ws.close(Some(CloseFrame { code: CloseCode::from(code), reason: "no".into() })).await.unwrap();
        let error = wait_state(&state, ChannelState::Failed).await.unwrap_or_default();
        assert!(error.contains(needle), "{code}: {error}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verify_reports_the_bot_name() {
    let (http, _log) = http_server().await;
    let (gw_url, _conns) = gateway().await;
    let state = start(&http, &gw_url, json!({ "enabled": false })).await;
    let cfg = state.config.read().await.clone();
    let section = cfg.channels["discord"].as_object().unwrap().clone();
    let ctx = punibot_core::channels::ChannelContext::new(state.clone(), "discord", section, &cfg);
    let factory = punibot_core::channels::driver("discord").unwrap();
    assert_eq!(factory.verify(&ctx).await.unwrap(), "bot @punitest");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attachments_are_uploaded_and_buttons_shown_as_text() {
    let (http, log) = http_server().await;
    let (gw_url, mut conns) = gateway().await;
    let state = start(&http, &gw_url, json!({})).await;
    let mut ws = next_conn(&mut conns).await;
    hello(&mut ws, 45_000, 2).await;
    ready(&mut ws, &gw_url).await;
    wait_state(&state, ChannelState::Running).await;
    let file = home().join(format!("{}.txt", uuid::Uuid::new_v4().simple()));
    std::fs::write(&file, "report body").unwrap();

    let sent = punibot_core::channels::send_outbound(&state, "discord", "C77", "Here it is", &[file], &[vec!["Yes".into(), "No".into()]]).await;
    assert!(sent.is_ok(), "{sent:?}");
    let reqs: Vec<Req> = log.lock().unwrap().iter().filter(|r| r.path == "/api/v10/channels/C77/messages").cloned().collect();
    assert_eq!(reqs.len(), 2);
    assert!(reqs[0].body.contains("payload_json") && reqs[0].body.contains("report body"), "{}", reqs[0].body);
    assert_eq!(reqs[1].json()["content"], "Here it is\n\n[Yes] [No]");
    state.channels.stop_all().await;
}

/// The last change of a streamed answer is the one that counts: refused for now
/// it is sent again, and an answer whose message is gone comes as a new one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_end_of_a_streamed_answer_arrives() {
    let (http, log) = http_server().await;
    let (gw_url, mut conns) = gateway().await;
    let state = start(&http, &gw_url, json!({})).await;
    let mut ws = next_conn(&mut conns).await;
    hello(&mut ws, 45_000, 2).await;
    ready(&mut ws, &gw_url).await;
    wait_state(&state, ChannelState::Running).await;
    let (discord, _) = state.channels.get("discord").await.unwrap();
    for channel in ["C429", "C404"] {
        let target = punibot_core::channels::Target { chat_id: channel.into(), ..Default::default() };
        discord.stream_update(&target, "s1", "Đang", false).await.unwrap();
        // Refused, and then not asked again before its time.
        let _ = discord.stream_update(&target, "s1", "Đang viết", false).await;
        let _ = discord.stream_update(&target, "s1", "Đang viết tiếp", false).await;
        discord.stream_update(&target, "s1", "Đang viết tiếp, và hết.", true).await.unwrap();
    }
    let sent = |channel: &str, method: &str| -> Vec<String> {
        let path = format!("/api/v10/channels/{channel}/messages");
        log.lock().unwrap().iter().filter(|r| r.method == method && r.path.starts_with(&path)).map(|r| if r.body.is_empty() { String::new() } else { r.json()["content"].as_str().unwrap_or("").to_string() }).collect()
    };
    assert_eq!((sent("C429", "POST"), sent("C429", "PATCH")), (vec!["Đang".to_string()], ["Đang viết", "Đang viết tiếp, và hết.", "Đang viết tiếp, và hết."].map(String::from).to_vec()));
    assert_eq!(sent("C404", "POST"), ["Đang", "Đang viết tiếp, và hết."]);
    assert_eq!(sent("C404", "DELETE").len(), 1);
    state.channels.stop_all().await;
}
