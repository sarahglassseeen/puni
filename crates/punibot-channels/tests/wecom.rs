//! WeCom AI bot driver against a fake long-connection server and a fake
//! OpenAI server.

use futures_util::{SinkExt, StreamExt};
use punibot_core::channels::{self, ChannelContext, ChannelFactory, ChannelState};
use punibot_core::config::{Config, ProviderConfig};
use punibot_core::db::DbStore;
use punibot_core::state::AppState;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use tokio_tungstenite::tungstenite::Message;

type Log = Arc<Mutex<Vec<Value>>>;

/// A fake OpenAI server that answers "done" and counts the calls.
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

/// A fake `openws.work.weixin.qq.com`: answers every command (subscribe
/// only with secret "secret"), records them in `frames`, pushes `events`.
async fn fake_wecom(frames: Log, events: broadcast::Sender<Value>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            let frames = frames.clone();
            let mut rx = events.subscribe();
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(sock).await else { return };
                loop {
                    tokio::select! {
                        m = ws.next() => {
                            let Some(Ok(Message::Text(t))) = m else { return };
                            let f: Value = serde_json::from_str(&t).unwrap_or(Value::Null);
                            let ok = f["cmd"] != "aibot_subscribe" || f["body"]["secret"] == "secret";
                            let answer = if ok {
                                json!({ "headers": { "req_id": f["headers"]["req_id"] }, "errcode": 0, "errmsg": "ok" })
                            } else {
                                json!({ "headers": { "req_id": f["headers"]["req_id"] }, "errcode": 40001, "errmsg": "invalid secret" })
                            };
                            frames.lock().unwrap().push(f);
                            let _ = ws.send(Message::text(answer.to_string())).await;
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

/// Finished stream replies to the message `req_id`.
fn finished(log: &[Value], req_id: &str) -> Vec<String> {
    log.iter()
        .filter(|f| f["cmd"] == "aibot_respond_msg" && f["headers"]["req_id"] == req_id && f["body"]["stream"]["finish"] == true)
        .map(|f| f["body"]["stream"]["content"].as_str().unwrap_or("").to_string())
        .collect()
}

fn message(req_id: &str, msgid: &str, user: &str, chat: Option<&str>, text: &str) -> Value {
    let mut body = json!({ "msgid": msgid, "aibotid": "B1", "from": { "userid": user }, "msgtype": "text", "text": { "content": text } });
    match chat {
        Some(c) => {
            body["chatid"] = json!(c);
            body["chattype"] = json!("group");
        }
        None => body["chattype"] = json!("single"),
    }
    json!({ "cmd": "aibot_msg_callback", "headers": { "req_id": req_id }, "body": body })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wecom_end_to_end() {
    let root = std::env::temp_dir().join(format!("punibot-wecom-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(root.join("workspace")).unwrap();
    std::env::set_var("PUNIBOT_HOME", root.join("home"));
    let llm: Log = Arc::default();
    let frames: Log = Arc::default();
    let (events, _) = broadcast::channel(16);
    let url = fake_wecom(frames.clone(), events.clone()).await;

    let mut cfg = Config::default();
    cfg.agents.defaults.workspace = root.join("workspace").to_string_lossy().to_string();
    cfg.agents.defaults.model = "fake-model".into();
    cfg.agents.defaults.provider = "custom".into();
    cfg.providers.insert("custom".into(), ProviderConfig { api_base: Some(fake_llm(llm.clone()).await), api_key: Some("k".into()), ..Default::default() });
    let section = json!({ "enabled": true, "botId": "B1", "secret": "secret", "allowFrom": ["alice"], "welcomeMessage": "Welcome!", "wsUrl": url });
    cfg.channels.insert("wecom".into(), section.clone());
    let state = AppState::new(cfg.clone(), DbStore::open(&root.join("s.sqlite3")).unwrap());
    channels::register_driver(Arc::new(punibot_channels::wecom::Factory));

    // Settings → Check.
    let ctx = ChannelContext::new(state.clone(), "wecom", section.as_object().unwrap().clone(), &cfg);
    assert_eq!(punibot_channels::wecom::Factory.verify(&ctx).await.unwrap(), "bot B1");
    let mut bad = section.as_object().unwrap().clone();
    bad.insert("secret".into(), json!("wrong"));
    let err = punibot_channels::wecom::Factory.verify(&ChannelContext::new(state.clone(), "wecom", bad, &cfg)).await.unwrap_err();
    assert!(err.contains("40001"), "{err}");

    state.channels.sync_channel(&state, &cfg, "wecom").await;
    for _ in 0..200 {
        if state.channels.status("wecom").await.state == ChannelState::Running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let st = state.channels.status("wecom").await;
    assert_eq!((st.state, st.detail.as_deref()), (ChannelState::Running, Some("bot B1")), "{st:?}");
    let sub = frames.lock().unwrap().iter().rev().find(|f| f["cmd"] == "aibot_subscribe").cloned().unwrap();
    assert_eq!(sub["body"], json!({ "bot_id": "B1", "secret": "secret" }));

    // An allowed 1:1 message is answered as a finished stream on its req_id.
    events.send(message("r1", "m1", "alice", None, "hi")).unwrap();
    let log = wait_for(&frames, "answer", |l| !finished(l, "r1").is_empty()).await;
    assert_eq!(finished(&log, "r1"), vec!["done".to_string()]);
    // The same message again is ignored.
    events.send(message("r1b", "m1", "alice", None, "hi")).unwrap();

    // An unknown 1:1 sender gets a pairing code and no turn.
    let calls = llm.lock().unwrap().len();
    events.send(message("r2", "m2", "mallory", None, "hello?")).unwrap();
    let log = wait_for(&frames, "pairing reply", |l| !finished(l, "r2").is_empty()).await;
    assert!(finished(&log, "r2")[0].contains("pairing code"), "{log:#?}");

    // In a group, an unknown member is ignored; an allowed one is answered.
    events.send(message("r3", "m3", "mallory", Some("g1"), "me too")).unwrap();
    events.send(message("r4", "m4", "alice", Some("g1"), "group hi")).unwrap();
    let log = wait_for(&frames, "group answer", |l| !finished(l, "r4").is_empty()).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(finished(&frames.lock().unwrap(), "r3").is_empty(), "{log:#?}");
    assert!(finished(&frames.lock().unwrap(), "r1b").is_empty());
    assert_eq!(llm.lock().unwrap().len(), calls + 1);

    // enter_chat gets the welcome message.
    events.send(json!({ "cmd": "aibot_event_callback", "headers": { "req_id": "r5" }, "body": { "from": { "userid": "alice" }, "msgtype": "event", "event": { "eventtype": "enter_chat" } } })).unwrap();
    let log = wait_for(&frames, "welcome", |l| l.iter().any(|f| f["cmd"] == "aibot_respond_welcome_msg")).await;
    let welcome = log.iter().find(|f| f["cmd"] == "aibot_respond_welcome_msg").unwrap();
    assert_eq!((&welcome["headers"]["req_id"], &welcome["body"]["text"]["content"]), (&json!("r5"), &json!("Welcome!")));

    // A message sent on our own initiative uses aibot_send_msg.
    channels::send_outbound(&state, "wecom", "alice", "cron says hi", &[], &[]).await.unwrap();
    let log = wait_for(&frames, "proactive", |l| l.iter().any(|f| f["cmd"] == "aibot_send_msg")).await;
    let sent = log.iter().find(|f| f["cmd"] == "aibot_send_msg").unwrap();
    assert_eq!(sent["body"], json!({ "chatid": "alice", "msgtype": "markdown", "markdown": { "content": "cron says hi" } }));

    state.channels.stop_all().await;
    let _ = std::fs::remove_dir_all(root);
}
