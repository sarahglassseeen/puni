//! DingTalk driver against a fake OpenAPI + Stream Mode server and a fake
//! OpenAI server (same HTTP listener).

use futures_util::{SinkExt, StreamExt};
use punibot_core::channels::{self, ChannelContext, ChannelFactory, ChannelState, OutKind, Outbound, Target};
use punibot_core::config::{Config, ProviderConfig};
use punibot_core::db::DbStore;
use punibot_core::state::AppState;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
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
                    if path.starts_with("/slow") {
                        tokio::time::sleep(Duration::from_millis(800)).await;
                    }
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

/// A fake stream endpoint: pushes `events`, records what the client sends
/// (`acks`) and the request URIs (`uris`).
async fn fake_stream(events: broadcast::Sender<Value>, acks: Log, uris: Arc<Mutex<Vec<String>>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            let (acks, uris) = (acks.clone(), uris.clone());
            let mut rx = events.subscribe();
            tokio::spawn(async move {
                #[allow(clippy::result_large_err)]
                let cb = |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
                    uris.lock().unwrap().push(req.uri().to_string());
                    Ok(resp)
                };
                let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(sock, cb).await else { return };
                loop {
                    tokio::select! {
                        m = ws.next() => match m {
                            Some(Ok(Message::Text(t))) => acks.lock().unwrap().push(serde_json::from_str(&t).unwrap_or(Value::Null)),
                            Some(Ok(_)) => {}
                            _ => return,
                        },
                        ev = rx.recv() => {
                            let Ok(ev) = ev else { return };
                            let _ = ws.send(Message::text(ev.to_string())).await;
                        }
                    }
                }
            });
        }
    });
    format!("ws://{addr}/connect")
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

/// Robot messages sent: (path, body with msgParam parsed).
fn robot(log: &[Value]) -> Vec<Value> {
    log.iter()
        .filter(|r| r["path"].as_str().unwrap_or("").starts_with("/v1.0/robot/") && !r["path"].as_str().unwrap_or("").contains("messageFiles"))
        .map(|r| {
            let mut b = r["body"].clone();
            b["msgParam"] = serde_json::from_str(b["msgParam"].as_str().unwrap_or("null")).unwrap_or(Value::Null);
            b["path"] = r["path"].clone();
            b
        })
        .collect()
}

fn callback(id: &str, data: Value) -> Value {
    json!({
        "specVersion": "1.0", "type": "CALLBACK",
        "headers": { "topic": "/v1.0/im/bot/messages/get", "messageId": id, "contentType": "application/json" },
        "data": data.to_string(),
    })
}

fn bot_message(sender: &str, conv_type: &str, conv: &str, text: &str) -> Value {
    json!({
        "msgtype": "text", "text": { "content": text }, "senderStaffId": sender, "senderNick": "Alice",
        "conversationType": conv_type, "conversationId": conv, "msgId": format!("{sender}-{text}"),
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dingtalk_end_to_end() {
    let root = std::env::temp_dir().join(format!("punibot-dingtalk-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(root.join("workspace")).unwrap();
    std::env::set_var("PUNIBOT_HOME", root.join("home"));
    let log: Log = Arc::default();
    let acks: Log = Arc::default();
    let uris: Arc<Mutex<Vec<String>>> = Arc::default();
    let (events, _) = broadcast::channel(16);
    let ws_url = fake_stream(events.clone(), acks.clone(), uris.clone()).await;
    let base: Arc<std::sync::OnceLock<String>> = Arc::default();
    let files = base.clone();
    let handler: Handler = Arc::new(move |_m, path, body| match path {
        "/v1.0/robot/messageFiles/download" => (200, json!({ "downloadUrl": format!("{}/slow.txt", files.get().unwrap()) })),
        "/slow.txt" => (200, json!("the report")),
        "/v1.0/oauth2/accessToken" if body["appSecret"] == "secret" => (200, json!({ "accessToken": "tok", "expireIn": 7200 })),
        "/v1.0/oauth2/accessToken" => (400, json!({ "code": "invalidClientSecret", "message": "bad secret" })),
        "/v1.0/gateway/connections/open" => (200, json!({ "endpoint": ws_url, "ticket": "t/1+" })),
        p if p.starts_with("/v1.0/robot/") => (200, json!({ "processQueryKey": "k" })),
        _ => (404, json!({})),
    });
    let http = fake_http(log.clone(), handler).await;
    base.set(http.clone()).unwrap();

    let mut cfg = Config::default();
    cfg.agents.defaults.workspace = root.join("workspace").to_string_lossy().to_string();
    cfg.agents.defaults.model = "fake-model".into();
    cfg.agents.defaults.provider = "custom".into();
    cfg.providers.insert("custom".into(), ProviderConfig { api_base: Some(format!("{http}/v1")), api_key: Some("k".into()), ..Default::default() });
    let section = json!({
        "enabled": true, "clientId": "ding1", "clientSecret": "secret", "allowFrom": ["staff1"],
        "apiBase": http, "oapiBase": http, "groupUserIsolation": true,
    });
    cfg.channels.insert("dingtalk".into(), section.clone());
    let state = AppState::new(cfg.clone(), DbStore::open(&root.join("s.sqlite3")).unwrap());
    channels::register_driver(Arc::new(punibot_channels::dingtalk::Factory));

    // Settings → Check, with good and bad credentials.
    let ctx = ChannelContext::new(state.clone(), "dingtalk", section.as_object().unwrap().clone(), &cfg);
    assert_eq!(punibot_channels::dingtalk::Factory.verify(&ctx).await.unwrap(), "app ding1");
    let mut bad = section.as_object().unwrap().clone();
    bad.insert("clientSecret".into(), json!("wrong"));
    let err = punibot_channels::dingtalk::Factory.verify(&ChannelContext::new(state.clone(), "dingtalk", bad, &cfg)).await.unwrap_err();
    assert!(err.contains("rejected"), "{err}");

    state.channels.sync_channel(&state, &cfg, "dingtalk").await;
    for _ in 0..200 {
        if state.channels.status("dingtalk").await.state == ChannelState::Running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let st = state.channels.status("dingtalk").await;
    assert_eq!((st.state, st.detail.as_deref()), (ChannelState::Running, Some("app ding1")), "{st:?}");
    assert!(uris.lock().unwrap()[0].ends_with("/connect?ticket=t%2F1%2B"), "{:?}", uris.lock().unwrap());
    let open = log.lock().unwrap().iter().find(|r| r["path"] == "/v1.0/gateway/connections/open").cloned().unwrap();
    assert_eq!(open["body"]["subscriptions"], json!([{ "type": "CALLBACK", "topic": "/v1.0/im/bot/messages/get" }]));

    // A ping is answered with its data.
    events.send(json!({ "type": "SYSTEM", "headers": { "topic": "ping", "messageId": "p1" }, "data": "{\"opaque\":\"1\"}" })).unwrap();
    let a = wait_for(&acks, "ping ack", |l| l.iter().any(|a| a["headers"]["messageId"] == "p1")).await;
    assert!(a.iter().any(|a| a["headers"]["messageId"] == "p1" && a["data"] == "{\"opaque\":\"1\"}" && a["code"] == 200));

    // An allowed private message is acked and answered by batchSend.
    events.send(callback("m1", bot_message("staff1", "1", "c1", "hi"))).unwrap();
    let l = wait_for(&log, "private answer", |l| !robot(l).is_empty()).await;
    let sent = &robot(&l)[0];
    assert_eq!(sent["path"], "/v1.0/robot/oToMessages/batchSend");
    assert_eq!((&sent["userIds"], &sent["robotCode"], &sent["msgKey"]), (&json!(["staff1"]), &json!("ding1"), &json!("sampleMarkdown")));
    assert_eq!(sent["msgParam"]["text"], "done");
    assert!(acks.lock().unwrap().iter().any(|a| a["headers"]["messageId"] == "m1" && a["data"] == "{\"response\":\"OK\"}"));

    // An unknown private sender gets a pairing code and no turn.
    let calls = log.lock().unwrap().iter().filter(|r| r["path"] == "/v1/chat/completions").count();
    events.send(callback("m2", bot_message("staff9", "1", "c9", "hello?"))).unwrap();
    let l = wait_for(&log, "pairing reply", |l| robot(l).len() >= 2).await;
    let pairing = &robot(&l)[1];
    assert_eq!(pairing["userIds"], json!(["staff9"]));
    assert!(pairing["msgParam"]["text"].as_str().unwrap().contains("pairing code"), "{pairing}");

    // In a group, an unknown member is ignored; an allowed one is answered
    // in the group, naming the sender, in their own session.
    events.send(callback("m3", bot_message("staff9", "2", "cg", "me too"))).unwrap();
    events.send(callback("m4", bot_message("staff1", "2", "cg", "group hi"))).unwrap();
    let l = wait_for(&log, "group answer", |l| robot(l).len() >= 3).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let all = robot(&log.lock().unwrap());
    assert_eq!(all.len(), 3, "{all:#?}");
    let group = &robot(&l)[2];
    assert_eq!(group["path"], "/v1.0/robot/groupMessages/send");
    assert_eq!(group["openConversationId"], "cg");
    assert_eq!(group["msgParam"]["text"], "# @Alice\n\ndone");
    let chats = log.lock().unwrap().iter().filter(|r| r["path"] == "/v1/chat/completions").count();
    assert_eq!(chats, calls + 1, "the stranger must not start a turn");
    let meta = state.db.lock().unwrap().get_metadata("dingtalk:group:cg:staff1");
    assert_eq!(meta["channel_target"]["chat_id"], "group:cg", "{meta:?}");

    // A question that comes right behind a file is about that file. `/stop` waits for
    // none: where nothing runs, neither the file nor the order behind it goes on.
    punibot_core::island::set_lang("en");
    let file = |conv_type: &str, conv: &str| {
        let mut m = bot_message("staff1", conv_type, conv, "");
        m["msgtype"] = json!("file");
        m["content"] = json!({ "downloadCode": "f1", "fileName": "report.txt" });
        m
    };
    let mut said = robot(&log.lock().unwrap()).len();
    for (id, m) in [("m5", file("2", "cg")), ("m6", bot_message("staff1", "2", "cg", "sum it up")), ("m7", file("1", "c1")), ("m8", bot_message("staff1", "1", "c1", "tidy up by it")), ("m9", bot_message("staff1", "1", "c1", "/stop"))] {
        events.send(callback(id, m)).unwrap();
    }
    let prompts = |l: &[Value], words: &str| -> Vec<String> { l.iter().filter(|r| r["path"] == "/v1/chat/completions").map(|r| r["body"].to_string()).filter(|b| b.contains(words)).collect() };
    let l = wait_for(&log, "the question", |l| !prompts(l, "sum it up").is_empty()).await;
    let asked = &prompts(&l, "sum it up")[0];
    assert!(asked.find("report.txt").is_some_and(|file| file < asked.find("sum it up").unwrap()), "{asked}");
    // (Answered before the file was there.)
    let stopped = robot(&l)[said]["msgParam"]["text"].to_string();
    assert!(stopped.contains("Stopped. Messages sent earlier"), "{stopped}");
    said = robot(&l).len();
    events.send(callback("m10", bot_message("staff1", "1", "c1", "how are you?"))).unwrap();
    let l = wait_for(&log, "the next question", |l| !prompts(l, "how are you?").is_empty() && robot(l).len() > said).await;
    assert!(prompts(&l, "tidy up by it").is_empty() && !prompts(&l, "how are you?")[0].contains("report.txt"));

    state.channels.stop_all().await;
    let _ = std::fs::remove_dir_all(root);
}

/// A later part that fails is sent again by itself: what is there already does
/// not come a second time. A file that does not go in the end is an error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_has_arrived_is_not_sent_again() {
    let root = std::env::temp_dir().join(format!("punibot-dingtalk-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&root).unwrap();
    let log: Log = Arc::default();
    // So many of the next uploads, and of the next posts with the end of a text, fail.
    let failing = Arc::new(AtomicUsize::new(0));
    let left = failing.clone();
    let handler: Handler = Arc::new(move |_m, path, body| {
        let upload = path.starts_with("/media/upload");
        let later = upload || body["msgParam"].as_str().is_some_and(|p| p.contains("THE END"));
        if later && left.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1)).is_ok() {
            return (502, json!({}));
        }
        match path {
            "/v1.0/oauth2/accessToken" => (200, json!({ "accessToken": "tok", "expireIn": 7200 })),
            _ if upload => (200, json!({ "errcode": 0, "media_id": "@m1" })),
            _ => (200, json!({ "processQueryKey": "k" })),
        }
    });
    let http = fake_http(log.clone(), handler).await;
    let cfg = Config::default();
    let state = AppState::new(cfg.clone(), DbStore::open(&root.join("s.sqlite3")).unwrap());
    let section = json!({ "clientId": "ding1", "clientSecret": "secret", "apiBase": http, "oapiBase": http });
    let ch = punibot_channels::dingtalk::Factory.create(ChannelContext::new(state, "dingtalk", section.as_object().unwrap().clone(), &cfg)).unwrap();
    let file = root.join("report.zip");
    std::fs::write(&file, "one file").unwrap();
    let send = async |text: &str, files: &[&std::path::PathBuf], fails: usize| {
        log.lock().unwrap().clear();
        failing.store(fails, Ordering::SeqCst);
        let media = files.iter().map(|f| f.to_path_buf()).collect();
        let msg = Outbound { media, proactive: true, ..Outbound::text(Target::new("staff1"), text, OutKind::Answer) };
        let sent = channels::send_with_retry(&cfg, ch.as_ref(), &msg).await.map_err(|e| e.message);
        let posts: Vec<Value> = robot(&log.lock().unwrap());
        (sent, posts)
    };

    let (sent, posts) = send("The report", &[&file], 1).await;
    let keys: Vec<&str> = posts.iter().filter_map(|p| p["msgKey"].as_str()).collect();
    assert_eq!((sent, keys), (Ok(()), vec!["sampleMarkdown", "sampleFile"]));

    let (sent, posts) = send("The report", &[&file], 3).await;
    let e = sent.unwrap_err();
    assert!(e.starts_with("The message went out, but without report.zip (") && e.contains("HTTP 502"), "{e}");
    assert_eq!(posts.len(), 1, "the words once, and nothing else: {posts:?}");

    let (sent, posts) = send(&format!("{}THE END", "word ".repeat(1100)), &[], 1).await;
    let ends: Vec<bool> = posts.iter().map(|p| p["msgParam"]["text"].as_str().unwrap().ends_with("THE END")).collect();
    assert_eq!((sent, ends), (Ok(()), vec![false, true, true]));

    let (sent, posts) = send("", &[&root.join("gone.zip")], 0).await;
    assert!(sent.as_ref().is_err_and(|e| e.starts_with("Nothing was sent: gone.zip (cannot be read")) && posts.is_empty(), "{sent:?}");
    let _ = std::fs::remove_dir_all(root);
}
