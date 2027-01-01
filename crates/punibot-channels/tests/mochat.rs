//! Mochat driver against a fake claw HTTP API, a fake Socket.IO server
//! (Engine.IO v4 over WebSocket, msgpack parser) and a fake OpenAI server.

use futures_util::{SinkExt, StreamExt};
use punibot_channels::mochat::socketio::{self, Packet};
use punibot_core::channels::{self, ChannelState};
use punibot_core::config::{Config, ProviderConfig};
use punibot_core::db::DbStore;
use punibot_core::state::AppState;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

type Log = Arc<Mutex<Vec<Value>>>;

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
            let path = head.lines().next().unwrap_or("").split(' ').nth(1).unwrap_or("").to_string();
            let end = (pos + 4 + len).min(buf.len());
            return Some((head.to_lowercase(), path, buf[pos + 4..end].to_vec()));
        }
    }
}

async fn respond(sock: &mut TcpStream, ctype: &str, body: &str) {
    let head = format!("HTTP/1.1 200 OK\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
    let _ = sock.write_all(format!("{head}{body}").as_bytes()).await;
    let _ = sock.shutdown().await;
}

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

/// The claw HTTP API: records every call.
async fn fake_api(log: Log) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let log = log.clone();
            tokio::spawn(async move {
                let Some((head, path, body)) = read_request(&mut sock).await else { return };
                let token = head.lines().find_map(|l| l.strip_prefix("x-claw-token:")).unwrap_or("").trim().to_string();
                let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                log.lock().unwrap().push(json!({ "path": path, "token": token, "body": body }));
                let data = match path.as_str() {
                    "/api/claw/sessions/watch" => {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        let sid = body["sessionId"].clone();
                        if sid == "session_a" && body["cursor"] == 4 {
                            let p = json!({ "messageId": "m6", "author": "u1", "content": "via http" });
                            json!({ "sessionId": sid, "cursor": 5, "events": [{ "seq": 5, "type": "message.add", "payload": p }] })
                        } else if sid == "session_a" && body["cursor"] == 0 {
                            // Asked by somebody who has read nothing yet: all there is.
                            let p = json!({ "messageId": "m7", "author": "u1", "content": "while it was off" });
                            json!({ "sessionId": sid, "cursor": 9, "events": [{ "seq": 9, "type": "message.add", "payload": p }] })
                        } else {
                            json!({ "sessionId": sid, "cursor": body["cursor"], "events": [] })
                        }
                    }
                    "/api/claw/sessions/list" => json!({ "sessions": [] }),
                    "/api/claw/groups/get" => json!({ "panels": [] }),
                    _ => json!({}),
                };
                respond(&mut sock, "application/json", &json!({ "code": 200, "data": data }).to_string()).await;
            });
        }
    });
    port
}

/// A Socket.IO server with the msgpack parser. Records the handshake and
/// the client's packets; pushes the packets sent on the returned channel.
async fn fake_socket(log: Log) -> (u16, mpsc::UnboundedSender<Packet>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (push_tx, push_rx) = mpsc::unbounded_channel::<Packet>();
    let push_rx = Arc::new(tokio::sync::Mutex::new(push_rx));
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            let (log, push_rx) = (log.clone(), push_rx.clone());
            tokio::spawn(async move {
                let uri = Arc::new(Mutex::new(String::new()));
                let u = uri.clone();
                let cb = move |req: &tokio_tungstenite::tungstenite::handshake::server::Request, resp| {
                    *u.lock().unwrap() = req.uri().to_string();
                    Ok(resp)
                };
                let Ok(ws) = tokio_tungstenite::accept_hdr_async(sock, cb).await else { return };
                log.lock().unwrap().push(json!({ "uri": uri.lock().unwrap().clone() }));
                let (mut tx, mut rx) = ws.split();
                let _ = tx.send(Message::Text(r#"0{"sid":"e1","upgrades":[],"pingInterval":25000,"pingTimeout":20000}"#.into())).await;
                let mut push_rx = push_rx.lock().await;
                loop {
                    tokio::select! {
                        m = rx.next() => {
                            let Some(Ok(m)) = m else { return };
                            let packet = match &m {
                                Message::Binary(b) => socketio::decode_msgpack(b),
                                Message::Text(t) => {
                                    log.lock().unwrap().push(json!({ "text": t.as_str() }));
                                    continue;
                                }
                                _ => continue,
                            };
                            match packet {
                                Some(Packet::Connect(auth)) => {
                                    log.lock().unwrap().push(json!({ "connect": auth }));
                                    let _ = tx.send(Message::Binary(socketio::encode_msgpack(&Packet::Connect(json!({ "sid": "s1" }))).into())).await;
                                    // An Engine.IO ping the client must answer.
                                    let _ = tx.send(Message::Text("2".into())).await;
                                }
                                Some(Packet::Event { id, data }) => {
                                    let name = data[0].as_str().unwrap_or("").to_string();
                                    log.lock().unwrap().push(json!({ "event": name, "payload": data.get(1) }));
                                    let answer = if name == "com.claw.im.subscribeSessions" {
                                        json!({ "result": true, "data": { "sessions": [
                                            { "sessionId": "session_a", "cursor": 3, "events": [] },
                                            { "sessionId": "session_b", "cursor": 1, "events": [] },
                                        ]}})
                                    } else {
                                        json!({ "result": true })
                                    };
                                    if let Some(id) = id {
                                        let ack = Packet::Ack { id, data: vec![answer] };
                                        let _ = tx.send(Message::Binary(socketio::encode_msgpack(&ack).into())).await;
                                    }
                                }
                                other => {
                                    log.lock().unwrap().push(json!({ "other": format!("{other:?}") }));
                                }
                            }
                        }
                        p = push_rx.recv() => {
                            let Some(p) = p else { return };
                            let _ = tx.send(Message::Binary(socketio::encode_msgpack(&p).into())).await;
                        }
                    }
                }
            });
        }
    });
    (port, push_tx)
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
    log.iter().filter(|r| r["path"].as_str().is_some_and(|p| p.ends_with("/send"))).cloned().collect()
}

fn event(name: &str, payload: Value) -> Packet {
    Packet::Event { id: None, data: vec![json!(name), payload] }
}

fn message(id: &str, author: &str, content: &str, extra: Value) -> Value {
    let mut p = json!({ "messageId": id, "author": author, "content": content, "authorInfo": { "nickname": "Alice" } });
    for (k, v) in extra.as_object().unwrap() {
        p[k] = v.clone();
    }
    json!({ "type": "message.add", "payload": p })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mochat_end_to_end() {
    let root = std::env::temp_dir().join(format!("punibot-mochat-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(root.join("workspace")).unwrap();
    let home = root.join("home");
    std::env::set_var("PUNIBOT_HOME", &home);
    let (api_log, ws_log, llm_log): (Log, Log, Log) = Default::default();
    let api_port = fake_api(api_log.clone()).await;
    let (ws_port, push) = fake_socket(ws_log.clone()).await;

    let mut cfg = Config::default();
    cfg.agents.defaults.workspace = root.join("workspace").to_string_lossy().to_string();
    cfg.agents.defaults.model = "fake-model".into();
    cfg.agents.defaults.provider = "custom".into();
    cfg.providers.insert("custom".into(), ProviderConfig { api_base: Some(fake_llm("done", llm_log.clone()).await), api_key: Some("k".into()), ..Default::default() });
    let section = json!({
        "enabled": true, "clawToken": "claw-secret", "agentUserId": "bot1",
        "baseUrl": format!("http://127.0.0.1:{api_port}"), "socketUrl": format!("http://127.0.0.1:{ws_port}"),
        "sessions": ["session_a", "session_b"], "panels": ["p1"], "allowFrom": ["u1"],
        "groups": { "g1": { "requireMention": true } }, "replyDelayMode": "off",
    });
    cfg.channels.insert("mochat".into(), section.clone());
    let state = AppState::new(cfg.clone(), DbStore::open(&root.join("s.sqlite3")).unwrap());
    channels::register_driver(Arc::new(punibot_channels::mochat::Factory));

    let ctx = channels::ChannelContext::new(state.clone(), "mochat", section.as_object().unwrap().clone(), &cfg);
    assert_eq!(channels::ChannelFactory::verify(&punibot_channels::mochat::Factory, &ctx).await.unwrap(), "Mochat: 0 sessions");

    state.channels.sync_channel(&state, &cfg, "mochat").await;
    for _ in 0..200 {
        if state.channels.status("mochat").await.state == ChannelState::Running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let st = state.channels.status("mochat").await;
    assert_eq!((st.state, st.detail.as_deref()), (ChannelState::Running, Some("Mochat (socket.io)")), "{st:?}");

    // Handshake: Engine.IO v4 over WebSocket, token in the connect packet,
    // sessions and panels subscribed, ping answered.
    let log = wait_for(&ws_log, "pong", |l| l.iter().any(|r| r["text"] == "3")).await;
    let uri = log[0]["uri"].as_str().unwrap();
    assert!(uri.starts_with("/socket.io/") && uri.contains("EIO=4") && uri.contains("transport=websocket"), "{uri}");
    assert!(log.iter().any(|r| r["connect"] == json!({ "token": "claw-secret" })));
    let sub = log.iter().find(|r| r["event"] == "com.claw.im.subscribeSessions").unwrap();
    assert_eq!(sub["payload"]["sessionIds"], json!(["session_a", "session_b"]));
    assert!(log.iter().any(|r| r["event"] == "com.claw.im.subscribePanels" && r["payload"]["panelIds"] == json!(["p1"])));
    assert!(api_log.lock().unwrap().iter().all(|r| r["token"] == "claw-secret"));

    // An allowed user in a session gets the answer there.
    let ev = json!({ "sessionId": "session_a", "cursor": 4, "events": [ { "seq": 4, "type": "message.add", "payload": message("m1", "u1", "hello", json!({}))["payload"] } ] });
    push.send(event("claw.session.events", ev)).unwrap();
    let log = wait_for(&api_log, "session answer", |l| !sends(l).is_empty()).await;
    assert_eq!(sends(&log)[0]["path"], "/api/claw/sessions/send");
    assert_eq!(sends(&log)[0]["body"], json!({ "sessionId": "session_a", "content": "done" }));
    assert!(llm_log.lock().unwrap()[0]["messages"].to_string().contains("hello"));

    // An unknown user in a direct session gets the pairing code, no turn.
    let llm_calls = llm_log.lock().unwrap().len();
    push.send(event("claw.session.events", json!({ "sessionId": "session_b", "events": [ message("m2", "u9", "who?", json!({})) ] }))).unwrap();
    let log = wait_for(&api_log, "pairing reply", |l| sends(l).len() >= 2).await;
    let pairing = &sends(&log)[1];
    assert_eq!(pairing["body"]["sessionId"], "session_b");
    assert!(pairing["body"]["content"].as_str().unwrap().contains("pairing code"), "{pairing}");

    // Panel with requireMention: chatter is ignored, a stranger's mention
    // too; the allowed user's mention is answered in the panel.
    let g = json!({ "groupId": "g1" });
    push.send(event("claw.panel.events", json!({ "sessionId": "p1", "events": [ message("m3", "u1", "just chatting", g.clone()) ] }))).unwrap();
    push.send(event("claw.panel.events", json!({ "sessionId": "p1", "events": [ message("m4", "u9", "hey @bot1", g.clone()) ] }))).unwrap();
    push.send(event("claw.panel.events", json!({ "sessionId": "p1", "events": [ message("m5", "u1", "hey @bot1", g.clone()) ] }))).unwrap();
    // The same message again (another notification) is not answered twice.
    push.send(event("notify:chat.message.add", json!({ "_id": "m5", "author": "u1", "content": "hey @bot1", "groupId": "g1", "converseId": "p1" }))).unwrap();
    let log = wait_for(&api_log, "panel answer", |l| sends(l).len() >= 3).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let panel_sends: Vec<Value> = sends(&api_log.lock().unwrap()).into_iter().filter(|s| s["path"] == "/api/claw/groups/panels/send").collect();
    assert_eq!(panel_sends.len(), 1, "{log:#?}");
    assert_eq!(panel_sends[0]["body"], json!({ "panelId": "p1", "content": "done", "groupId": "g1" }));
    assert_eq!(llm_log.lock().unwrap().len(), llm_calls + 1);
    let prompt = llm_log.lock().unwrap().last().unwrap()["messages"].to_string();
    assert!(prompt.contains("hey @bot1") && !prompt.contains("just chatting"), "{prompt}");

    // The message tool reaches the panel through the stored target.
    channels::send_outbound(&state, "mochat", "p1", "ping", &[], &[]).await.unwrap();
    let last = sends(&api_log.lock().unwrap()).last().cloned().unwrap();
    assert_eq!(last["body"], json!({ "panelId": "p1", "content": "ping", "groupId": "g1" }));

    // It takes no files: the words go alone, without a path of this PC, and
    // whoever sent them hears it.
    let file = [std::path::PathBuf::from("C:/secret place/report.pdf")];
    let e = channels::send_outbound(&state, "mochat", "p1", "the report", &file, &[]).await.unwrap_err();
    assert_eq!(e, "The message went out, but without report.pdf (PUNI cannot send files to Mochat)");
    let sent = sends(&api_log.lock().unwrap());
    assert_eq!(sent.last().unwrap()["body"]["content"], "the report");
    let e = channels::send_outbound(&state, "mochat", "p1", " ", &file, &[]).await.unwrap_err();
    assert!(e.starts_with("Nothing was sent: report.pdf ("), "{e}");
    assert_eq!(sends(&api_log.lock().unwrap()).len(), sent.len());

    // Nor has it buttons: they are there to be read.
    let choices = [vec!["Plan A".to_string(), "Plan B".to_string()], vec!["Neither".to_string()]];
    for (text, shown) in [("Which plan?", "Which plan?\n[Plan A] [Plan B]\n[Neither]"), ("", "[Plan A] [Plan B]\n[Neither]")] {
        channels::send_outbound(&state, "mochat", "session_a", text, &[], &choices).await.unwrap();
        assert_eq!(sends(&api_log.lock().unwrap()).last().unwrap()["body"], json!({ "sessionId": "session_a", "content": shown }));
    }

    // What several people write in a panel goes to the model in one go, each line with
    // the name of who wrote it, and none in front of them all. One message has its own.
    let mut waits = section.clone();
    for (k, v) in [("replyDelayMode", json!("non-mention")), ("allowFrom", json!(["u1", "u2"]))] {
        waits[k] = v;
    }
    cfg.channels.insert("mochat".into(), waits);
    state.channels.sync_channel(&state, &cfg, "mochat").await;
    for _ in 0..200 {
        if state.channels.status("mochat").await.state == ChannelState::Running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let said = |id: &str, who: &str, name: &str, words: &str| {
        let payload = message(id, who, words, json!({ "groupId": "g2", "authorInfo": { "nickname": name } }));
        push.send(event("claw.panel.events", json!({ "sessionId": "p1", "events": [payload] }))).unwrap();
    };
    said("m10", "u1", "Alice", "Giá áo thun?");
    said("m11", "u2", "Bình", "Còn size M không?");
    said("m12", "u1", "Alice", "trả lời giúp @bot1");
    let read = |l: &[Value], words: &str| l.iter().flat_map(|r| r["messages"].as_array().cloned().unwrap_or_default()).map(|m| m.to_string()).find(|m| m.contains(words));
    let log = wait_for(&llm_log, "the three messages", |l| read(l, "trả lời giúp").is_some()).await;
    let three = read(&log, "trả lời giúp").unwrap();
    assert!(three.contains(r"Alice: Giá áo thun?\nBình: Còn size M không?\nAlice: trả lời giúp @bot1") && !three.contains("[from "), "{three}");
    said("m13", "u2", "Bình", "còn giao hàng @bot1?");
    let log = wait_for(&llm_log, "the single message", |l| read(l, "còn giao hàng").is_some()).await;
    assert!(read(&log, "còn giao hàng").unwrap().contains("[from Bình] còn giao hàng @bot1?"));

    // Session cursors are saved.
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(home.join("mochat").join("session_cursors.json")).unwrap()).unwrap();
    assert_eq!(saved["cursors"]["session_a"], 4);

    // The socket cannot be reached: HTTP workers watch the sessions.
    state.channels.stop_all().await;
    let mut section = section;
    section["socketUrl"] = json!("http://127.0.0.1:1");
    cfg.channels.insert("mochat".into(), section.clone());
    state.channels.sync_channel(&state, &cfg, "mochat").await;
    let log = wait_for(&api_log, "answer via HTTP polling", |l| sends(l).iter().filter(|s| s["body"]["sessionId"] == "session_a").count() >= 4).await;
    assert!(log.iter().any(|r| r["path"] == "/api/claw/sessions/watch" && r["body"]["timeoutMs"] == 25000));
    assert_eq!(state.channels.status("mochat").await.detail.as_deref(), Some("Mochat (HTTP polling)"));

    // It has read on where it had stopped. Switched off by the owner it forgets that:
    // what was written until it is on again is not answered.
    let cursors = home.join("mochat").join("session_cursors.json");
    for on in [false, true] {
        assert_eq!(cursors.exists(), !on, "before it is switched {on}");
        section["enabled"] = json!(on);
        cfg.channels.insert("mochat".into(), section.clone());
        state.channels.sync_channel(&state, &cfg, "mochat").await;
    }
    wait_for(&api_log, "a look behind what was written", |l| l.iter().any(|r| r["path"] == "/api/claw/sessions/watch" && r["body"]["cursor"] == 9)).await;
    assert!(!llm_log.lock().unwrap().iter().any(|p| p.to_string().contains("while it was off")));

    state.channels.stop_all().await;
    let _ = std::fs::remove_dir_all(root);
}
