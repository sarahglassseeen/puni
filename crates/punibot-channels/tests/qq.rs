//! QQ bot driver against a fake OpenAPI + gateway and a fake OpenAI server
//! (same HTTP listener).

use futures_util::{SinkExt, StreamExt};
use punibot_core::channels::{self, ChannelContext, ChannelFactory, ChannelState};
use punibot_core::config::{Config, ProviderConfig};
use punibot_core::db::DbStore;
use punibot_core::state::AppState;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use tokio_tungstenite::tungstenite::Message;

type Log = Arc<Mutex<Vec<Value>>>;
type Handler = Arc<dyn Fn(&str, &str, &Value) -> (u16, Value) + Send + Sync>;

/// A fake HTTP server: `/v1/chat/completions` streams "done", everything
/// else goes to `handler(method, path, body)`. Requests are logged.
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
                let (ctype, status, text) = if path.ends_with("/chat/completions") {
                    let mut s = String::new();
                    for c in [json!({"choices": [{"delta": {"content": "done"}}]}), json!({"choices": [{"delta": {}, "finish_reason": "stop"}]})] {
                        s.push_str(&format!("data: {c}\n\n"));
                    }
                    s.push_str("data: [DONE]\n\n");
                    ("text/event-stream", 200, s)
                } else {
                    let (status, v) = handler(&method, &path, &body);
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
        ("POST", p) if p.ends_with("/messages") => (200, json!({ "id": "sent", "timestamp": "2026-01-01T00:00:00+08:00" })),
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

    state.channels.stop_all().await;
    let _ = std::fs::remove_dir_all(root);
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
