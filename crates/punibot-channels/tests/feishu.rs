//! The Feishu driver against a fake Feishu: an HTTP server playing the Open
//! API, the long-connection endpoint, the accounts (QR sign-in) service and
//! the OpenAI-compatible model (always answers "pong"), plus a WebSocket
//! server speaking protobuf frames.

use futures_util::{SinkExt, StreamExt};
use punibot_channels::feishu::frame::{Frame, METHOD_CONTROL, METHOD_DATA};
use punibot_core::channels::{register_driver, ChannelState, LoginStep};
use punibot_core::config::{Config, ProviderConfig};
use punibot_core::db::DbStore;
use punibot_core::state::AppState;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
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
        let dir = std::env::temp_dir().join(format!("punibot-feishu-test-{}", std::process::id()));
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

fn sse(text: &str) -> String {
    format!("data: {}\n\n", json!({ "choices": [{ "delta": { "content": text } }] }))
}

fn sse_end() -> String {
    format!("data: {}\n\ndata: [DONE]\n\n", json!({ "choices": [{ "delta": {}, "finish_reason": "stop" }] }))
}

fn route(req: &Req, ws_url: &str) -> Value {
    let p = req.path.split('?').next().unwrap_or("");
    match (req.method.as_str(), p) {
        ("POST", "/open-apis/auth/v3/tenant_access_token/internal") => {
            if req.json()["app_secret"] == "wrong" {
                json!({ "code": 10014, "msg": "app secret invalid" })
            } else {
                json!({ "code": 0, "msg": "ok", "tenant_access_token": "t-test", "expire": 7200 })
            }
        }
        ("GET", "/open-apis/bot/v3/info") => json!({ "code": 0, "msg": "ok", "bot": { "app_name": "punibot", "open_id": "ou_bot" } }),
        ("POST", "/callback/ws/endpoint") => {
            json!({ "code": 0, "data": { "URL": format!("{ws_url}?device_id=d1&service_id=33"), "ClientConfig": { "PingInterval": 120 } } })
        }
        ("POST", "/open-apis/cardkit/v1/cards") => json!({ "code": 0, "data": { "card_id": "card_1" } }),
        ("POST", "/oauth/v1/app/registration") => match req.body.split('&').find_map(|kv| kv.strip_prefix("action=")).unwrap_or("") {
            "init" => json!({ "supported_auth_methods": ["client_secret"] }),
            "begin" => json!({ "device_code": "dc1", "verification_uri_complete": "https://open.feishu.cn/page/launcher?user_code=AB", "interval": 1, "expires_in": 30 }),
            _ => json!({ "client_id": "cli_new", "client_secret": "s3cret", "user_info": { "tenant_brand": "lark" } }),
        },
        ("POST", p) if p.ends_with("/reactions") => json!({ "code": 0, "data": { "reaction_id": "r_1" } }),
        ("POST", p) if p.starts_with("/open-apis/im/v1/messages") => json!({ "code": 0, "data": { "message_id": "om_sent" } }),
        _ => json!({ "code": 0, "msg": "ok", "data": {} }),
    }
}

async fn http_server(ws_url: String, slow_model: bool) -> (String, Log) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let l = log.clone();
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            tokio::spawn(serve(sock, l.clone(), ws_url.clone(), slow_model));
        }
    });
    (base, log)
}

async fn serve(mut sock: TcpStream, log: Log, ws_url: String, slow_model: bool) {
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
    log.lock().unwrap().push(req.clone());
    if req.path.starts_with("/v1/chat/completions") {
        // The model: "pong", in two pieces 1.5 s apart when slow (so streaming shows a partial text).
        let (a, b) = if slow_model { (sse("po"), sse("ng") + &sse_end()) } else { (sse("pong"), sse_end()) };
        let head = format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", a.len() + b.len());
        let _ = sock.write_all((head + &a).as_bytes()).await;
        let _ = sock.flush().await;
        if slow_model {
            tokio::time::sleep(Duration::from_millis(1500)).await;
        }
        let _ = sock.write_all(b.as_bytes()).await;
        let _ = sock.shutdown().await;
        return;
    }
    let body = route(&req, &ws_url).to_string();
    let resp = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
    let _ = sock.write_all(resp.as_bytes()).await;
    let _ = sock.shutdown().await;
}

fn requests(log: &Log, method: &str, path_prefix: &str) -> Vec<Req> {
    log.lock().unwrap().iter().filter(|r| r.method == method && r.path.starts_with(path_prefix)).cloned().collect()
}

/// Bodies of messages created in a chat.
fn messages_to(log: &Log, receive_id: &str) -> Vec<Value> {
    requests(log, "POST", "/open-apis/im/v1/messages?").iter().map(Req::json).filter(|b| b["receive_id"] == receive_id).collect()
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
// Fake long connection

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
    (format!("ws://{addr}/ws"), rx)
}

async fn next_frame(ws: &mut Sock) -> Frame {
    loop {
        match tokio::time::timeout(Duration::from_secs(10), ws.next()).await.expect("no frame") {
            Some(Ok(Message::Binary(b))) => return Frame::decode(&b).expect("a valid frame"),
            Some(Ok(_)) => {}
            other => panic!("client went away: {other:?}"),
        }
    }
}

/// The next connection; the client pings at once with the service id from the URL.
async fn connect(rx: &mut mpsc::UnboundedReceiver<Sock>) -> Sock {
    let mut ws = tokio::time::timeout(Duration::from_secs(20), rx.recv()).await.expect("no long connection").unwrap();
    let ping = next_frame(&mut ws).await;
    assert_eq!((ping.method, ping.service, ping.header("type")), (METHOD_CONTROL, 33, Some("ping")));
    // Answer with a pong carrying a client config, as Feishu does.
    let mut pong = Frame { service: 33, method: METHOD_CONTROL, headers: vec![("type".into(), "pong".into())], ..Default::default() };
    pong.payload = Some(br#"{"PingInterval":120}"#.to_vec());
    ws.send(Message::Binary(pong.encode().into())).await.unwrap();
    ws
}

static IDS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Send an event (split over `parts` frames) and check the acknowledgement.
async fn event(ws: &mut Sock, payload: Value, parts: usize) {
    let id = format!("msg-{}", IDS.fetch_add(1, Ordering::SeqCst));
    let bytes = payload.to_string().into_bytes();
    let size = bytes.len().div_ceil(parts);
    for (seq, chunk) in bytes.chunks(size).enumerate() {
        let (sum, seq) = (parts.to_string(), seq.to_string());
        let headers = [("type", "event"), ("message_id", id.as_str()), ("sum", sum.as_str()), ("seq", seq.as_str()), ("trace_id", "t")];
        let f = Frame::data(33, &headers, chunk.to_vec());
        ws.send(Message::Binary(f.encode().into())).await.unwrap();
    }
    loop {
        let f = next_frame(ws).await;
        if f.method == METHOD_DATA {
            assert_eq!(f.header("message_id"), Some(id.as_str()));
            assert!(f.header("biz_rt").is_some());
            assert_eq!(f.payload.as_deref(), Some(&br#"{"code":200}"#[..]));
            return;
        }
    }
}

fn message_event(message_id: &str, sender: &str, chat_id: &str, chat_type: &str, text: &str, mentions: Value) -> Value {
    json!({
        "schema": "2.0",
        "header": { "event_id": format!("ev-{message_id}"), "event_type": "im.message.receive_v1", "app_id": "cli_test" },
        "event": {
            "sender": { "sender_id": { "open_id": sender }, "sender_type": "user" },
            "message": {
                "message_id": message_id, "chat_id": chat_id, "chat_type": chat_type, "message_type": "text",
                "content": json!({ "text": text }).to_string(), "mentions": mentions,
            }
        }
    })
}

fn dm(message_id: &str, sender: &str, text: &str) -> Value {
    message_event(message_id, sender, "oc_p2p_chat", "p2p", text, json!([]))
}

// ---------------------------------------------------------------------------
// App state

struct Fake {
    state: Arc<AppState>,
    log: Log,
    socks: mpsc::UnboundedReceiver<Sock>,
}

async fn start(extra: Value, slow_model: bool) -> Fake {
    let (ws_url, socks) = socket_server().await;
    let (http, log) = http_server(ws_url, slow_model).await;
    let root = home().join(uuid::Uuid::new_v4().simple().to_string());
    let ws = root.join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let mut cfg = Config::default();
    cfg.agents.defaults.workspace = ws.to_string_lossy().to_string();
    cfg.agents.defaults.model = "fake-model".into();
    cfg.agents.defaults.provider = "custom".into();
    cfg.providers.insert("custom".into(), ProviderConfig { api_base: Some(format!("{http}/v1")), api_key: Some("test".into()), ..Default::default() });
    let mut section = json!({
        "enabled": true, "appId": "cli_test", "appSecret": "secret", "apiBase": http, "accountsBase": http,
        "streaming": false, "allowFrom": ["ou_alice"], "doneEmoji": "DONE",
    });
    for (k, v) in extra.as_object().unwrap() {
        section[k] = v.clone();
    }
    cfg.channels.insert("feishu".into(), section);
    let db = DbStore::open(&root.join("sessions.sqlite3")).unwrap();
    let state = AppState::new(cfg.clone(), db);
    register_driver(Arc::new(punibot_channels::feishu::Factory));
    state.channels.sync_channel(&state, &cfg, "feishu").await;
    Fake { state, log, socks }
}

async fn wait_state(state: &Arc<AppState>, want: ChannelState) -> punibot_core::channels::ChannelStatus {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let s = state.channels.status("feishu").await;
        if s.state == want {
            return s;
        }
        assert!(tokio::time::Instant::now() < deadline, "channel never reached {want:?}: {s:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// ---------------------------------------------------------------------------
// Tests

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn allowed_dm_gets_a_reply_with_reactions() {
    let mut f = start(json!({}), false).await;
    let mut ws = connect(&mut f.socks).await;
    let status = wait_state(&f.state, ChannelState::Running).await;
    assert_eq!(status.detail.as_deref(), Some("Feishu bot punibot"));

    event(&mut ws, dm("om_dm1", "ou_alice", "ping"), 1).await;
    let msgs = wait_for("the reply", || Some(messages_to(&f.log, "ou_alice")).filter(|m| !m.is_empty())).await;
    assert_eq!(msgs[0]["msg_type"], "text");
    assert_eq!(msgs[0]["content"], json!({ "text": "pong" }).to_string());
    assert_eq!(requests(&f.log, "POST", "/open-apis/im/v1/messages?receive_id_type=open_id").len(), 1);
    // THUMBSUP while working, removed at the end, then DONE.
    let reactions = |log: &Log| requests(log, "POST", "/open-apis/im/v1/messages/om_dm1/reactions").iter().map(|r| r.json()["reaction_type"]["emoji_type"].clone()).collect::<Vec<_>>();
    wait_for("the done reaction", || reactions(&f.log).contains(&json!("DONE")).then_some(())).await;
    assert_eq!(reactions(&f.log)[0], "THUMBSUP");
    assert_eq!(requests(&f.log, "DELETE", "/open-apis/im/v1/messages/om_dm1/reactions/r_1").len(), 1);
    // A duplicate delivery of the same message is ignored.
    event(&mut ws, dm("om_dm1", "ou_alice", "ping"), 1).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(model_calls(&f.log).len(), 1);
    f.state.channels.stop_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_dm_sender_gets_a_pairing_code() {
    let mut f = start(json!({ "allowFrom": [] }), false).await;
    let mut ws = connect(&mut f.socks).await;
    wait_state(&f.state, ChannelState::Running).await;

    event(&mut ws, dm("om_dm2", "ou_stranger", "hello?"), 1).await;
    let msgs = wait_for("the pairing reply", || Some(messages_to(&f.log, "ou_stranger")).filter(|m| !m.is_empty())).await;
    assert_eq!(msgs[0]["msg_type"], "text", "pairing replies are plain text");
    let text: Value = serde_json::from_str(msgs[0]["content"].as_str().unwrap()).unwrap();
    assert!(text["text"].as_str().unwrap().contains("pairing code"), "{text}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(model_calls(&f.log).is_empty());
    assert!(requests(&f.log, "POST", "/open-apis/im/v1/messages/om_dm2/reactions").is_empty());
    f.state.channels.stop_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn group_messages_need_a_mention() {
    let mut f = start(json!({ "allowFrom": ["*"] }), false).await;
    let mut ws = connect(&mut f.socks).await;
    wait_state(&f.state, ChannelState::Running).await;

    event(&mut ws, message_event("om_g1", "ou_bob", "oc_group", "group", "just chatting", json!([])), 1).await;
    let mention = json!([{ "key": "@_user_1", "name": "punibot", "id": { "open_id": "ou_bot" } }]);
    // A payload split over two frames is put back together.
    event(&mut ws, message_event("om_g2", "ou_bob", "oc_group", "group", "@_user_1 hello there", mention), 2).await;

    let msgs = wait_for("the reply", || Some(messages_to(&f.log, "oc_group")).filter(|m| !m.is_empty())).await;
    assert_eq!(msgs[0]["content"], json!({ "text": "pong" }).to_string());
    assert_eq!(requests(&f.log, "POST", "/open-apis/im/v1/messages?receive_id_type=chat_id").len(), 1);
    let prompts = model_calls(&f.log);
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].contains("hello there") && !prompts[0].contains("@_user_1") && !prompts[0].contains("just chatting"), "{}", prompts[0]);
    f.state.channels.stop_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streamed_answer_fills_a_card() {
    let mut f = start(json!({ "streaming": true }), true).await;
    let mut ws = connect(&mut f.socks).await;
    wait_state(&f.state, ChannelState::Running).await;

    event(&mut ws, dm("om_dm3", "ou_alice", "ping"), 1).await;
    let close = |log: &Log| {
        requests(log, "PATCH", "/open-apis/cardkit/v1/cards/card_1/settings").iter().any(|r| r.json()["settings"].as_str().unwrap_or("").contains("\"streaming_mode\":false"))
    };
    wait_for("streaming to end", || close(&f.log).then_some(())).await;
    let created = requests(&f.log, "POST", "/open-apis/cardkit/v1/cards");
    assert_eq!(created.len(), 1);
    assert_eq!(created[0].json()["type"], "card_json");
    let msgs = messages_to(&f.log, "ou_alice");
    assert_eq!(msgs.len(), 1, "{msgs:?}");
    assert_eq!(msgs[0]["msg_type"], "interactive");
    assert!(msgs[0]["content"].as_str().unwrap().contains("card_1"));
    let updates: Vec<Value> = requests(&f.log, "PUT", "/open-apis/cardkit/v1/cards/card_1/elements/streaming_md/content").iter().map(Req::json).collect();
    assert_eq!(updates.first().unwrap()["content"], "po");
    assert_eq!(updates.last().unwrap()["content"], "pong");
    let seqs: Vec<i64> = updates.iter().map(|u| u["sequence"].as_i64().unwrap()).collect();
    assert!(seqs.windows(2).all(|w| w[0] < w[1]), "{seqs:?}");
    f.state.channels.stop_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verify_and_rejected_credentials() {
    let f = start(json!({ "enabled": false }), false).await;
    let cfg = f.state.config.read().await.clone();
    let mut section = cfg.channels["feishu"].as_object().unwrap().clone();
    let factory = punibot_core::channels::driver("feishu").unwrap();
    let ctx = punibot_core::channels::ChannelContext::new(f.state.clone(), "feishu", section.clone(), &cfg);
    assert_eq!(factory.verify(&ctx).await.unwrap(), "Feishu bot punibot");

    section.insert("appSecret".into(), json!("wrong"));
    let ctx = punibot_core::channels::ChannelContext::new(f.state.clone(), "feishu", section, &cfg);
    let err = factory.verify(&ctx).await.unwrap_err();
    assert!(err.contains("rejected") && err.contains("10014"), "{err}");

    // The running channel fails for good instead of retrying.
    let mut cfg2 = cfg.clone();
    cfg2.channels.get_mut("feishu").unwrap()["enabled"] = json!(true);
    cfg2.channels.get_mut("feishu").unwrap()["appSecret"] = json!("wrong");
    f.state.channels.sync_channel(&f.state, &cfg2, "feishu").await;
    let s = wait_state(&f.state, ChannelState::Failed).await;
    assert!(s.error.unwrap_or_default().contains("rejected the app credentials"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn qr_login_saves_the_new_app() {
    let f = start(json!({ "enabled": false }), false).await;
    let section = f.state.config.read().await.channels["feishu"].as_object().unwrap().clone();
    f.state.channels.start_login(&f.state, "feishu", section).unwrap();
    let done = wait_for("the sign-in", || match f.state.channels.login_step("feishu") {
        Some(LoginStep::Failed(e)) => panic!("sign-in failed: {e}"),
        Some(LoginStep::Done(msg)) => Some(msg),
        _ => None,
    })
    .await;
    assert!(done.contains("cli_new"), "{done}");
    let polls = requests(&f.log, "POST", "/oauth/v1/app/registration");
    assert!(polls.iter().any(|r| r.body.contains("action=poll") && r.body.contains("device_code=dc1")));
    let saved = wait_for("the saved config", || {
        let c = f.state.config.try_read().ok()?.channels["feishu"].clone();
        (c["appId"] == "cli_new").then_some(c)
    })
    .await;
    assert_eq!(saved["appSecret"], "s3cret");
    assert_eq!(saved["domain"], "lark");
    assert_eq!(saved["allowFrom"], json!([]), "a different app starts with no approved users");
    f.state.channels.login_cancel("feishu");
    f.state.channels.stop_all().await;
}
