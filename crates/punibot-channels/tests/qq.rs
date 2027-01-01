//! QQ bot driver against a fake OpenAPI + gateway and a fake OpenAI server
//! (same HTTP listener).

use futures_util::{SinkExt, StreamExt};
use punibot_core::channels::{self, Channel, ChannelContext, ChannelFactory, ChannelState, OutKind, Outbound, Target};
use punibot_core::config::{Config, ProviderConfig};
use punibot_core::db::DbStore;
use punibot_core::state::AppState;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use tokio_tungstenite::tungstenite::Message;

type Log = Arc<Mutex<Vec<Value>>>;
type Handler = Arc<dyn Fn(&str, &str, &Value) -> (u16, Value) + Send + Sync>;

/// A fake HTTP server: everything goes to `handler(method, path, body)`.
/// `/v1/chat/completions` streams the pieces it returns (an array), or "done"
/// when it knows nothing of a model. Requests are logged.
async fn fake_http(log: Log, handler: Handler) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let (log, handler) = (log.clone(), handler.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 8192];
                let (head, start, len) = loop {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..pos]).to_string();
                        let len = head.to_lowercase().lines().find_map(|l| l.strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0))).unwrap_or(0);
                        break (head, pos + 4, len);
                    }
                };
                while buf.len() < start + len {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                let mut first = head.lines().next().unwrap_or("").split_whitespace();
                let (method, path) = (first.next().unwrap_or("").to_string(), first.next().unwrap_or("").to_string());
                let body: Value = serde_json::from_slice(&buf[start..(start + len).min(buf.len())]).unwrap_or(Value::Null);
                log.lock().unwrap().push(json!({ "method": method, "path": path, "body": body }));
                let (status, v) = handler(&method, &path, &body);
                let (ctype, status, text) = if path.ends_with("/chat/completions") {
                    let chunks = v.as_array().cloned().unwrap_or_else(|| says("done"));
                    let mut s = String::new();
                    for c in chunks {
                        s.push_str(&format!("data: {c}\n\n"));
                    }
                    s.push_str("data: [DONE]\n\n");
                    ("text/event-stream", 200, s)
                } else {
                    ("application/json", status, v.to_string())
                };
                let resp = format!("HTTP/1.1 {status} X\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}", text.len());
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    format!("http://{addr}")
}

/// What the model streams to say this.
fn says(text: &str) -> Vec<Value> {
    vec![json!({"choices": [{"delta": {"content": text}}]}), json!({"choices": [{"delta": {}, "finish_reason": "stop"}]})]
}

/// What the model streams to look into this folder.
fn looks_into(id: &str, folder: &str) -> Vec<Value> {
    let call = json!({ "index": 0, "id": id, "function": { "name": "list_dir", "arguments": json!({ "path": folder }).to_string() } });
    vec![json!({"choices": [{"delta": {"tool_calls": [call]}}]}), json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]})]
}

/// How QQ takes messages (its documentation): four replies to a private one,
/// `group` to one in a group (five, or 50), any number in guilds, then error
/// 40034128, and none twice under one `msg_seq`. Messages of the bot's own it
/// takes unless `own` names the HTTP status and the code they are refused with.
struct FakeQq {
    group: usize,
    own: Option<(u16, i64)>,
    replies: Mutex<HashMap<String, usize>>,
    numbers: Mutex<Vec<(String, u64)>>,
    /// So many of the next replies fail after they have been counted.
    broken: AtomicUsize,
    /// The same for replies with the end of a text (`THE END`).
    broken_end: AtomicUsize,
    /// So many of the next replies have a number that was used before.
    used: AtomicUsize,
    refused: AtomicUsize,
}

impl FakeQq {
    fn new(group: usize, own: Option<(u16, i64)>) -> Arc<Self> {
        Arc::new(Self { group, own, replies: Mutex::default(), numbers: Mutex::default(), broken: AtomicUsize::new(0), broken_end: AtomicUsize::new(0), used: AtomicUsize::new(0), refused: AtomicUsize::new(0) })
    }

    fn message(&self, path: &str, body: &Value) -> (u16, Value) {
        let refuse = |status: u16, code: i64| {
            self.refused.fetch_add(1, Ordering::SeqCst);
            (status, json!({ "err_code": code, "message": "refused", "trace_id": "t" }))
        };
        if body["msg_type"] == 0 && body["content"] == "" {
            return refuse(400, 50006);
        }
        let sent = (200, json!({ "id": "sent", "timestamp": "2026-01-01T00:00:00+08:00" }));
        let Some(id) = body["msg_id"].as_str() else {
            return self.own.map_or(sent, |(status, code)| refuse(status, code));
        };
        let most = match path {
            p if p.starts_with("/v2/users/") => 4,
            p if p.starts_with("/v2/groups/") => self.group,
            _ => usize::MAX,
        };
        let mut replies = self.replies.lock().unwrap();
        let used = replies.entry(id.to_string()).or_default();
        if *used >= most {
            return refuse(400, 40034128);
        }
        if let Some(number) = body["msg_seq"].as_u64().map(|n| (id.to_string(), n)) {
            let mut numbers = self.numbers.lock().unwrap();
            let known = numbers.contains(&number);
            if !known {
                numbers.push(number);
            }
            if known || self.used.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1)).is_ok() {
                return refuse(400, 40054005);
            }
        }
        *used += 1;
        let ends = body["content"].as_str().is_some_and(|t| t.ends_with("THE END"));
        if ends && self.broken_end.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1)).is_ok() {
            return (500, json!({ "err_code": 50055002, "message": "try again later" }));
        }
        if self.broken.load(Ordering::SeqCst) > 0 {
            self.broken.fetch_sub(1, Ordering::SeqCst);
            return (500, json!({ "err_code": 50055002, "message": "try again later" }));
        }
        sent
    }

    fn handler(self: &Arc<Self>) -> Handler {
        let qq = self.clone();
        Arc::new(move |method, path, body| match (method, path) {
            ("POST", "/app/getAppAccessToken") => (200, json!({ "access_token": "tok", "expires_in": "7200" })),
            ("POST", p) if p.ends_with("/files") => (200, json!({ "file_info": "INFO", "ttl": 60 })),
            ("POST", p) if p.ends_with("/messages") => qq.message(p, body),
            _ => (404, json!({ "code": 404, "message": "not found" })),
        })
    }

    fn refused(&self) -> usize {
        self.refused.load(Ordering::SeqCst)
    }
}

/// The driver by itself, without a gateway or a model, at this QQ.
async fn driver_at(qq: &Arc<FakeQq>) -> (Arc<dyn Channel>, Log, Config, PathBuf) {
    let root = std::env::temp_dir().join(format!("punibot-qq-driver-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&root).unwrap();
    let log: Log = Arc::default();
    let http = fake_http(log.clone(), qq.handler()).await;
    let cfg = Config::default();
    let section = json!({ "appId": "1020", "secret": "secret", "tokenUrl": format!("{http}/app/getAppAccessToken"), "apiBase": http });
    let state = AppState::new(cfg.clone(), DbStore::open(&root.join("s.sqlite3")).unwrap());
    let ctx = ChannelContext::new(state, "qq", section.as_object().unwrap().clone(), &cfg);
    (punibot_channels::qq::Factory.create(ctx).unwrap(), log, cfg, root)
}

/// The place of a reply to this message, as the driver remembers it.
fn reply_to(chat: &str, kind: &str, msg_id: &str) -> Target {
    Target { chat_id: chat.into(), meta: json!({ "type": kind, "msg_id": msg_id }) }
}

/// What was posted: the text, and the message it answers ("": none).
fn texts(log: &Log) -> Vec<(String, String)> {
    let s = |v: &Value| v.as_str().unwrap_or("").to_string();
    posted(&log.lock().unwrap()).iter().map(|(_, b)| (s(&b["content"]), s(&b["msg_id"]))).collect()
}

/// The messages that were answered, in the order of the posts.
fn answered(log: &Log) -> Vec<String> {
    texts(log).into_iter().map(|(_, id)| id).collect()
}

fn words(text: &str) -> Vec<String> {
    text.split_whitespace().map(str::to_string).collect()
}

/// A fake QQ gateway: HELLO, then READY after IDENTIFY; heartbeats are
/// ACKed; `events` (`t`, `d`) are pushed with increasing `s`. Everything the
/// client sends goes to `frames`.
async fn fake_gateway(frames: Log, events: broadcast::Sender<Value>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seq = Arc::new(AtomicU64::new(1));
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            let (frames, seq) = (frames.clone(), seq.clone());
            let mut rx = events.subscribe();
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(sock).await else { return };
                let _ = ws.send(Message::text(json!({ "op": 10, "d": { "heartbeat_interval": 45000 } }).to_string())).await;
                loop {
                    tokio::select! {
                        m = ws.next() => {
                            let Some(Ok(Message::Text(t))) = m else { return };
                            let f: Value = serde_json::from_str(&t).unwrap_or(Value::Null);
                            frames.lock().unwrap().push(f.clone());
                            let answer = match f["op"].as_u64() {
                                Some(2) => json!({ "op": 0, "s": seq.fetch_add(1, Ordering::SeqCst), "t": "READY",
                                                   "d": { "version": 1, "session_id": "sess1", "user": { "id": "b1", "username": "puni", "bot": true }, "shard": [0, 1] } }),
                                Some(1) => json!({ "op": 11 }),
                                _ => continue,
                            };
                            let _ = ws.send(Message::text(answer.to_string())).await;
                        }
                        ev = rx.recv() => {
                            let Ok(ev) = ev else { return };
                            let p = json!({ "op": 0, "s": seq.fetch_add(1, Ordering::SeqCst), "t": ev["t"], "d": ev["d"] });
                            let _ = ws.send(Message::text(p.to_string())).await;
                        }
                    }
                }
            });
        }
    });
    format!("ws://{addr}/websocket")
}

async fn wait_for(log: &Log, what: &str, pred: impl Fn(&[Value]) -> bool) -> Vec<Value> {
    for _ in 0..400 {
        let l = log.lock().unwrap().clone();
        if pred(&l) {
            return l;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting for {what}; log: {:#?}", log.lock().unwrap());
}

/// Messages posted: (path, body).
fn posted(log: &[Value]) -> Vec<(String, Value)> {
    log.iter()
        .filter(|r| r["method"] == "POST" && r["path"].as_str().unwrap_or("").ends_with("/messages"))
        .map(|r| (r["path"].as_str().unwrap_or("").to_string(), r["body"].clone()))
        .collect()
}

fn event(t: &str, d: Value) -> Value {
    json!({ "t": t, "d": d })
}

fn chat_calls(log: &Log) -> usize {
    log.lock().unwrap().iter().filter(|r| r["path"] == "/v1/chat/completions").count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn qq_end_to_end() {
    punibot_core::island::set_lang("en");
    let root = std::env::temp_dir().join(format!("punibot-qq-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(root.join("workspace")).unwrap();
    std::env::set_var("PUNIBOT_HOME", root.join("home"));
    let log: Log = Arc::default();
    let frames: Log = Arc::default();
    let (events, _) = broadcast::channel(16);
    let gateway = fake_gateway(frames.clone(), events.clone()).await;
    let handler: Handler = Arc::new(move |method, path, body| match (method, path) {
        ("POST", "/app/getAppAccessToken") if body["clientSecret"] == "secret" => (200, json!({ "access_token": "tok", "expires_in": "7200" })),
        ("POST", "/app/getAppAccessToken") => (200, json!({ "code": 100016, "message": "invalid appid or secret" })),
        ("GET", "/users/@me") => (200, json!({ "id": "b1", "username": "puni" })),
        ("GET", "/gateway/bot") => (200, json!({ "url": gateway, "shards": 1 })),
        ("POST", p) if p.ends_with("/messages") => {
            // (QQ takes its time over this one, and what comes behind it has to wait.)
            if body["msg_id"] == "m5" && body["content"] == "⏳ Processing..." {
                tokio::task::block_in_place(|| std::thread::sleep(Duration::from_millis(800)));
            }
            (200, json!({ "id": "sent", "timestamp": "2026-01-01T00:00:00+08:00" }))
        }
        _ => (404, json!({ "code": 404, "message": "not found" })),
    });
    let http = fake_http(log.clone(), handler).await;

    let mut cfg = Config::default();
    cfg.agents.defaults.workspace = root.join("workspace").to_string_lossy().to_string();
    cfg.agents.defaults.model = "fake-model".into();
    cfg.agents.defaults.provider = "custom".into();
    cfg.providers.insert("custom".into(), ProviderConfig { api_base: Some(format!("{http}/v1")), api_key: Some("k".into()), ..Default::default() });
    let section = json!({
        "enabled": true, "appId": "1020", "secret": "secret", "allowFrom": ["U1", "M1"],
        "tokenUrl": format!("{http}/app/getAppAccessToken"), "apiBase": http,
    });
    cfg.channels.insert("qq".into(), section.clone());
    let state = AppState::new(cfg.clone(), DbStore::open(&root.join("s.sqlite3")).unwrap());
    channels::register_driver(Arc::new(punibot_channels::qq::Factory));

    // Settings → Check.
    let ctx = ChannelContext::new(state.clone(), "qq", section.as_object().unwrap().clone(), &cfg);
    assert_eq!(punibot_channels::qq::Factory.verify(&ctx).await.unwrap(), "bot puni");
    let mut bad = section.as_object().unwrap().clone();
    bad.insert("secret".into(), json!("wrong"));
    let err = punibot_channels::qq::Factory.verify(&ChannelContext::new(state.clone(), "qq", bad, &cfg)).await.unwrap_err();
    assert!(err.contains("rejected") && err.contains("100016"), "{err}");

    state.channels.sync_channel(&state, &cfg, "qq").await;
    for _ in 0..200 {
        if state.channels.status("qq").await.state == ChannelState::Running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let st = state.channels.status("qq").await;
    assert_eq!((st.state, st.detail.as_deref()), (ChannelState::Running, Some("bot puni")), "{st:?}");
    let identify = frames.lock().unwrap().iter().find(|f| f["op"] == 2).cloned().unwrap();
    assert_eq!(identify["d"]["token"], "QQBot tok");
    assert_eq!(identify["d"]["intents"], (1 << 25) | (1 << 12));

    // An allowed C2C message: the acknowledgement, then the answer, both
    // passive replies to it with increasing msg_seq.
    events.send(event("C2C_MESSAGE_CREATE", json!({ "id": "m1", "author": { "user_openid": "U1" }, "content": "hi" }))).unwrap();
    let l = wait_for(&log, "c2c answer", |l| posted(l).len() >= 2).await;
    let p = posted(&l);
    assert_eq!(p[0].0, "/v2/users/U1/messages");
    assert_eq!((&p[0].1["content"], &p[0].1["msg_id"], &p[0].1["msg_type"]), (&json!("⏳ Processing..."), &json!("m1"), &json!(0)));
    assert_eq!((&p[1].1["content"], &p[1].1["msg_id"]), (&json!("done"), &json!("m1")));
    assert!(p[1].1["msg_seq"].as_u64() > p[0].1["msg_seq"].as_u64());
    // QQ may deliver an event twice: the second copy is ignored.
    events.send(event("C2C_MESSAGE_CREATE", json!({ "id": "m1", "author": { "user_openid": "U1" }, "content": "hi" }))).unwrap();

    // An unknown C2C sender gets a pairing code (no acknowledgement, no turn).
    let calls = chat_calls(&log);
    events.send(event("C2C_MESSAGE_CREATE", json!({ "id": "m2", "author": { "user_openid": "U9" }, "content": "hello?" }))).unwrap();
    let l = wait_for(&log, "pairing reply", |l| posted(l).len() >= 3).await;
    let p = posted(&l);
    assert_eq!(p[2].0, "/v2/users/U9/messages");
    assert!(p[2].1["content"].as_str().unwrap().contains("pairing code"), "{:?}", p[2]);

    // A group @ from an unknown member is ignored; an allowed member is
    // answered in the group.
    events.send(event("GROUP_AT_MESSAGE_CREATE", json!({ "id": "m3", "group_openid": "G1", "author": { "member_openid": "M9" }, "content": " me too" }))).unwrap();
    events.send(event("GROUP_AT_MESSAGE_CREATE", json!({ "id": "m4", "group_openid": "G1", "author": { "member_openid": "M1" }, "content": " group hi" }))).unwrap();
    let l = wait_for(&log, "group answer", |l| posted(l).len() >= 5).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let p = posted(&log.lock().unwrap());
    assert_eq!(p.len(), 5, "{p:#?}");
    assert!(p[3..].iter().all(|(path, b)| path == "/v2/groups/G1/messages" && b["msg_id"] == "m4"), "{l:#?}");
    assert_eq!(p[4].1["content"], "done");
    assert_eq!(chat_calls(&log), calls + 1);

    // A message on our own initiative goes out without msg_id.
    channels::send_outbound(&state, "qq", "U1", "cron says hi", &[], &[]).await.unwrap();
    let l = wait_for(&log, "proactive", |l| posted(l).len() >= 6).await;
    let p = posted(&l);
    assert_eq!(p[5].0, "/v2/users/U1/messages");
    assert_eq!(p[5].1.get("msg_id"), None);

    // `/stop` where nothing runs yet is about what was written before it. What is
    // written then is answered.
    // (Whoever writes it as an answer to a message means the same.)
    for (id, words) in [("m5", "look at this"), ("m6", "tidy it up"), ("m7", "/stop"), ("m8", "how is it?")] {
        let mut said = json!({ "id": id, "author": { "user_openid": "U1" }, "content": words });
        if id == "m7" {
            said["message_scene"] = json!({ "ext": ["ref_msg_idx=X"] });
            said["msg_elements"] = json!([{ "msg_idx": "X", "content": "look at this" }]);
        }
        events.send(event("C2C_MESSAGE_CREATE", said)).unwrap();
    }
    let asked = |l: &[Value], words: &str| l.iter().any(|r| r["path"] == "/v1/chat/completions" && r["body"].to_string().contains(words));
    let l = wait_for(&log, "the question", |l| asked(l, "how is it?")).await;
    let to_stop: Vec<String> = posted(&l).iter().filter(|(_, b)| b["msg_id"] == "m7").map(|(_, b)| b["content"].to_string()).collect();
    assert!(to_stop.iter().any(|t| t.contains("Stopped. Messages sent earlier")), "{to_stop:?}");
    assert!(!asked(&l, "look at this") && !asked(&l, "tidy it up"), "{l:#?}");

    state.channels.stop_all().await;
    let _ = std::fs::remove_dir_all(root);
}

/// QQ takes four replies to a private message and five to one in a group. A
/// turn with many tools tells of the first one and keeps the rest for its
/// answer, also when the user writes again meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn qq_answers_after_many_tools() {
    const ANSWER: &str = "The answer is 42.";
    const WEATHER: &str = "Hanoi stays cloudy today, with a little drizzle in the early morning and some sun after lunch. It is 19 degrees now and gets no warmer than 23. The wind comes from the north-east, so take a light jacket along, and leave the umbrella at home unless you go out before nine.";
    let root = std::env::temp_dir().join(format!("punibot-qq-tools-{}", uuid::Uuid::new_v4().simple()));
    for i in 0..4 {
        let dir = root.join("workspace").join(format!("part{i}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("notes{i}.txt")), "x").unwrap();
    }
    let log: Log = Arc::default();
    let (events, _) = broadcast::channel(16);
    let gateway = fake_gateway(Arc::default(), events.clone()).await;
    let qq = FakeQq::new(5, None);
    let (platform, sender, wrote_again) = (qq.handler(), events.clone(), AtomicBool::new(false));
    let handler: Handler = Arc::new(move |method, path, body| match path {
        "/gateway/bot" => (200, json!({ "url": gateway, "shards": 1 })),
        "/v1/chat/completions" => {
            let done = body["messages"].as_array().map_or(0, |m| m.iter().filter(|m| m["role"] == "tool").count());
            if done == 2 && !wrote_again.swap(true, Ordering::SeqCst) {
                let _ = sender.send(event("C2C_MESSAGE_CREATE", json!({ "id": "m2", "author": { "user_openid": "U1" }, "content": "In one sentence, please." })));
            }
            let mut reply = if done < 4 { looks_into(&format!("c{done}"), &format!("part{done}")) } else { says(ANSWER) };
            if done == 3 && body.to_string().contains("QQ-WEATHER") {
                reply.insert(0, json!({"choices": [{"delta": {"content": WEATHER}}]}));
            }
            (200, json!(reply))
        }
        _ => platform(method, path, body),
    });
    let http = fake_http(log.clone(), handler).await;

    let mut cfg = Config::default();
    cfg.agents.defaults.workspace = root.join("workspace").to_string_lossy().to_string();
    cfg.agents.defaults.auto_title = false;
    cfg.agents.defaults.model = "fake-model".into();
    cfg.agents.defaults.provider = "custom".into();
    cfg.providers.insert("custom".into(), ProviderConfig { api_base: Some(format!("{http}/v1")), api_key: Some("k".into()), ..Default::default() });
    let section = json!({
        "enabled": true, "appId": "1020", "secret": "secret", "allowFrom": ["U1", "M1"],
        "tokenUrl": format!("{http}/app/getAppAccessToken"), "apiBase": http,
    });
    cfg.channels.insert("qq".into(), section);
    let state = AppState::new(cfg.clone(), DbStore::open(&root.join("s.sqlite3")).unwrap());
    channels::register_driver(Arc::new(punibot_channels::qq::Factory));
    state.channels.sync_channel(&state, &cfg, "qq").await;
    for _ in 0..200 {
        if state.channels.status("qq").await.state == ChannelState::Running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let answer_to = |id: &'static str| move |l: &[Value]| posted(l).iter().any(|(_, b)| b["content"].as_str().unwrap_or("").ends_with(ANSWER) && b["msg_id"] == id);
    events.send(event("C2C_MESSAGE_CREATE", json!({ "id": "m1", "author": { "user_openid": "U1" }, "content": "What is the answer?" }))).unwrap();
    wait_for(&log, "the private answer", answer_to("m2")).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let private = texts(&log);
    assert_eq!((private[0].0.as_str(), private[0].1.as_str()), ("⏳ Processing...", "m1"), "{private:#?}");
    let lines = |id: &str| private.iter().filter(|(text, to)| to == id && text.contains("list_dir")).count();
    assert!(lines("m1") == 1 && lines("m2") <= 1, "one tool line for each message at most: {private:#?}");
    assert!(private.iter().all(|(_, to)| to == "m1" || to == "m2"), "{private:#?}");
    assert_eq!(qq.refused(), 0, "{private:#?}");

    events.send(event("GROUP_AT_MESSAGE_CREATE", json!({ "id": "g1", "group_openid": "G1", "author": { "member_openid": "M1" }, "content": " What is the answer? And QQ-WEATHER?" }))).unwrap();
    wait_for(&log, "the group's answer", answer_to("g1")).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let group = texts(&log)[private.len()..].to_vec();
    assert_eq!(group.len(), 3, "{group:#?}");
    assert!(group.iter().all(|(_, to)| to == "g1") && group[1].0.contains("list_dir"), "{group:#?}");
    // What stood beside the last call found no reply of its own.
    assert_eq!(group[2].0, format!("{WEATHER}\n\n{ANSWER}"));
    assert_eq!(qq.refused(), 0);

    state.channels.stop_all().await;
    let _ = std::fs::remove_dir_all(root);
}

/// Long answers and files use up the same few replies; what is left over goes
/// out as messages of the bot's own, and each message has a count of its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn qq_shares_out_the_replies() {
    let qq = FakeQq::new(5, None);
    let (ch, log, _, root) = driver_at(&qq).await;
    let (m1, m2) = (reply_to("U1", "c2c", "m1"), reply_to("U1", "c2c", "m2"));

    // Two tool lines, the others are left out. For the answer the cuts between
    // paragraphs would take three messages; there are two.
    for i in 0..5 {
        ch.send(&Outbound::text(m1.clone(), format!("read_file(\"{i}\")"), OutKind::ToolHint)).await.unwrap();
    }
    let facts: Vec<String> = (0..280).map(|i| format!("fact{i}")).collect();
    let points: Vec<String> = (0..230).map(|i| format!("- point {i} of the list")).collect();
    let text = format!("{}\n\n{}", facts.join(" "), points.join("\n"));
    ch.send(&Outbound::text(m1.clone(), text.clone(), OutKind::Answer)).await.unwrap();
    let sent = texts(&log);
    assert_eq!(answered(&log), ["m1"; 4]);
    assert_eq!((sent[0].0.as_str(), sent[1].0.as_str()), ("read_file(\"0\")", "read_file(\"1\")"));
    assert_eq!(words(&format!("{}\n{}", sent[2].0, sent[3].0)), words(&text));

    // The next message has replies of its own, and the first one has none any more.
    for kind in [OutKind::Progress, OutKind::ToolHint, OutKind::ToolHint, OutKind::Progress] {
        ch.send(&Outbound::text(m2.clone(), "Let me look.", kind)).await.unwrap();
    }
    let lines: Vec<String> = (0..320).map(|i| format!("{i}. a line of a really long answer")).collect();
    ch.send(&Outbound::text(m2.clone(), lines.join("\n"), OutKind::Answer)).await.unwrap();
    ch.send(&Outbound::text(m1.clone(), "One thing more.", OutKind::Answer)).await.unwrap();
    assert_eq!(answered(&log)[4..], ["m2", "m2", "m2", "m2", "", ""]);
    let long: Vec<String> = texts(&log)[6..9].iter().map(|(text, _)| text.clone()).collect();
    assert_eq!(words(&long.join("\n")), words(&lines.join("\n")));
    assert_eq!(qq.refused(), 0);

    // Files and their caption in a group count as well. A message of the bot's
    // own never takes a reply.
    let before = texts(&log).len();
    let (a, b) = (root.join("a.txt"), root.join("b.png"));
    std::fs::write(&a, "x").unwrap();
    std::fs::write(&b, "x").unwrap();
    let g1 = reply_to("G1", "group", "g1");
    let files = Outbound { media: vec![a, b], ..Outbound::text(g1.clone(), "Both files.", OutKind::Answer) };
    ch.send(&files).await.unwrap();
    ch.send(&Outbound { proactive: true, ..Outbound::text(g1.clone(), "From a job.", OutKind::Answer) }).await.unwrap();
    ch.send(&Outbound::text(g1.clone(), "Looking.", OutKind::Progress)).await.unwrap();
    for _ in 0..3 {
        ch.send(&Outbound::text(g1.clone(), "More.", OutKind::Answer)).await.unwrap();
    }
    assert_eq!(answered(&log)[before..], ["g1", "g1", "g1", "", "g1", "g1", ""]);

    // In guilds QQ counts nothing: every line goes out.
    let before = texts(&log).len();
    let dm = Target { chat_id: "dms:9".into(), meta: json!({ "type": "dm", "guild_id": "9", "msg_id": "d1" }) };
    for i in 0..9 {
        ch.send(&Outbound::text(dm.clone(), format!("line {i}"), OutKind::ToolHint)).await.unwrap();
    }
    ch.send(&Outbound::text(dm, "The answer.", OutKind::Answer)).await.unwrap();
    assert_eq!(answered(&log)[before..], ["d1"; 10]);
    assert_eq!(qq.refused(), 0);

    // A reply that failed may have been counted: PUNI counts it too.
    let before = texts(&log).len();
    qq.broken.store(2, Ordering::SeqCst);
    let m3 = reply_to("U1", "c2c", "m3");
    for _ in 0..2 {
        assert!(ch.send(&Outbound::text(m3.clone(), "The answer.", OutKind::Answer)).await.unwrap_err().retryable);
    }
    ch.send(&Outbound::text(m3.clone(), "read_file(\"x\")", OutKind::ToolHint)).await.unwrap();
    for _ in 0..3 {
        ch.send(&Outbound::text(m3.clone(), "The answer.", OutKind::Answer)).await.unwrap();
    }
    assert_eq!(answered(&log)[before..], ["m3", "m3", "m3", "m3", ""]);
    assert_eq!(qq.refused(), 0);
    let _ = std::fs::remove_dir_all(root);
}

/// The model writes its whole answer beside a last small call and says "Done."
/// behind it. When no reply is left for the long text, the answer brings it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn qq_brings_a_long_text_along_with_the_answer() {
    let qq = FakeQq::new(5, None);
    let (ch, log, cfg, root) = driver_at(&qq).await;
    let c2c = |id: &str| reply_to("U1", "c2c", id);
    let progress = |to: &Target, text: &str| Outbound::text(to.clone(), text, OutKind::Progress);
    let answer = |to: &Target, text: &str| Outbound::text(to.clone(), text, OutKind::Answer);
    let post = |text: &str, id: &str| (text.to_string(), id.to_string());
    let facts = |n: usize| (0..n).map(|i| format!("fact{i}")).collect::<Vec<_>>().join(" ");
    let long = facts(45);
    assert_eq!(long.chars().count(), 304);
    let with_long = format!("{long}\n\nDone.");

    // It costs no reply of its own, and is said once.
    let m1 = c2c("m1");
    ch.send(&progress(&m1, "Let me look.")).await.unwrap();
    ch.send(&Outbound::text(m1.clone(), "web_search(\"x\")", OutKind::ToolHint)).await.unwrap();
    ch.send(&progress(&m1, &long)).await.unwrap();
    ch.send(&progress(&m1, "One moment.")).await.unwrap();
    ch.send(&answer(&m1, "Done.")).await.unwrap();
    ch.send(&answer(&m1, "Anything else?")).await.unwrap();
    assert_eq!(texts(&log), [post("Let me look.", "m1"), post("web_search(\"x\")", "m1"), post(&with_long, "m1"), post("Anything else?", "m1")]);

    // Too long for one message, it is cut like any answer.
    let m2 = c2c("m2");
    let longer = facts(600);
    ch.send(&progress(&m2, "Let me look.")).await.unwrap();
    ch.send(&progress(&m2, &longer)).await.unwrap();
    assert_eq!(answered(&log)[4..], ["m2"], "two messages would leave one for the answer");
    ch.send(&answer(&m2, "Done.")).await.unwrap();
    assert_eq!(answered(&log)[4..], ["m2"; 3]);
    let parts: Vec<String> = texts(&log)[5..].iter().map(|(text, _)| text.clone()).collect();
    assert!(parts.iter().all(|p| p.chars().count() <= 4000));
    assert_eq!(words(&parts.join("\n")), words(&format!("{longer}\n\nDone.")));

    // What was left out, the answer behind it, and what arrives.
    let again = format!("{long} And that is all.");
    let other = "y".repeat(304);
    for (i, (left_out, said, sent)) in [
        ("x".repeat(199), "Done.", "Done.".to_string()),
        ("x".repeat(200), "Done.", format!("{}\n\nDone.", "x".repeat(200))),
        (long.clone(), again.as_str(), again.clone()),
        (long.clone(), other.as_str(), other.clone()),
        (long.clone(), &other[1..], format!("{long}\n\n{}", &other[1..])),
    ]
    .into_iter()
    .enumerate()
    {
        let (id, before) = (format!("case{i}"), texts(&log).len());
        for text in ["Let me look.", "And there.", left_out.as_str()] {
            ch.send(&progress(&c2c(&id), text)).await.unwrap();
        }
        ch.send(&answer(&c2c(&id), said)).await.unwrap();
        assert_eq!(texts(&log)[before..], [post("Let me look.", &id), post("And there.", &id), post(&sent, &id)], "case {i}");
    }

    // The text waits for the answer of its own chat and its own turn, also when
    // the user has written again meanwhile. What PUNI sends of its own accord
    // does not take it.
    let use_up = |id: &str| {
        let (ch, to, long) = (ch.clone(), c2c(id), long.clone());
        async move {
            for text in ["Let me look.", "And there.", long.as_str()] {
                ch.send(&Outbound::text(to.clone(), text, OutKind::Progress)).await.unwrap();
            }
        }
    };
    use_up("m3").await;
    let before = texts(&log).len();
    ch.send(&Outbound { proactive: true, ..answer(&c2c("m3"), "From a job.") }).await.unwrap();
    ch.send(&answer(&reply_to("U2", "c2c", "n1"), "Hello.")).await.unwrap();
    ch.send(&answer(&c2c("m4"), "Done.")).await.unwrap();
    assert_eq!(texts(&log)[before..], [post("From a job.", ""), post("Hello.", "n1"), post(&with_long, "m4")]);
    use_up("m5").await;
    ch.turn_started(&c2c("m6")).await;
    ch.send(&answer(&c2c("m6"), "Done.")).await.unwrap();
    assert_eq!(texts(&log).last(), Some(&post("Done.", "m6")));
    assert_eq!(qq.refused(), 0);

    // An answer that failed is sent again with it.
    use_up("m7").await;
    let before = texts(&log).len();
    qq.broken.store(1, Ordering::SeqCst);
    channels::send_with_retry(&cfg, ch.as_ref(), &answer(&c2c("m7"), "Done.")).await.unwrap();
    assert_eq!(texts(&log)[before..], [post(&with_long, "m7"), post(&with_long, "m7")]);

    // QQ itself refuses the long text: PUNI did not know that nothing was left.
    qq.replies.lock().unwrap().insert("old".into(), 4);
    let before = texts(&log).len();
    ch.send(&progress(&c2c("old"), &long)).await.unwrap();
    ch.send(&answer(&c2c("old"), "Done.")).await.unwrap();
    assert_eq!(texts(&log)[before..], [post(&long, "old"), post(&with_long, "")]);
    assert_eq!(qq.refused(), 1);
    let _ = std::fs::remove_dir_all(root);
}

/// A later part that fails is sent again by itself. Each try takes one of the few
/// replies, and what has arrived takes none a second time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn qq_what_has_arrived_is_not_sent_again() {
    punibot_core::island::set_lang("en");
    let to = |id: &str| reply_to("U1", "c2c", id);
    let answer = |id: &str, text: &str| Outbound::text(to(id), text, OutKind::Answer);
    let ends = |log: &Log| texts(log).iter().map(|(text, _)| text.ends_with("THE END")).collect::<Vec<_>>();
    let long = "word ".repeat(780).trim().to_string();
    let end = format!("{}THE END", "more ".repeat(30));

    let qq = FakeQq::new(5, None);
    let (ch, log, cfg, root) = driver_at(&qq).await;
    qq.broken_end.store(1, Ordering::SeqCst);
    channels::send_with_retry(&cfg, ch.as_ref(), &answer("m1", &format!("{long}\n\n{end}"))).await.unwrap();
    assert_eq!((ends(&log), answered(&log)), (vec![false, true, true], vec!["m1".to_string(); 3]));
    // The words go, whatever becomes of the files, and the sender hears of those.
    let files = Outbound { media: vec![root.join("gone.txt")], ..answer("m1", "Here it is.") };
    let e = channels::send_with_retry(&cfg, ch.as_ref(), &files).await.unwrap_err();
    assert!(e.message.starts_with("The message went out, but without gone.txt (cannot be read"), "{e}");
    assert_eq!(texts(&log)[3..], [("Here it is.".to_string(), "m1".to_string())]);
    let _ = std::fs::remove_dir_all(root);

    // The long text had to wait for the answer, whose end then finds no reply any
    // more, nor may the bot write by itself: that text has arrived all the same,
    // and the next answer does not bring it once more.
    let qq = FakeQq::new(5, Some((400, 40034105)));
    let (ch, log, cfg, root) = driver_at(&qq).await;
    for text in ["Let me look.", "And there.", long.as_str()] {
        ch.send(&Outbound::text(to("m2"), text, OutKind::Progress)).await.unwrap();
    }
    qq.broken_end.store(1, Ordering::SeqCst);
    let e = channels::send_with_retry(&cfg, ch.as_ref(), &answer("m2", &end)).await.unwrap_err();
    assert!(!e.retryable && e.message.starts_with("Only the beginning of this message has arrived") && e.message.contains("40034105"), "{e}");
    assert_eq!(texts(&log).iter().filter(|(text, _)| *text == long).count(), 1);
    ch.send(&answer("m3", "Done.")).await.unwrap();
    assert_eq!(texts(&log).last(), Some(&("Done.".to_string(), "m3".to_string())));
    let _ = std::fs::remove_dir_all(root);
}

/// A file needs no words. The empty text behind it was refused, and the model
/// heard that nothing had been sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn qq_a_file_goes_alone() {
    let qq = FakeQq::new(5, None);
    let (ch, log, cfg, root) = driver_at(&qq).await;
    let chart = root.join("chart.png");
    std::fs::write(&chart, b"png").unwrap();
    let file = |text: &str| Outbound { media: vec![chart.clone()], proactive: true, ..Outbound::text(Target::new("U1"), text, OutKind::Answer) };
    let kinds = || posted(&log.lock().unwrap()).iter().map(|(_, b)| b["msg_type"].clone()).collect::<Vec<_>>();
    channels::send_with_retry(&cfg, ch.as_ref(), &file(" \n")).await.unwrap();
    assert_eq!(kinds(), [7]);
    channels::send_with_retry(&cfg, ch.as_ref(), &file("The chart.")).await.unwrap();
    assert_eq!((kinds(), qq.refused()), (vec![json!(7), json!(7), json!(0)], 0));
    let _ = std::fs::remove_dir_all(root);
}

/// QQ's word that a message takes no more replies counts for more than PUNI's
/// own count; where it refuses messages of the bot's own as well, nothing is
/// sent over and over.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn qq_when_replies_are_refused() {
    // PUNI was started anew and knows nothing of the replies before.
    let qq = FakeQq::new(5, None);
    qq.replies.lock().unwrap().insert("old".into(), 4);
    let (ch, log, _, root) = driver_at(&qq).await;
    let old = reply_to("U1", "c2c", "old");
    for _ in 0..3 {
        ch.send(&Outbound::text(old.clone(), "read_file(\"x\")", OutKind::ToolHint)).await.unwrap();
    }
    ch.send(&Outbound::text(old.clone(), "The answer.", OutKind::Answer)).await.unwrap();
    assert_eq!(texts(&log), [("read_file(\"x\")".to_string(), "old".to_string()), ("The answer.".to_string(), String::new())]);
    // The same with an answer that finds it out itself.
    qq.replies.lock().unwrap().insert("older".into(), 4);
    ch.send(&Outbound::text(reply_to("U1", "c2c", "older"), "The answer.", OutKind::Answer)).await.unwrap();
    assert_eq!(answered(&log)[2..], ["older", ""]);
    let posts = posted(&log.lock().unwrap());
    assert_ne!(posts[2].1["msg_seq"], posts[3].1["msg_seq"]);
    let _ = std::fs::remove_dir_all(root);

    // The user takes no messages of the bot's own. (With a status after which
    // others are sent again, up to three times.)
    let qq = FakeQq::new(5, Some((500, 40034105)));
    let (ch, log, cfg, root) = driver_at(&qq).await;
    let answer = Outbound::text(reply_to("U1", "c2c", "m1"), "The answer.", OutKind::Answer);
    for _ in 0..4 {
        channels::send_with_retry(&cfg, ch.as_ref(), &answer).await.unwrap();
    }
    let e = channels::send_with_retry(&cfg, ch.as_ref(), &answer).await.unwrap_err();
    assert!(!e.retryable && e.message.contains("40034105"), "{e:?}");
    assert_eq!(answered(&log)[4..], ["", "m1"], "refused as its own, and once more as a reply");
    channels::send_with_retry(&cfg, ch.as_ref(), &answer).await.unwrap_err();
    assert_eq!(answered(&log)[6..], [""], "QQ has said that there are no more replies");
    let _ = std::fs::remove_dir_all(root);

    // In a group that the bot's developer runs there are 50 replies.
    let qq = FakeQq::new(50, Some((400, 40034105)));
    let (ch, _, _, root) = driver_at(&qq).await;
    for _ in 0..8 {
        ch.send(&Outbound::text(reply_to("G1", "group", "g1"), "The answer.", OutKind::Answer)).await.unwrap();
    }
    assert_eq!(qq.replies.lock().unwrap()["g1"], 8);
    let _ = std::fs::remove_dir_all(root);
}

/// A job of the morning after answers nobody: QQ would refuse it as a reply to
/// yesterday's message. It takes no reply the answer may need, but where QQ wants
/// no messages of the bot's own, one is better than nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn qq_a_job_does_not_answer_an_old_message() {
    const PILLS: &str = "Time for your pills.";
    let to = |id: &str| reply_to("U1", "c2c", id);
    let own = |id: &str, text: &str, kind: OutKind| Outbound { proactive: true, ..Outbound::text(to(id), text, kind) };
    let qq = FakeQq::new(5, None);
    let (ch, log, _, root) = driver_at(&qq).await;

    // (PUNI was started anew since, and does not know how old the message is.)
    let long = (0..45).map(|i| format!("fact{i}")).collect::<Vec<_>>().join(" ");
    ch.send(&own("yesterday", "read_file(\"x\")", OutKind::ToolHint)).await.unwrap();
    ch.send(&own("yesterday", &long, OutKind::Progress)).await.unwrap();
    ch.send(&own("yesterday", "Done.", OutKind::Answer)).await.unwrap();
    ch.send(&own("yesterday", PILLS, OutKind::Answer)).await.unwrap();
    assert_eq!(texts(&log), [(format!("{long}\n\nDone."), String::new()), (PILLS.to_string(), String::new())]);
    assert_eq!(qq.refused(), 0);
    // Right behind a message it is a reply, as long as the answer keeps its share.
    ch.send(&Outbound::text(to("m1"), "Let me look.", OutKind::Progress)).await.unwrap();
    for _ in 0..2 {
        ch.send(&own("m1", PILLS, OutKind::Answer)).await.unwrap();
    }
    assert_eq!(answered(&log)[2..], ["m1", "m1", ""]);
    let _ = std::fs::remove_dir_all(root);

    // The user has switched the bot's own messages off.
    let qq = FakeQq::new(5, Some((400, 40034105)));
    qq.replies.lock().unwrap().insert("yesterday".into(), 4);
    let (ch, log, _, root) = driver_at(&qq).await;
    for _ in 0..2 {
        ch.send(&Outbound::text(to("m2"), "The answer.", OutKind::Answer)).await.unwrap();
    }
    ch.send(&own("m2", PILLS, OutKind::Answer)).await.unwrap();
    assert_eq!(answered(&log), ["m2", "m2", "", "m2"]);
    let e = ch.send(&own("yesterday", PILLS, OutKind::Answer)).await.unwrap_err();
    assert!(!e.retryable && e.message.contains("40034105") && e.message.len() > 60, "in words the owner understands: {e}");
    let _ = std::fs::remove_dir_all(root);
}

/// A driver that is started anew (PUNI restarted, a setting saved) may meet the
/// numbers of the last one. QQ then wants another number, not another message:
/// in a group it takes none of the bot's own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn qq_replies_under_another_number() {
    let qq = FakeQq::new(5, Some((400, 40034105)));
    let answer = |id: &str| Outbound::text(reply_to("G1", "group", id), "The answer.", OutKind::Answer);
    let look = |id: &str| Outbound::text(reply_to("G1", "group", id), "Let me look.", OutKind::Progress);
    let (first, _, _, one) = driver_at(&qq).await;
    first.send(&look("g1")).await.unwrap();
    let (second, log, _, two) = driver_at(&qq).await;
    second.send(&answer("g1")).await.unwrap();
    assert_eq!(texts(&log).last(), Some(&("The answer.".to_string(), "g1".to_string())));
    assert!(answered(&log).iter().all(|id| id == "g1"), "{:?}", texts(&log));
    assert_eq!(qq.replies.lock().unwrap()["g1"], 2);

    // A second later the numbers do not meet at all.
    let (first, _, _, three) = driver_at(&qq).await;
    first.send(&look("g2")).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let refused = qq.refused();
    let (second, _, _, four) = driver_at(&qq).await;
    second.send(&answer("g2")).await.unwrap();
    assert_eq!((qq.refused(), qq.replies.lock().unwrap()["g2"]), (refused, 2));

    // So many of the numbers were used, and what is posted: once more under the
    // next one, then as a message of the bot's own, which this group refuses,
    // then as a reply again.
    for (used, posts) in [(0, vec!["m"]), (1, vec!["m", "m"]), (2, vec!["m", "m", "", "m", "m"])] {
        let (ch, log, _, root) = driver_at(&qq).await;
        let id = format!("used{used}");
        qq.used.store(used, Ordering::SeqCst);
        ch.send(&answer(&id)).await.unwrap();
        let sent: Vec<&str> = answered(&log).iter().map(|to| if to.is_empty() { "" } else { "m" }).collect();
        assert_eq!(sent, posts, "{used} used");
        assert_eq!(qq.replies.lock().unwrap()[id.as_str()], 1, "{used} used");
        let _ = std::fs::remove_dir_all(root);
    }
    // A line by the way is left out before that, and the answer is still a reply.
    let (ch, log, _, five) = driver_at(&qq).await;
    qq.used.store(2, Ordering::SeqCst);
    ch.send(&look("line")).await.unwrap();
    assert_eq!(answered(&log), ["line"; 2]);
    ch.send(&answer("line")).await.unwrap();
    assert_eq!(answered(&log), ["line"; 3]);
    for dir in [one, two, three, four, five] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// The QR setup: the portal gets our key, the scan result carries the
/// secret encrypted with it (AES-256-GCM), the settings come back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn qq_qr_login() {
    use base64::Engine;
    use punibot_core::channels::{Login, LoginStep};
    use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
    let root = std::env::temp_dir().join(format!("punibot-qq-login-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&root).unwrap();
    let b64 = base64::engine::general_purpose::STANDARD;
    let key: Arc<Mutex<Vec<u8>>> = Arc::default();
    let polls = Arc::new(AtomicU64::new(0));
    let (k, n) = (key.clone(), polls.clone());
    let handler: Handler = Arc::new(move |_m, path, body| match path {
        "/lite/create_bind_task" => {
            *k.lock().unwrap() = b64.decode(body["key"].as_str().unwrap_or("")).unwrap_or_default();
            (200, json!({ "retcode": 0, "data": { "task_id": "T 1" } }))
        }
        "/lite/poll_bind_result" if n.fetch_add(1, Ordering::SeqCst) == 0 => (200, json!({ "retcode": 0, "data": { "status": 1 } })),
        "/lite/poll_bind_result" => {
            let sealing = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &k.lock().unwrap()).unwrap());
            let mut buf = b"qq-secret".to_vec();
            sealing.seal_in_place_append_tag(Nonce::assume_unique_for_key([5; 12]), Aad::empty(), &mut buf).unwrap();
            let blob = b64.encode([vec![5u8; 12], buf].concat());
            (200, json!({ "retcode": 0, "data": { "status": 2, "bot_appid": 102030, "bot_encrypt_secret": blob } }))
        }
        _ => (404, json!({ "retcode": 1, "msg": "no" })),
    });
    let log: Log = Arc::default();
    let http = fake_http(log.clone(), handler).await;
    let cfg = Config::default();
    let state = AppState::new(cfg.clone(), DbStore::open(&root.join("s.sqlite3")).unwrap());
    let section = json!({ "portalBase": http }).as_object().unwrap().clone();
    let ctx = ChannelContext::new(state, "qq", section, &cfg);
    let login = Login::default();
    let watcher = {
        let login = login.clone();
        tokio::spawn(async move {
            for _ in 0..100 {
                if let LoginStep::Qr { data, .. } = login.step() {
                    return Some(data);
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            None
        })
    };
    let fields = punibot_channels::qq::Factory.login(&ctx, login.clone()).await.unwrap();
    assert_eq!(fields.get("appId"), Some(&json!("102030")));
    assert_eq!(fields.get("secret"), Some(&json!("qq-secret")));
    assert_eq!(watcher.await.unwrap().unwrap(), format!("{http}/qqbot/openclaw/connect.html?task_id=T%201&_wv=2"));
    assert!(log.lock().unwrap().iter().all(|r| r["method"] == "POST"));
    let _ = std::fs::remove_dir_all(root);
}
