//! WhatsApp Agent Platform driver against a fake Agent API (long-poll
//! `GET /updates`, `/messages`, `/statuses`, `/media`) and a fake OpenAI
//! server.

use base64::Engine;
use punibot_core::channels::{self, ChannelContext, ChannelFactory, ChannelState};
use punibot_core::config::{Config, ProviderConfig};
use punibot_core::db::DbStore;
use punibot_core::state::AppState;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

type Log = Arc<Mutex<Vec<Value>>>;

const TOKEN: &str = "good-token";
const FILE_BODY: &[u8] = b"meeting at 10";

struct Request {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> String {
        self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()).unwrap_or_default()
    }
    fn query(&self, key: &str) -> Option<String> {
        let q = self.path.split_once('?')?.1;
        q.split('&').find_map(|kv| kv.strip_prefix(&format!("{key}=")).map(str::to_string))
    }
}

async fn read_request(sock: &mut TcpStream) -> Option<Request> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    loop {
        let n = sock.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..pos]).to_string();
            let headers: Vec<(String, String)> = head
                .lines()
                .skip(1)
                .filter_map(|l| l.split_once(':').map(|(k, v)| (k.trim().to_lowercase(), v.trim().to_string())))
                .collect();
            let len = headers.iter().find(|(k, _)| k == "content-length").and_then(|(_, v)| v.parse::<usize>().ok()).unwrap_or(0);
            while buf.len() < pos + 4 + len {
                let n = sock.read(&mut tmp).await.ok()?;
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            let mut first = head.lines().next().unwrap_or("").split(' ');
            let method = first.next().unwrap_or("").to_string();
            let path = first.next().unwrap_or("").to_string();
            let end = (pos + 4 + len).min(buf.len());
            return Some(Request { method, path, headers, body: buf[pos + 4..end].to_vec() });
        }
    }
}

async fn respond(sock: &mut TcpStream, status: u16, ctype: &str, body: &[u8]) {
    let head = format!("HTTP/1.1 {status} X\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
    let _ = sock.write_all(head.as_bytes()).await;
    let _ = sock.write_all(body).await;
    let _ = sock.shutdown().await;
}

async fn respond_json(sock: &mut TcpStream, status: u16, v: &Value) {
    respond(sock, status, "application/json", v.to_string().as_bytes()).await;
}

/// A fake OpenAI server that answers `answer` and records the requests.
async fn fake_llm(answer: &'static str, log: Log) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let log = log.clone();
            tokio::spawn(async move {
                let Some(req) = read_request(&mut sock).await else { return };
                log.lock().unwrap().push(serde_json::from_slice(&req.body).unwrap_or(Value::Null));
                let mut sse = String::new();
                for c in [json!({"choices": [{"delta": {"content": answer}}]}), json!({"choices": [{"delta": {}, "finish_reason": "stop"}]})] {
                    sse.push_str(&format!("data: {c}\n\n"));
                }
                sse.push_str("data: [DONE]\n\n");
                respond(&mut sock, 200, "text/event-stream", sse.as_bytes()).await;
            });
        }
    });
    format!("http://{addr}/v1")
}

struct FakeApi {
    port: u16,
    /// Every request: { method, path, auth, body }.
    log: Log,
    /// Batches handed out by `GET /updates`, one per poll.
    batches: Arc<Mutex<VecDeque<Value>>>,
}

async fn fake_api() -> FakeApi {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let log: Log = Arc::default();
    let batches: Arc<Mutex<VecDeque<Value>>> = Arc::default();
    let (l, b) = (log.clone(), batches.clone());
    tokio::spawn(async move {
        let mut sent = 0u32;
        while let Ok((mut sock, _)) = listener.accept().await {
            let (log, batches) = (l.clone(), b.clone());
            sent += 1;
            let out_id = sent;
            tokio::spawn(async move {
                let Some(req) = read_request(&mut sock).await else { return };
                let auth = req.header("authorization");
                let body: Value = if req.header("content-type").starts_with("application/json") {
                    serde_json::from_slice(&req.body).unwrap_or(Value::Null)
                } else {
                    json!(String::from_utf8_lossy(&req.body).to_string())
                };
                log.lock().unwrap().push(json!({ "method": req.method, "path": req.path, "auth": auth, "body": body }));
                let route = req.path.split('?').next().unwrap_or("").to_string();
                if auth != format!("Bearer {TOKEN}") {
                    return respond_json(&mut sock, 400, &json!({ "error": { "code": 100, "message": "(#100) Invalid token" } })).await;
                }
                match (req.method.as_str(), route.as_str()) {
                    ("GET", "/updates") => {
                        let timeout: u64 = req.query("timeout").and_then(|t| t.parse().ok()).unwrap_or(0);
                        let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout);
                        loop {
                            let next = batches.lock().unwrap().pop_front();
                            if let Some(batch) = next {
                                return respond_json(&mut sock, 200, &batch).await;
                            }
                            if tokio::time::Instant::now() >= deadline {
                                return respond(&mut sock, 204, "text/plain", b"").await;
                            }
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    }
                    ("POST", "/statuses") => respond_json(&mut sock, 200, &json!({ "success": true })).await,
                    ("POST", "/messages") => {
                        respond_json(&mut sock, 200, &json!({ "messaging_product": "whatsapp", "messages": [{ "id": format!("wamid.out{out_id}") }] })).await
                    }
                    ("GET", "/media/m1") => {
                        let url = format!("http://127.0.0.1:{port}/download/m1");
                        respond_json(&mut sock, 200, &json!({ "url": url, "mime_type": "text/plain", "file_size": FILE_BODY.len() })).await
                    }
                    ("GET", "/download/m1") => respond(&mut sock, 200, "text/plain", FILE_BODY).await,
                    ("POST", "/media") => respond_json(&mut sock, 200, &json!({ "id": "up1" })).await,
                    _ => respond_json(&mut sock, 404, &json!({ "error": { "code": 131009, "message": "no route" } })).await,
                }
            });
        }
    });
    FakeApi { port, log, batches }
}

fn batch(messages: Value, next_offset: i64) -> Value {
    json!({
        "object": "whatsapp_agent_platform",
        "entry": [{ "id": "1", "changes": [{ "field": "messages", "value": {
            "messaging_product": "whatsapp",
            "contacts": [{ "wa_id": "user:55", "profile": { "name": "Alex" } }],
            "messages": messages,
            "statuses": [{ "id": "wamid.prev", "status": "read", "recipient_id": "user:55", "timestamp": "1" }],
        }}]}],
        "next_offset": next_offset,
    })
}

fn text_msg(from: &str, id: &str, ts: i64, body: &str) -> Value {
    json!({ "from": from, "id": id, "timestamp": ts.to_string(), "type": "text", "text": { "body": body } })
}

async fn wait_for(log: &Log, what: &str, pred: impl Fn(&[Value]) -> bool) -> Vec<Value> {
    for _ in 0..800 {
        let l = log.lock().unwrap().clone();
        if pred(&l) {
            return l;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting for {what}; log: {:#?}", log.lock().unwrap());
}

fn calls(log: &[Value], method: &str, path: &str) -> Vec<Value> {
    log.iter().filter(|r| r["method"] == method && r["path"].as_str().unwrap_or("").split('?').next() == Some(path)).cloned().collect()
}

fn sends(log: &[Value]) -> Vec<Value> {
    calls(log, "POST", "/messages").into_iter().map(|r| r["body"].clone()).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn whatsapp_agent_end_to_end() {
    let root = std::env::temp_dir().join(format!("punibot-wa-agent-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(root.join("workspace")).unwrap();
    let home = root.join("home");
    std::env::set_var("PUNIBOT_HOME", &home);
    let llm_log: Log = Arc::default();
    let api = fake_api().await;

    let mut cfg = Config::default();
    cfg.agents.defaults.workspace = root.join("workspace").to_string_lossy().to_string();
    cfg.agents.defaults.model = "fake-model".into();
    cfg.agents.defaults.provider = "custom".into();
    cfg.providers
        .insert("custom".into(), ProviderConfig { api_base: Some(fake_llm("**done**", llm_log.clone()).await), api_key: Some("k".into()), ..Default::default() });
    let mut section = json!({
        "enabled": true, "token": TOKEN, "apiBase": format!("http://127.0.0.1:{}/", api.port),
        "allowFrom": ["user:55"], "pollTimeout": 1,
    });
    cfg.channels.insert("whatsapp_agent".into(), section.clone());
    let state = AppState::new(cfg.clone(), DbStore::open(&root.join("s.sqlite3")).unwrap());
    channels::register_driver(Arc::new(punibot_channels::whatsapp_agent::Factory));
    channels::register_driver(Arc::new(punibot_channels::whatsapp::Factory));

    // Settings → Check: good and bad token.
    let factory = punibot_channels::whatsapp_agent::Factory;
    let ctx = ChannelContext::new(state.clone(), "whatsapp_agent", section.as_object().unwrap().clone(), &cfg);
    assert!(factory.verify(&ctx).await.unwrap().contains("token accepted"));
    let mut bad = section.clone();
    bad["token"] = json!("bad-token");
    let bad_ctx = ChannelContext::new(state.clone(), "whatsapp_agent", bad.as_object().unwrap().clone(), &cfg);
    assert!(factory.verify(&bad_ctx).await.unwrap_err().contains("rejected this token"));
    // The linked-device channel is registered but refuses clearly.
    let wa_ctx = ChannelContext::new(state.clone(), "whatsapp", Default::default(), &cfg);
    assert!(punibot_channels::whatsapp::Factory.verify(&wa_ctx).await.unwrap_err().contains("use the WhatsApp Agent API channel"));
    assert!(!punibot_channels::whatsapp::Factory.supports_login());

    // First batch: retained history (skipped), the creator, an unknown sender.
    let now = chrono::Utc::now().timestamp() + 60;
    api.batches.lock().unwrap().push_back(batch(
        json!([
            text_msg("user:55", "wamid.old", 1000, "old history"),
            text_msg("user:55", "wamid.1", now, "hello"),
            text_msg("user:77", "wamid.2", now, "who are you"),
        ]),
        10,
    ));
    state.channels.sync_channel(&state, &cfg, "whatsapp_agent").await;
    for _ in 0..200 {
        if state.channels.status("whatsapp_agent").await.state == ChannelState::Running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let st = state.channels.status("whatsapp_agent").await;
    assert_eq!((st.state, st.detail.as_deref()), (ChannelState::Running, Some("WhatsApp agent")), "{st:?}");

    // The creator gets the answer, quoting the message; the unknown sender
    // gets a pairing code and no turn.
    let log = wait_for(&api.log, "answer and pairing reply", |l| sends(l).len() >= 2).await;
    let out = sends(&log);
    let answer = out.iter().find(|s| s["to"] == "user:55").expect("answer to the creator");
    assert_eq!(answer["text"]["body"], "**done**");
    assert_eq!(answer["context"]["message_id"], "wamid.1");
    let pairing = out.iter().find(|s| s["to"] == "user:77").expect("pairing reply");
    assert!(pairing["text"]["body"].as_str().unwrap().contains("pairing code"), "{pairing}");
    assert_eq!(llm_log.lock().unwrap().len(), 1);
    let prompt = llm_log.lock().unwrap()[0]["messages"].to_string();
    assert!(prompt.contains("hello") && !prompt.contains("old history") && !prompt.contains("who are you"), "{prompt}");
    // Read receipt with typing for the creator only.
    let statuses: Vec<Value> = calls(&log, "POST", "/statuses").into_iter().map(|r| r["body"].clone()).collect();
    assert_eq!(statuses, vec![json!({ "messaging_product": "whatsapp", "status": "read", "message_id": "wamid.1", "typing_indicator": { "type": "text" } })]);
    // Polls of the running channel (the probes above use limit=1).
    let polls: Vec<Value> = calls(&log, "GET", "/updates").into_iter().filter(|p| p["path"].as_str().unwrap().contains("limit=50")).collect();
    assert!(polls.iter().all(|p| p["auth"] == format!("Bearer {TOKEN}")));
    assert!(polls[0]["path"].as_str().unwrap().contains("offset=0") && polls[0]["path"].as_str().unwrap().contains("timeout=0"), "{polls:?}");

    // Second batch: a replay of wamid.1 (deduplicated) and a document.
    let digest = base64::engine::general_purpose::STANDARD.encode(ring::digest::digest(&ring::digest::SHA256, FILE_BODY).as_ref());
    api.batches.lock().unwrap().push_back(batch(
        json!([
            text_msg("user:55", "wamid.1", now, "hello"),
            { "from": "user:55", "id": "wamid.3", "timestamp": now.to_string(), "type": "document",
              "document": { "id": "m1", "mime_type": "text/plain", "filename": "notes.txt", "caption": "read this", "sha256": digest } },
        ]),
        12,
    ));
    let log = wait_for(&api.log, "second answer", |l| sends(l).len() >= 3).await;
    let polls: Vec<Value> = calls(&log, "GET", "/updates").into_iter().filter(|p| p["path"].as_str().unwrap().contains("limit=50")).collect();
    assert!(polls.iter().skip(1).all(|p| p["path"].as_str().unwrap().contains("offset=10") || p["path"].as_str().unwrap().contains("offset=12")));
    assert_eq!(sends(&log)[2]["context"]["message_id"], "wamid.3");
    assert_eq!(llm_log.lock().unwrap().len(), 2);
    let prompt = llm_log.lock().unwrap()[1]["messages"].to_string();
    assert!(prompt.contains("read this"), "{prompt}");
    let media_dir = home.join("media").join("whatsapp_agent");
    let saved: Vec<_> = std::fs::read_dir(&media_dir).unwrap().filter_map(Result::ok).map(|e| e.path()).collect();
    assert_eq!(saved.len(), 1, "{saved:?}");
    let name = saved[0].file_name().unwrap().to_string_lossy().to_string();
    assert!(name.starts_with("notes-") && name.ends_with(".txt"), "{name}");
    assert_eq!(std::fs::read(&saved[0]).unwrap(), FILE_BODY);
    let dl = calls(&log, "GET", "/download/m1");
    assert_eq!(dl.len(), 1);

    // The message tool: text without a quote, then the upload and the
    // document message.
    let file = root.join("report.pdf");
    std::fs::write(&file, b"%PDF-1.4 fake").unwrap();
    channels::send_outbound(&state, "whatsapp_agent", "creator", "ping", &[file], &[]).await.unwrap();
    let log = api.log.lock().unwrap().clone();
    let out = sends(&log);
    let n = out.len();
    assert_eq!(out[n - 2], json!({ "messaging_product": "whatsapp", "to": "user:55", "type": "text", "text": { "body": "ping" } }));
    assert_eq!(out[n - 1], json!({ "messaging_product": "whatsapp", "to": "user:55", "type": "document", "document": { "id": "up1", "filename": "report.pdf" } }));
    let upload = calls(&log, "POST", "/media");
    let form = upload[0]["body"].as_str().unwrap();
    assert!(form.contains("name=\"file\"") && form.contains("application/pdf") && form.contains("%PDF-1.4 fake"), "{form}");

    // Files WhatsApp does not take stay behind. The words and the other file
    // go, and whoever sent them hears which did not, and why.
    let [photo, sticker, small] = ["photo.jpg", "sticker.webp", "small.txt"].map(|n| root.join(n));
    for (file, size) in [(&photo, 6 << 20), (&sticker, 800 << 10), (&small, 1)] {
        std::fs::File::create(file).unwrap().set_len(size).unwrap();
    }
    let e = channels::send_outbound(&state, "whatsapp_agent", "creator", "the photos", &[photo.clone(), sticker, small], &[]).await.unwrap_err();
    assert!(e.starts_with("The message went out, but without photo.jpg (larger than 5 MB") && e.contains("sticker.webp (larger than 500 KB") && !e.contains("small.txt"), "{e}");
    let out = sends(&api.log.lock().unwrap());
    assert_eq!(out.len(), n + 2);
    assert_eq!((&out[n]["text"]["body"], &out[n + 1]["document"]["filename"]), (&json!("the photos"), &json!("small.txt")));
    let e = channels::send_outbound(&state, "whatsapp_agent", "creator", "", &[photo], &[]).await.unwrap_err();
    assert!(e.starts_with("Nothing was sent: photo.jpg (") && sends(&api.log.lock().unwrap()).len() == n + 2, "{e}");

    // The cursor is on disk without the token.
    state.channels.stop_all().await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let saved_state = std::fs::read_to_string(home.join("whatsapp-agent").join("state.json")).unwrap();
    assert!(!saved_state.contains(TOKEN));
    let st: Value = serde_json::from_str(&saved_state).unwrap();
    assert_eq!(st["offset"], 12);
    assert_eq!(st["creator_id"], "user:55");
    assert!(st["seen"].as_array().unwrap().contains(&json!("wamid.3")));

    // A rejected token stops the channel with an actionable error.
    section["token"] = json!("bad-token");
    cfg.channels.insert("whatsapp_agent".into(), section);
    state.channels.sync_channel(&state, &cfg, "whatsapp_agent").await;
    let mut st = state.channels.status("whatsapp_agent").await;
    for _ in 0..200 {
        if st.state == ChannelState::Failed {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
        st = state.channels.status("whatsapp_agent").await;
    }
    assert_eq!(st.state, ChannelState::Failed, "{st:?}");
    assert!(st.error.as_deref().unwrap_or("").contains("token was rejected"), "{st:?}");

    state.channels.stop_all().await;
    let _ = std::fs::remove_dir_all(root);
}
