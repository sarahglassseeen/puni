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

/// `sent`: how many messages have been sent by now.
fn route(req: &Req, ws_url: &str, sent: usize) -> Value {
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
        ("POST", "/open-apis/im/v1/files") if req.body.contains("refused.txt") => json!({ "code": 234001, "msg": "Invalid request param." }),
        // The members of a group, on two pages.
        ("GET", "/open-apis/im/v1/chats/oc_names/members") => match req.path.contains("page_token=p2") {
            false => json!({ "code": 0, "data": { "has_more": true, "page_token": "p2", "items": [{ "member_id": "ou_an", "name": "Nguyễn Văn An" }] } }),
            true => json!({ "code": 0, "data": { "has_more": false, "page_token": "", "items": [{ "member_id": "ou_binh", "name": "Trần Thị Bình" }] } }),
        },
        ("GET", "/open-apis/im/v1/messages/om_w4") => json!({ "code": 0, "data": { "items": [{ "msg_type": "text", "body": { "content": json!({ "text": "the last one" }).to_string() } }] } }),
        ("POST", p) if p.ends_with("/reactions") => json!({ "code": 0, "data": { "reaction_id": "r_1" } }),
        ("POST", p) if p.starts_with("/open-apis/im/v1/messages") => json!({ "code": 0, "data": { "message_id": format!("om_sent{sent}") } }),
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
    // There is no room just now for what ends so: it is taken when it comes again.
    let busy = req.body.contains("THE END") && !log.lock().unwrap().iter().any(|r| r.body == req.body);
    let sent = {
        let mut log = log.lock().unwrap();
        log.push(req.clone());
        log.iter().filter(|r| r.method == "POST" && r.path.starts_with("/open-apis/im/v1/messages")).count()
    };
    if req.path.contains("/resources/slow") {
        // A file that takes its time.
        tokio::time::sleep(Duration::from_millis(1000)).await;
        let _ = sock.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: 10\r\nconnection: close\r\n\r\nthe report").await;
        let _ = sock.shutdown().await;
        return;
    }
    if req.path.starts_with("/v1/chat/completions") {
        // The model: "pong", in two pieces 1.5 s apart when slow (so streaming shows a partial text).
        let (a, b) = if slow_model { (sse("po"), sse("ng") + &sse_end()) } else { (sse("pong"), sse_end()) };
        let head = format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", a.len() + b.len());
        let _ = sock.write_all((head + &a).as_bytes()).await;
        let _ = sock.flush().await;
        if req.body.contains("take your time") {
            tokio::time::sleep(Duration::from_secs(60)).await;
        } else if slow_model {
            tokio::time::sleep(Duration::from_millis(1500)).await;
        }
        let _ = sock.write_all(b.as_bytes()).await;
        let _ = sock.shutdown().await;
        return;
    }
    let body = if busy { json!({ "code": 99991400, "msg": "request trigger frequency limit" }) } else { route(&req, &ws_url, sent) }.to_string();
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

/// Feishu's events have only ids: the names come from the group's members.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_model_reads_names_in_a_group() {
    let mut f = start(json!({ "allowFrom": ["*"], "groupPolicy": "open", "topicIsolation": false }), false).await;
    let mut ws = connect(&mut f.socks).await;
    wait_state(&f.state, ChannelState::Running).await;
    for (i, (who, name)) in [("ou_an", "Nguyễn Văn An"), ("ou_binh", "Trần Thị Bình"), ("ou_new", "ou_new")].into_iter().enumerate() {
        event(&mut ws, message_event(&format!("om_n{i}"), who, "oc_names", "group", "hello", json!([])), 1).await;
        wait_for("the reply", || (messages_to(&f.log, "oc_names").len() > i).then_some(())).await;
        let last = model_calls(&f.log).last().cloned().unwrap();
        assert!(last.contains(&format!("[from {name}] hello")), "{last}");
    }
    assert_eq!(requests(&f.log, "GET", "/open-apis/im/v1/chats/oc_names/members").len(), 2, "not asked for every message");
    f.state.channels.stop_all().await;
}

async fn at_work(state: &Arc<AppState>, id: &str) -> bool {
    punibot_core::sessions::is_running(state, &format!("feishu:oc_names:{id}")).await
}

async fn has_ended(state: &Arc<AppState>, id: &str) {
    for _ in 0..500 {
        if !at_work(state, id).await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{id} goes on");
}

/// Every message at the top of a group begins a topic of its own. A command there is
/// about the work that runs beside it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_beside_the_topics_of_a_group() {
    use punibot_core::goals;
    punibot_core::island::set_lang("en");
    let mut f = start(json!({ "allowFrom": ["*"], "groupPolicy": "open", "streaming": true }), false).await;
    let mut ws = connect(&mut f.socks).await;
    wait_state(&f.state, ChannelState::Running).await;
    let state = f.state.clone();
    let says = |id: &str, who: &str, text: &str| message_event(id, who, "oc_names", "group", text, json!([]));
    let heard = |part: &'static str, times: usize| {
        let log = f.log.clone();
        let has = move |m: &Value| m["content"].as_str().is_some_and(|c| c.contains(part));
        wait_for(part, move || Some(messages_to(&log, "oc_names").into_iter().filter(&has).collect::<Vec<_>>()).filter(|m| m.len() >= times))
    };
    let asked = |order: &'static str| {
        let log = f.log.clone();
        wait_for(order, move || model_calls(&log).iter().any(|p| p.contains(order)).then_some(()))
    };
    let kept = |id: &str| state.db.lock().unwrap().count_messages(&format!("feishu:oc_names:{id}")).unwrap();

    event(&mut ws, says("om_w1", "ou_an", "tidy the report folder, take your time"), 1).await;
    event(&mut ws, says("om_w2", "ou_binh", "write the letter, take your time"), 1).await;
    asked("tidy the report folder").await;
    asked("write the letter").await;
    // Somebody else begins anew: that is no business of these two. What he wants to
    // stop he has to say.
    event(&mut ws, says("om_c1", "ou_new", "/new"), 1).await;
    heard("New conversation started.", 1).await;
    event(&mut ws, says("om_c2", "ou_new", "/stop"), 1).await;
    let list = heard("PUNI is working on 2 things here", 1).await[0]["content"].to_string();
    for part in ["Nguyễn Văn An: tidy the report folder", "Trần Thị Bình: write the letter", "@punibot /stop"] {
        assert!(list.contains(part), "{part}: {list}");
    }
    assert!(at_work(&state, "om_w1").await && at_work(&state, "om_w2").await);
    // Whoever answers that list with the same word means no work of its own.
    let answering = |mut event: Value, to: &str| {
        for id in ["root_id", "parent_id"] {
            event["event"]["message"][id] = json!(to);
        }
        event
    };
    let sent = |part: &str| -> Vec<String> {
        let sent = requests(&f.log, "POST", "/open-apis/im/v1/messages");
        sent.iter().enumerate().filter(|(_, r)| r.body.contains(part)).map(|(i, _)| format!("om_sent{}", i + 1)).collect()
    };
    event(&mut ws, answering(says("om_c9", "ou_new", "/stop"), &sent("PUNI is working on 2 things")[0]), 1).await;
    heard("PUNI is working on 2 things here", 2).await;

    // An stops his own, and what is said there later still finds its place.
    event(&mut ws, says("om_c3", "ou_an", "/stop"), 1).await;
    heard("Stopped.", 1).await;
    has_ended(&state, "om_w1").await;
    assert!(at_work(&state, "om_w2").await);
    let target = punibot_core::channels::stored_target(&state, "feishu:oc_names:om_w1").unwrap();
    assert_eq!(target.meta_str("message_id"), Some("om_w1"));
    // Only one is left: no doubt what is meant.
    event(&mut ws, says("om_c4", "ou_new", "/stop"), 1).await;
    heard("Stopped.", 2).await;
    has_ended(&state, "om_w2").await;

    // Whose work it is may begin anew instead. His other topic stays.
    event(&mut ws, says("om_w3", "ou_an", "one more, take your time"), 1).await;
    asked("one more").await;
    event(&mut ws, says("om_c5", "ou_an", "/new"), 1).await;
    heard("New conversation started.", 2).await;
    has_ended(&state, "om_w3").await;
    assert!(kept("om_w3") == 0 && kept("om_w1") > 0);

    // As an answer to the message that asked for the work, whoever writes it.
    event(&mut ws, says("om_w4", "ou_an", "the last one, take your time"), 1).await;
    asked("the last one").await;
    event(&mut ws, answering(says("om_c6", "ou_binh", "/stop"), "om_w4"), 1).await;
    heard("Stopped.", 3).await;
    has_ended(&state, "om_w4").await;

    // As an answer to what PUNI has said: that stands loose in the group and began no
    // talk, but it says which work is meant. (The answers it is writing: cards.)
    let cards = || sent("card_1");
    let before = cards().len();
    event(&mut ws, says("om_w6", "ou_an", "the report again, take your time"), 1).await;
    wait_for("An's card", || cards().get(before).cloned()).await;
    event(&mut ws, says("om_w8", "ou_binh", "the photos, take your time"), 1).await;
    let photos = wait_for("the card of Bình", || cards().get(before + 1).cloned()).await;
    event(&mut ws, answering(says("om_d1", "ou_an", "/stop"), &photos), 1).await;
    heard("Stopped.", 4).await;
    has_ended(&state, "om_w8").await;
    assert!(at_work(&state, "om_w6").await);
    // (In a talk that is there it is about that one.)
    event(&mut ws, answering(says("om_d2", "ou_an", "/stop"), "om_w1"), 1).await;
    heard("Nothing is running.", 1).await;
    // What people say to each other tells nothing. `/new` empties no other work then,
    // and `/stop` counts as said at the top, also where a command was answered before.
    event(&mut ws, answering(says("om_d7", "ou_an", "/new"), "om_people"), 1).await;
    heard("New conversation started.", 3).await;
    assert!(state.db.lock().unwrap().session_exists("feishu:oc_names:om_people") && kept("om_people") == 0);
    assert!(at_work(&state, "om_w6").await && kept("om_w6") > 0);
    event(&mut ws, answering(says("om_d3", "ou_an", "/stop"), "om_people"), 1).await;
    heard("Stopped.", 5).await;
    has_ended(&state, "om_w6").await;
    // `/new` as an answer to PUNI's last words about the photos: that talk begins anew.
    event(&mut ws, answering(says("om_d8", "ou_binh", "/new"), &photos), 1).await;
    heard("New conversation started.", 4).await;
    assert!(kept("om_w8") == 0 && kept("om_w6") > 0);

    // Nothing runs. A goal is found where it was set, and an order begins its own topic.
    event(&mut ws, says("om_c7", "ou_an", "/stop"), 1).await;
    heard("Nothing is running.", 2).await;
    let goal = goals::Goal { objective: "tidy the folder".into(), status: "blocked".into(), ..Default::default() };
    goals::write_goal(&state, "feishu:oc_names:om_w1", Some(&goal));
    event(&mut ws, says("om_c8", "ou_an", "/cancel_goal"), 1).await;
    heard("Goal cancelled.", 1).await;
    assert!(goals::read_goal(&state, "feishu:oc_names:om_w1").is_none());
    // One that was reached is not what somebody cancels while another is worked on.
    goals::write_goal(&state, "feishu:oc_names:om_w1", Some(&goals::Goal { status: "complete".into(), ..goal.clone() }));
    event(&mut ws, says("om_w7", "ou_binh", "the accounts, take your time"), 1).await;
    asked("the accounts").await;
    goals::write_goal(&state, "feishu:oc_names:om_w7", Some(&goals::Goal { status: "active".into(), ..goal }));
    event(&mut ws, says("om_d4", "ou_an", "/cancel_goal"), 1).await;
    heard("Goal cancelled.", 2).await;
    has_ended(&state, "om_w7").await;
    assert!(goals::read_goal(&state, "feishu:oc_names:om_w7").is_none());
    // It can still be looked at, and there is none left to cancel.
    event(&mut ws, says("om_d5", "ou_an", "/goal"), 1).await;
    heard("Goal (complete): tidy the folder", 1).await;
    event(&mut ws, says("om_d6", "ou_an", "/cancel_goal"), 1).await;
    heard("There is no goal.", 1).await;
    event(&mut ws, says("om_w5", "ou_an", "hello"), 1).await;
    let prompt = wait_for("the order", || model_calls(&f.log).into_iter().find(|p| p.contains("[from Nguyễn Văn An] hello"))).await;
    assert!(!prompt.contains("take your time"), "{prompt}");
    state.channels.stop_all().await;
}

/// A question that comes right behind a file is about that file. `/stop` waits for
/// none: where nothing runs, neither the file nor the order behind it goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_question_does_not_overtake_its_file() {
    punibot_core::island::set_lang("en");
    let mut f = start(json!({ "allowFrom": ["ou_an", "ou_binh"], "groupPolicy": "open", "topicIsolation": false }), false).await;
    let mut ws = connect(&mut f.socks).await;
    wait_state(&f.state, ChannelState::Running).await;
    let says = |id: &str, who: &str, text: &str| if who == "ou_binh" { message_event(id, who, "oc_binh", "p2p", text, json!([])) } else { message_event(id, who, "oc_slow", "group", text, json!([])) };
    let file = |id: &str, who: &str| {
        let mut e = says(id, who, "");
        e["event"]["message"]["message_type"] = json!("file");
        e["event"]["message"]["content"] = json!(json!({ "file_key": "slow", "file_name": "report.txt" }).to_string());
        e
    };
    event(&mut ws, file("om_f1", "ou_an"), 1).await;
    event(&mut ws, says("om_f2", "ou_an", "sum it up"), 1).await;
    // Of somebody who has no say here nothing is called off.
    event(&mut ws, says("om_f3", "ou_no", "/stop"), 1).await;
    event(&mut ws, file("om_f4", "ou_binh"), 1).await;
    event(&mut ws, says("om_f5", "ou_binh", "tidy up by it"), 1).await;
    event(&mut ws, says("om_f6", "ou_binh", "/stop"), 1).await;
    event(&mut ws, says("om_f7", "ou_binh", "how are you?"), 1).await;

    let asked = wait_for("the question", || model_calls(&f.log).into_iter().find(|c| c.contains("sum it up"))).await;
    assert!(asked.find("report.txt").is_some_and(|file| file < asked.find("sum it up").unwrap()), "{asked}");
    // (Answered before the file was there.)
    let said = wait_for("the answer to /stop", || messages_to(&f.log, "ou_binh").first().cloned()).await;
    assert!(said["content"].as_str().unwrap().contains("Stopped. Messages sent earlier"), "{said}");
    wait_for("the next question", || model_calls(&f.log).iter().any(|c| c.contains("how are you?")).then_some(())).await;
    assert!(model_calls(&f.log).iter().all(|c| !c.contains("tidy up by it") && !(c.contains("how are you?") && c.contains("report.txt"))));
    f.state.channels.stop_all().await;
}

/// What a job says the next morning stays in the thread it was asked for in: an
/// answer to it goes on with that talk. Whoever answers a new message in the group
/// begins another one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_a_job_says_stays_in_its_thread() {
    use punibot_core::agent::{deliver_background, InputOrigin, TurnInput};
    let mut f = start(json!({ "allowFrom": ["*"], "groupPolicy": "open", "replyToMessage": true }), false).await;
    let mut ws = connect(&mut f.socks).await;
    wait_state(&f.state, ChannelState::Running).await;
    event(&mut ws, message_event("om_j1", "ou_an", "oc_job", "group", "nhắc cả nhóm họp lúc 9h mai", json!([])), 1).await;
    let replies = |n: usize| {
        let log = f.log.clone();
        wait_for("a reply", move || (requests(&log, "POST", "/open-apis/im/v1/messages/om_j1/reply").len() >= n).then_some(()))
    };
    replies(1).await;
    let key = "feishu:oc_job:om_j1";
    for _ in 0..200 {
        if !punibot_core::sessions::is_running(&f.state, key).await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let job = TurnInput::background(InputOrigin::Cron, "Nhắc họp".into(), "Remind them of the meeting.".into());
    assert_eq!(deliver_background(&f.state, key, job).await.unwrap().outcome, "completed");
    replies(2).await;
    assert!(messages_to(&f.log, "oc_job").is_empty());
    let (feishu, _) = f.state.channels.get("feishu").await.unwrap();
    assert_eq!((feishu.chat_of("oc_job", false).await, feishu.chat_of("ou_an", false).await.as_deref()), (None, Some("ou_an")));
    f.state.channels.stop_all().await;
}

/// The words are there, two files are not: whoever sent them hears which and why.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_that_cannot_go_is_told() {
    let mut f = start(json!({}), false).await;
    let _ws = connect(&mut f.socks).await;
    wait_state(&f.state, ChannelState::Running).await;
    let dir = home().join(uuid::Uuid::new_v4().simple().to_string());
    std::fs::create_dir_all(&dir).unwrap();
    let [refused, video, photo, empty, small] = ["refused.txt", "video.mp4", "photo.jpg", "empty.txt", "small.txt"].map(|n| dir.join(n));
    for (file, size) in [(&refused, 1), (&video, 31 << 20), (&photo, 11 << 20), (&empty, 0), (&small, 1)] {
        std::fs::File::create(file).unwrap().set_len(size).unwrap();
    }
    let send = async |chat: &str, text: &str, files: &[PathBuf]| punibot_core::channels::send_outbound(&f.state, "feishu", chat, text, files, &[]).await.unwrap_err();
    let e = send("oc_files", "Here it is", &[refused.clone(), video, photo, empty, small]).await;
    for told in ["The message went out, but without refused.txt (Feishu file upload: code 234001", "video.mp4 (larger than 30 MB, the most Feishu takes)", "photo.jpg (larger than 10 MB, the most Feishu (for a picture) takes)", "empty.txt (it is empty"] {
        assert!(e.contains(told), "{told}: {e}");
    }
    assert!(!e.contains("small.txt"), "{e}");
    let kinds: Vec<Value> = messages_to(&f.log, "oc_files").into_iter().map(|m| m["msg_type"].clone()).collect();
    assert_eq!(kinds, ["file", "text"]);
    let e = send("oc_files2", "", &[refused]).await;
    assert!(e.starts_with("Nothing was sent: refused.txt (") && messages_to(&f.log, "oc_files2").is_empty(), "{e}");
    f.state.channels.stop_all().await;
}

/// The second of two cards that has to wait is sent again by itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_has_arrived_is_not_sent_again() {
    let mut f = start(json!({}), false).await;
    let _ws = connect(&mut f.socks).await;
    wait_state(&f.state, ChannelState::Running).await;
    let text = format!("{}THE END", "word ".repeat(1300));
    punibot_core::channels::send_outbound(&f.state, "feishu", "oc_long", &text, &[], &[]).await.unwrap();
    let sent = messages_to(&f.log, "oc_long");
    assert_eq!(sent.len(), 3);
    assert!(sent[1] == sent[2] && !sent[0].to_string().contains("THE END"));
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
