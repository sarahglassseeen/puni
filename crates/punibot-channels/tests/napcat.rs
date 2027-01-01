//! NapCat driver against a fake OneBot v11 WebSocket server and a fake
//! OpenAI server.

use futures_util::{SinkExt, StreamExt};
use punibot_core::channels::{self, ChannelContext, ChannelFactory, ChannelState};
use punibot_core::config::{Config, ProviderConfig};
use punibot_core::db::DbStore;
use punibot_core::state::AppState;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::Message;

type Log = Arc<Mutex<Vec<Value>>>;

/// A fake OpenAI server that answers "done" and records the requests.
async fn fake_llm(log: Log) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let log = log.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 8192];
                let (start, len) = loop {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..pos]).to_lowercase();
                        let len = head.lines().find_map(|l| l.strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0))).unwrap_or(0);
                        break (pos + 4, len);
                    }
                };
                while buf.len() < start + len {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                log.lock().unwrap().push(serde_json::from_slice(&buf[start..(start + len).min(buf.len())]).unwrap_or(Value::Null));
                let mut body = String::new();
                for c in [json!({"choices": [{"delta": {"content": "done"}}]}), json!({"choices": [{"delta": {}, "finish_reason": "stop"}]})] {
                    body.push_str(&format!("data: {c}\n\n"));
                }
                body.push_str("data: [DONE]\n\n");
                let head = format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
                let _ = sock.write_all(format!("{head}{body}").as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    format!("http://{addr}/v1")
}

/// A fake NapCat: answers actions (recorded in `actions`), pushes the
/// events sent on `events`, remembers the Authorization header.
async fn fake_onebot(actions: Log, events: broadcast::Sender<Value>, auth: Arc<Mutex<Vec<String>>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let next_id = Arc::new(AtomicI64::new(900));
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            let (actions, auth, next_id) = (actions.clone(), auth.clone(), next_id.clone());
            let mut rx = events.subscribe();
            tokio::spawn(async move {
                let cb = |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
                    let h = req.headers().get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
                    auth.lock().unwrap().push(h);
                    Ok(resp)
                };
                let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(sock, cb).await else { return };
                let hello = [
                    json!({ "post_type": "meta_event", "meta_event_type": "lifecycle", "sub_type": "connect", "self_id": 10001 }),
                    json!({ "post_type": "meta_event", "meta_event_type": "heartbeat", "interval": 5000, "self_id": 10001 }),
                ];
                for h in hello {
                    let _ = ws.send(Message::text(h.to_string())).await;
                }
                loop {
                    tokio::select! {
                        m = ws.next() => {
                            let Some(Ok(Message::Text(t))) = m else { return };
                            let req: Value = serde_json::from_str(&t).unwrap_or(Value::Null);
                            let data = match req["action"].as_str().unwrap_or("") {
                                "get_login_info" => json!({ "user_id": 10001, "nickname": "puni" }),
                                "send_msg" => json!({ "message_id": next_id.fetch_add(1, Ordering::SeqCst) }),
                                "get_group_member_info" => json!({ "card": "Newbie", "nickname": "nb" }),
                                _ => Value::Null,
                            };
                            let resp = json!({ "status": "ok", "retcode": 0, "data": data, "echo": req["echo"] });
                            actions.lock().unwrap().push(req);
                            let _ = ws.send(Message::text(resp.to_string())).await;
                        }
                        ev = rx.recv() => {
                            let Ok(ev) = ev else { return };
                            let _ = ws.send(Message::text(ev.to_string())).await;
                        }
                    }
                }
            });
        }
    });
    format!("ws://{addr}")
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

fn sent(log: &[Value]) -> Vec<Value> {
    log.iter().filter(|a| a["action"] == "send_msg").map(|a| a["params"].clone()).collect()
}

fn message(id: i64, kind: &str, user: i64, msg: Value) -> Value {
    let mut ev = json!({
        "post_type": "message", "message_type": kind, "self_id": 10001, "user_id": user, "message_id": id,
        "message": msg, "sender": { "user_id": user, "nickname": "Alice" },
    });
    if kind == "group" {
        ev["group_id"] = json!(555);
    }
    ev
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn napcat_end_to_end() {
    let root = std::env::temp_dir().join(format!("punibot-napcat-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(root.join("workspace")).unwrap();
    std::env::set_var("PUNIBOT_HOME", root.join("home"));
    let llm_log: Log = Arc::default();
    let actions: Log = Arc::default();
    let auth: Arc<Mutex<Vec<String>>> = Arc::default();
    let (events, _) = broadcast::channel(16);
    let url = fake_onebot(actions.clone(), events.clone(), auth.clone()).await;

    let mut cfg = Config::default();
    cfg.agents.defaults.workspace = root.join("workspace").to_string_lossy().to_string();
    cfg.agents.defaults.model = "fake-model".into();
    cfg.agents.defaults.provider = "custom".into();
    cfg.providers.insert("custom".into(), ProviderConfig { api_base: Some(fake_llm(llm_log.clone()).await), api_key: Some("k".into()), ..Default::default() });
    let section = json!({ "enabled": true, "wsUrl": url, "accessToken": "tok", "allowFrom": ["20002"], "groupPolicy": "mention", "groupPolicyOverrides": { "777": "open" } });
    cfg.channels.insert("napcat".into(), section.clone());
    let state = AppState::new(cfg.clone(), DbStore::open(&root.join("s.sqlite3")).unwrap());
    channels::register_driver(Arc::new(punibot_channels::napcat::Factory));

    // Settings → Check.
    let ctx = ChannelContext::new(state.clone(), "napcat", section.as_object().unwrap().clone(), &cfg);
    assert_eq!(punibot_channels::napcat::Factory.verify(&ctx).await.unwrap(), "QQ puni (10001)");

    state.channels.sync_channel(&state, &cfg, "napcat").await;
    for _ in 0..200 {
        if state.channels.status("napcat").await.state == ChannelState::Running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let st = state.channels.status("napcat").await;
    assert_eq!((st.state, st.detail.as_deref()), (ChannelState::Running, Some("QQ puni (10001)")), "{st:?}");
    assert!(auth.lock().unwrap().iter().all(|a| a == "Bearer tok"));

    // An allowed private message gets the answer.
    events.send(message(1, "private", 20002, json!([{ "type": "text", "data": { "text": "hi" } }]))).unwrap();
    let log = wait_for(&actions, "private answer", |l| !sent(l).is_empty()).await;
    assert_eq!(sent(&log)[0], json!({ "message": [{ "type": "text", "data": { "text": "done" } }], "message_type": "private", "user_id": 20002 }));
    // The same message again (NapCat may repeat events) is ignored.
    events.send(message(1, "private", 20002, json!("hi"))).unwrap();

    // An unknown private sender gets a pairing code and no turn.
    let calls = llm_log.lock().unwrap().len();
    events.send(message(2, "private", 30003, json!("hello?"))).unwrap();
    let log = wait_for(&actions, "pairing reply", |l| sent(l).len() >= 2).await;
    let pairing = &sent(&log)[1];
    assert_eq!(pairing["user_id"], 30003);
    assert!(pairing["message"][0]["data"]["text"].as_str().unwrap().contains("pairing code"), "{pairing}");
    assert_eq!(llm_log.lock().unwrap().len(), calls);

    // Group under "mention": plain chatter is ignored, an @ (CQ string) is
    // answered as a reply to that message.
    events.send(message(3, "group", 20002, json!([{ "type": "text", "data": { "text": "chatting" } }]))).unwrap();
    events.send(message(4, "group", 20002, json!("[CQ:at,qq=10001] hello"))).unwrap();
    let log = wait_for(&actions, "group answer", |l| sent(l).len() >= 3).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(sent(&actions.lock().unwrap()).len(), 3, "{log:#?}");
    let answer = &sent(&log)[2];
    assert_eq!(answer["group_id"], 555);
    assert_eq!(answer["message"], json!([{ "type": "reply", "data": { "id": "4" } }, { "type": "text", "data": { "text": "done" } }]));
    let prompt = llm_log.lock().unwrap().last().unwrap()["messages"].to_string();
    assert!(prompt.contains("[from Alice] hello") && !prompt.contains("Alice: ") && !prompt.contains("chatting"), "{prompt}");

    // Replying to the bot's message counts as addressing it.
    let bot_msg = 902; // ids from the fake: 900 private, 901 pairing, 902 group
    let reply = json!([{ "type": "reply", "data": { "id": bot_msg.to_string() } }, { "type": "text", "data": { "text": "and then?" } }]);
    events.send(message(5, "group", 20002, reply)).unwrap();
    wait_for(&actions, "answer to a reply", |l| sent(l).len() >= 4).await;

    // A new member is welcomed through the agent.
    events.send(json!({ "post_type": "notice", "notice_type": "group_increase", "group_id": 555, "user_id": 20002, "self_id": 10001 })).unwrap();
    let log = wait_for(&actions, "welcome", |l| sent(l).len() >= 5).await;
    assert!(log.iter().any(|a| a["action"] == "get_group_member_info"));
    let prompt = llm_log.lock().unwrap().last().unwrap()["messages"].to_string();
    assert!(prompt.contains("[from Newbie] [group event] new member Newbie joined group 555"), "{prompt}");

    state.channels.stop_all().await;
    let _ = std::fs::remove_dir_all(root);
}
