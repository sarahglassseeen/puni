//! WeCom AI bot driver against a fake long-connection server and a fake
//! OpenAI server.

use futures_util::{SinkExt, StreamExt};
use punibot_core::channels::{self, ChannelContext, ChannelFactory, ChannelState, SendError, Target};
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

/// A server that takes its time, and then has no file.
async fn slow_file() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let _ = sock.read(&mut [0u8; 4096]).await;
                tokio::time::sleep(Duration::from_millis(800)).await;
                let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").await;
                let _ = sock.shutdown().await;
            });
        }
    });
    format!("http://{addr}/report.txt")
}

/// A fake `openws.work.weixin.qq.com`: answers every command (subscribe
/// only with secret "secret", replies to "late…" not at all any more, no file
/// called refused.txt, and what ends in "THE END" only when it comes again),
/// records them in `frames`, pushes `events`.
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
                            let late = f["cmd"] == "aibot_respond_msg" && f["headers"]["req_id"].as_str().unwrap_or("").starts_with("late");
                            let content = f["body"]["markdown"]["content"].as_str().unwrap_or("");
                            let busy = content.ends_with("THE END") && !frames.lock().unwrap().iter().any(|old| old["body"] == f["body"]);
                            let answer = if late {
                                json!({ "headers": { "req_id": f["headers"]["req_id"] }, "errcode": 846605, "errmsg": "invalid req_id" })
                            } else if busy {
                                json!({ "headers": { "req_id": f["headers"]["req_id"] }, "errcode": 45009, "errmsg": "api freq out of limit" })
                            } else if f["body"]["filename"] == "refused.txt" {
                                json!({ "headers": { "req_id": f["headers"]["req_id"] }, "errcode": 40058, "errmsg": "invalid file" })
                            } else if ok {
                                let body = json!({ "upload_id": "U1", "type": "file", "media_id": "M1" });
                                json!({ "headers": { "req_id": f["headers"]["req_id"] }, "errcode": 0, "errmsg": "ok", "body": body })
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

/// Core reads from the words of `util` whether a message may be there: then they are
/// kept, and the owner does not hear that it was not sent.
#[tokio::test]
async fn core_knows_what_may_be_there() {
    use punibot_channels::util::{unknown, Parts};
    let video = std::path::Path::new("C:/x/video.mp4");
    let lost = || Err::<(), SendError>(unknown("NapCat"));
    for lang in ["vi", "en"] {
        punibot_core::island::set_lang(lang);
        // One of two pieces, and the only one.
        for others in [true, false] {
            let mut parts = Parts::new();
            parts.leave_out(video, "it is empty");
            assert!(!parts.piece("Phần một", lost()).await.unwrap());
            if others {
                parts.said("Phần hai");
            }
            let e = parts.end().unwrap_err();
            assert!(e.may_be_there() && !e.begun() && !e.went_out(), "{e}");
        }
        // The end was not sent, or nothing but a file may be there.
        let mut parts = Parts::new();
        assert!(!parts.piece("Phần một", lost()).await.unwrap());
        let e = parts.cut_off(SendError::fatal("no line"));
        assert!(e.begun() && !e.may_be_there(), "{e}");
        let mut parts = Parts::new();
        assert!(!parts.file(video, lost()).await);
        let e = parts.cut_off(SendError::fatal("no line"));
        assert!(!e.begun() && !e.may_be_there(), "{e}");
    }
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

    // What a job says the next day is no reply to the message of yesterday (nor
    // to one of which nothing is known), streamed or not. A reply that WeCom
    // refuses all the same comes as a message of our own, whole and once.
    let (wecom, _) = state.channels.get("wecom").await.unwrap();
    let hours_ago = |h: i64| json!(chrono::Utc::now().timestamp_millis() - h * 3_600_000);
    for (req_id, at, tried) in [("old1", hours_ago(25), false), ("old2", Value::Null, false), ("late1", hours_ago(1), true)] {
        let target = Target { chat_id: "alice".into(), meta: json!({ "req_id": req_id, "chattype": "single", "at": at }) };
        let whole = format!("Time for your pills ({req_id}).");
        let _ = wecom.stream_update(&target, req_id, "Time", false).await;
        wecom.stream_update(&target, req_id, &whole, true).await.unwrap();
        wecom.send(&channels::Outbound::text(target, format!("{whole}!"), channels::OutKind::Answer)).await.unwrap();
        let log = frames.lock().unwrap().clone();
        assert_eq!(log.iter().any(|f| f["cmd"] == "aibot_respond_msg" && f["headers"]["req_id"] == req_id), tried, "{req_id}");
        let own: Vec<&str> = log.iter().filter(|f| f["cmd"] == "aibot_send_msg").filter_map(|f| f["body"]["markdown"]["content"].as_str()).filter(|t| t.contains(req_id)).collect();
        assert_eq!(own, [whole.clone(), format!("{whole}!")]);
    }

    // In a group a command stands beside the mention of the bot.
    let calls = llm.lock().unwrap().len();
    for (req_id, text) in [("r6", "@PUNI /help"), ("r7", "@PUNI\u{2005}/help"), ("r8", "/help @PUNI")] {
        events.send(message(req_id, req_id, "alice", Some("g1"), text)).unwrap();
        let log = wait_for(&frames, text, |l| !finished(l, req_id).is_empty()).await;
        assert!(finished(&log, req_id)[0].contains("/cancel_goal"), "{:?}", finished(&log, req_id));
    }
    assert_eq!(llm.lock().unwrap().len(), calls);

    // A piece that WeCom has no room for just now is sent again by itself, and a
    // file it does not take costs neither the words nor the other file.
    let (good, refused) = (root.join("good.txt"), root.join("refused.txt"));
    for file in [&good, &refused] {
        std::fs::write(file, "one file").unwrap();
    }
    let text = format!("{}THE END", "word ".repeat(1300));
    let e = channels::send_outbound(&state, "wecom", "bob", &text, &[refused, good], &[]).await.unwrap_err();
    assert!(e.starts_with("The message went out, but without refused.txt (") && e.contains("40058") && !e.contains("good.txt"), "{e}");
    let log = frames.lock().unwrap().clone();
    let sent: Vec<&Value> = log.iter().filter(|f| f["cmd"] == "aibot_send_msg" && f["body"]["chatid"] == "bob").collect();
    let ends: Vec<bool> = sent.iter().filter_map(|f| f["body"]["markdown"]["content"].as_str()).map(|t| t.ends_with("THE END")).collect();
    assert_eq!((sent.len(), ends), (4, vec![false, true, true]), "a file and two pieces, one of them twice");

    // A question that comes right behind a file is about that file. `/stop` waits for
    // none: where nothing runs, neither the file nor the order behind it goes on. Of a
    // stranger (g2) nothing is called off.
    let slow = slow_file().await;
    let file = |id: &str, chat: &str| {
        let mut m = message(id, id, "alice", Some(chat), "");
        m["body"]["msgtype"] = json!("file");
        m["body"]["file"] = json!({ "url": slow, "aeskey": "k", "name": "report.txt" });
        m
    };
    let says = |id: &str, who: &str, chat: &str, text: &str| message(id, id, who, Some(chat), &format!("@PUNI {text}"));
    for m in [file("s1", "g2"), says("s2", "alice", "g2", "sum it up"), says("s3", "mallory", "g2", "/stop"), file("s4", "g3"), says("s5", "alice", "g3", "tidy up by it"), says("s6", "alice", "g3", "/stop"), says("s7", "alice", "g3", "how are you?")] {
        events.send(m).unwrap();
    }
    let prompts = |l: &[Value], words: &str| -> Vec<String> { l.iter().map(Value::to_string).filter(|b| b.contains(words)).collect() };
    let l = wait_for(&llm, "both questions", |l| !prompts(l, "sum it up").is_empty() && !prompts(l, "how are you?").is_empty()).await;
    let asked = &prompts(&l, "sum it up")[0];
    assert!(asked.find("report.txt").is_some_and(|file| file < asked.find("sum it up").unwrap()), "{asked}");
    assert!(prompts(&l, "tidy up by it").is_empty() && !prompts(&l, "how are you?")[0].contains("report.txt"));
    let stopped = finished(&frames.lock().unwrap(), "s6");
    // (Another test changes the language.)
    assert!(["Stopped. Messages sent earlier", "Đã dừng. Những tin gửi trước"].iter().any(|s| stopped[0].starts_with(s)), "{stopped:?}");

    state.channels.stop_all().await;
    let _ = std::fs::remove_dir_all(root);
}
