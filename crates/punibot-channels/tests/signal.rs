//! Signal driver against a fake signal-cli daemon (JSON-RPC over HTTP plus
//! Server-Sent Events) and a fake OpenAI server.

use punibot_core::channels::{self, ChannelContext, ChannelFactory, ChannelState};
use punibot_core::config::{Config, ProviderConfig};
use punibot_core::db::DbStore;
use punibot_core::state::AppState;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;

type Log = Arc<Mutex<Vec<Value>>>;

const BOT: &str = "+15550001";

/// Read one HTTP request: (method, path, body).
async fn read_request(sock: &mut TcpStream) -> Option<(String, String, Vec<u8>)> {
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
            let len = head
                .lines()
                .find_map(|l| l.to_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
                .unwrap_or(0);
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
            return Some((method, path, buf[pos + 4..end].to_vec()));
        }
    }
}

async fn respond(sock: &mut TcpStream, ctype: &str, body: &str) {
    let head = format!("HTTP/1.1 200 OK\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
    let _ = sock.write_all(format!("{head}{body}").as_bytes()).await;
    let _ = sock.shutdown().await;
}

/// A fake OpenAI server that answers `answer` and records the requests.
async fn fake_llm(answer: &'static str, log: Log) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let log = log.clone();
            tokio::spawn(async move {
                let Some((_, _, body)) = read_request(&mut sock).await else { return };
                log.lock().unwrap().push(serde_json::from_slice(&body).unwrap_or(Value::Null));
                let mut sse = String::new();
                for c in [json!({"choices": [{"delta": {"content": answer}}]}), json!({"choices": [{"delta": {}, "finish_reason": "stop"}]})] {
                    sse.push_str(&format!("data: {c}\n\n"));
                }
                sse.push_str("data: [DONE]\n\n");
                respond(&mut sock, "text/event-stream", &sse).await;
            });
        }
    });
    format!("http://{addr}/v1")
}

/// A fake `signal-cli daemon --http`: records RPC calls, streams the
/// envelopes sent on `events`.
async fn fake_daemon(rpc: Log, events: broadcast::Sender<Value>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let rpc = rpc.clone();
            let mut rx = events.subscribe();
            tokio::spawn(async move {
                let Some((method, path, body)) = read_request(&mut sock).await else { return };
                match (method.as_str(), path.as_str()) {
                    ("GET", "/api/v1/check") => respond(&mut sock, "text/plain", "").await,
                    ("GET", "/api/v1/events") => {
                        let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n:\n\n";
                        if sock.write_all(head.as_bytes()).await.is_err() {
                            return;
                        }
                        while let Ok(ev) = rx.recv().await {
                            if sock.write_all(format!("event:receive\ndata:{ev}\n\n").as_bytes()).await.is_err() {
                                return;
                            }
                        }
                    }
                    ("POST", "/api/v1/rpc") => {
                        let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                        let result = match req["method"].as_str().unwrap_or("") {
                            "send" => json!({ "timestamp": 1 }),
                            "version" => json!({ "version": "0.13.9" }),
                            "listAccounts" => json!([{ "number": BOT }]),
                            "getUserStatus" => json!([{ "number": BOT, "uuid": "bot-uuid", "isRegistered": true }]),
                            _ => json!({}),
                        };
                        let id = req["id"].clone();
                        rpc.lock().unwrap().push(req);
                        respond(&mut sock, "application/json", &json!({ "jsonrpc": "2.0", "id": id, "result": result }).to_string()).await;
                    }
                    _ => {}
                }
            });
        }
    });
    port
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

fn sends(log: &[Value]) -> Vec<Value> {
    log.iter().filter(|r| r["method"] == "send").map(|r| r["params"].clone()).collect()
}

fn envelope(from: &str, data: Value) -> Value {
    json!({ "account": BOT, "envelope": { "source": from, "sourceNumber": from, "sourceUuid": format!("uuid-{from}"), "sourceName": "Alice", "timestamp": 1, "dataMessage": data } })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signal_end_to_end() {
    let root = std::env::temp_dir().join(format!("punibot-signal-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(root.join("workspace")).unwrap();
    std::env::set_var("PUNIBOT_HOME", root.join("home"));
    punibot_core::island::set_lang("en");
    let llm_log: Log = Arc::default();
    let rpc: Log = Arc::default();
    let (events, _) = broadcast::channel(16);
    let port = fake_daemon(rpc.clone(), events.clone()).await;

    let mut cfg = Config::default();
    cfg.agents.defaults.workspace = root.join("workspace").to_string_lossy().to_string();
    cfg.agents.defaults.model = "fake-model".into();
    cfg.agents.defaults.provider = "custom".into();
    cfg.providers
        .insert("custom".into(), ProviderConfig { api_base: Some(fake_llm("**done**", llm_log.clone()).await), api_key: Some("k".into()), ..Default::default() });
    let section = json!({
        "enabled": true, "phoneNumber": BOT, "daemonHost": "127.0.0.1", "daemonPort": port,
        "dm": { "policy": "allowlist", "allowFrom": ["15550002"] },
        "group": { "enabled": true, "policy": "open", "requireMention": true },
    });
    cfg.channels.insert("signal".into(), section.clone());
    let state = AppState::new(cfg.clone(), DbStore::open(&root.join("s.sqlite3")).unwrap());
    channels::register_driver(Arc::new(punibot_channels::signal::Factory));

    // Settings → Check.
    let ctx = ChannelContext::new(state.clone(), "signal", section.as_object().unwrap().clone(), &cfg);
    assert_eq!(punibot_channels::signal::Factory.verify(&ctx).await.unwrap(), "Signal +15550001 (signal-cli 0.13.9)");

    state.channels.sync_channel(&state, &cfg, "signal").await;
    for _ in 0..200 {
        if state.channels.status("signal").await.state == ChannelState::Running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let st = state.channels.status("signal").await;
    assert_eq!((st.state, st.detail.as_deref()), (ChannelState::Running, Some("Signal +15550001")), "{st:?}");
    assert!(rpc.lock().unwrap().iter().any(|r| r["method"] == "updateConfiguration" && r["params"]["typingIndicators"] == true));

    // An allowed DM gets the answer, with Markdown turned into styles.
    events.send(envelope("+15550002", json!({ "timestamp": 1, "message": "hello" }))).unwrap();
    let log = wait_for(&rpc, "DM answer", |l| !sends(l).is_empty()).await;
    assert_eq!(sends(&log)[0], json!({ "message": "done", "recipient": ["+15550002"], "textStyle": ["0:4:BOLD"] }));
    assert_eq!(log.iter().filter(|r| r["method"] == "send").count(), 1);
    wait_for(&rpc, "typing indicator", |l| l.iter().any(|r| r["method"] == "sendTyping" && r["params"]["recipient"] == "+15550002")).await;

    // An unknown sender gets a pairing code and no turn.
    let llm_calls = llm_log.lock().unwrap().len();
    events.send(envelope("+15550003", json!({ "timestamp": 2, "message": "who are you" }))).unwrap();
    let log = wait_for(&rpc, "pairing reply", |l| sends(l).len() >= 2).await;
    let pairing = &sends(&log)[1];
    assert_eq!(pairing["recipient"], json!(["+15550003"]));
    assert!(pairing["message"].as_str().unwrap().contains("pairing code"), "{pairing}");
    assert_eq!(llm_log.lock().unwrap().len(), llm_calls);

    // Group: a message without a mention is only kept as context; the
    // mention (by the bot's UUID) is answered in the group.
    let group = json!({ "groupId": "grp==", "type": "DELIVER" });
    events.send(envelope("+15550004", json!({ "timestamp": 3, "message": "just chatting", "groupInfo": group }))).unwrap();
    let mention = json!({ "uuid": "bot-uuid", "start": 0, "length": 1 });
    events
        .send(envelope("+15550004", json!({ "timestamp": 4, "message": "\u{fffc} what's up", "mentions": [mention], "groupInfo": group })))
        .unwrap();
    let log = wait_for(&rpc, "group answer", |l| sends(l).len() >= 3).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let group_sends: Vec<Value> = sends(&rpc.lock().unwrap()).into_iter().filter(|s| s["groupId"] == "grp==").collect();
    assert_eq!(group_sends.len(), 1, "{log:#?}");
    assert_eq!(group_sends[0]["message"], "done");
    let prompt = llm_log.lock().unwrap().last().unwrap()["messages"].to_string();
    // Who writes stands in front of it all, once.
    assert!(prompt.contains(r"[from Alice] [Recent group messages for context:]\nAlice: just chatting\n---\nCurrent message:\nwhat's up"), "{prompt}");
    assert!(!prompt.contains('\u{fffc}'), "{prompt}");

    // The message tool reaches the group through the stored target.
    channels::send_outbound(&state, "signal", "grp==", "ping", &[], &[]).await.unwrap();
    let last = sends(&rpc.lock().unwrap()).last().cloned().unwrap();
    assert_eq!(last, json!({ "message": "ping", "groupId": "grp==" }));

    // The stranger's code is not approved by the group that was let in as a
    // whole, but by a person the owner named (without the `+`), in private.
    let waiting = punibot_core::pairing::list_payload();
    let code = waiting["requests"][0]["code"].as_str().unwrap().to_string();
    let approve = format!("/pairing approve {code}");
    let before = sends(&rpc.lock().unwrap()).len();
    events.send(envelope("+15550003", json!({ "timestamp": 5, "message": approve, "groupInfo": group }))).unwrap();
    let log = wait_for(&rpc, "the answer in the group", |l| sends(l).len() > before).await;
    let refused = sends(&log)[before]["message"].as_str().unwrap().to_string();
    assert!(refused.contains("PUNI app") && !refused.contains(&code), "{refused}");
    assert!(!punibot_core::pairing::is_approved("signal", "+15550003"));
    events.send(envelope("+15550002", json!({ "timestamp": 6, "message": approve }))).unwrap();
    let log = wait_for(&rpc, "the approval", |l| sends(l).len() > before + 1).await;
    assert!(sends(&log)[before + 1]["message"].as_str().unwrap().contains("approved"));
    assert!(punibot_core::pairing::is_approved("signal", "+15550003"));

    state.channels.stop_all().await;
    let _ = std::fs::remove_dir_all(root);
}
