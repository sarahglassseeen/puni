//! The Mattermost driver against a fake Mattermost server (REST + WebSocket
//! on one port) and a fake OpenAI server.

use futures_util::{SinkExt, StreamExt};
use punibot_core::channels::{register_driver, ChannelState};
use punibot_core::config::{Config, ProviderConfig};
use punibot_core::db::DbStore;
use punibot_core::state::AppState;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tokio_tungstenite::tungstenite::Message;

static HOME: Once = Once::new();

fn init_home() {
    HOME.call_once(|| {
        let dir = std::env::temp_dir().join(format!("punibot-mm-home-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("PUNIBOT_HOME", &dir);
        register_driver(Arc::new(punibot_channels::mattermost::Factory));
    });
}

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
            return Some((method, path, buf[pos + 4..].to_vec()));
        }
    }
}

async fn respond(sock: &mut TcpStream, status: u16, body: &str) {
    let head = format!("HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
    let _ = sock.write_all(format!("{head}{body}").as_bytes()).await;
    let _ = sock.shutdown().await;
}

/// The fake OpenAI server: every request gets the answer "pong".
async fn fake_openai() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                if read_request(&mut sock).await.is_none() {
                    return;
                }
                let mut body = String::new();
                for c in [
                    json!({"choices": [{"delta": {"content": "pong"}}]}),
                    json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}),
                    json!({"choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 2}}),
                ] {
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

#[derive(Clone)]
struct FakeMm {
    base: String,
    /// (method, path, JSON body)
    log: Arc<Mutex<Vec<(String, String, Value)>>>,
    events: broadcast::Sender<String>,
}

impl FakeMm {
    fn requests(&self, method: &str, prefix: &str) -> Vec<(String, Value)> {
        self.log.lock().unwrap().iter().filter(|(m, p, _)| m == method && p.starts_with(prefix)).map(|(_, p, b)| (p.clone(), b.clone())).collect()
    }
    fn posts(&self) -> Vec<Value> {
        self.requests("POST", "/api/v4/posts").into_iter().map(|(_, b)| b).collect()
    }
    /// Send a `posted` event to every connected websocket.
    fn post(&self, channel_type: &str, channel_id: &str, user_id: &str, post_id: &str, message: &str) {
        let post = json!({ "id": post_id, "user_id": user_id, "channel_id": channel_id, "message": message, "root_id": "" });
        let ev = json!({ "event": "posted", "seq": 5, "data": { "channel_type": channel_type, "post": post.to_string() }, "broadcast": { "team_id": "" } });
        let _ = self.events.send(ev.to_string());
    }
}

async fn fake_mattermost() -> FakeMm {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (events, _) = broadcast::channel(64);
    let fake = FakeMm { base: format!("http://{addr}"), log: Default::default(), events };
    let f = fake.clone();
    tokio::spawn(async move {
        let mut next_id = 0;
        while let Ok((mut sock, _)) = listener.accept().await {
            // Websocket upgrade or plain REST call?
            let mut peek = [0u8; 64];
            let n = sock.peek(&mut peek).await.unwrap_or(0);
            if String::from_utf8_lossy(&peek[..n]).contains("/api/v4/websocket") {
                let mut rx = f.events.subscribe();
                tokio::spawn(async move {
                    let Ok(ws) = tokio_tungstenite::accept_async(sock).await else { return };
                    let (mut tx, mut inc) = ws.split();
                    let hello = json!({ "event": "hello", "seq": 0, "data": { "connection_id": "conn1", "server_version": "9" } });
                    let _ = tx.send(Message::text(hello.to_string())).await;
                    loop {
                        tokio::select! {
                            ev = rx.recv() => match ev {
                                Ok(ev) => { if tx.send(Message::text(ev)).await.is_err() { break } }
                                Err(_) => break,
                            },
                            m = inc.next() => match m {
                                Some(Ok(Message::Text(t))) if t.as_str().contains("authentication_challenge") => {
                                    let _ = tx.send(Message::text(json!({ "status": "OK", "seq_reply": 1 }).to_string())).await;
                                }
                                Some(Ok(_)) => {}
                                _ => break,
                            },
                        }
                    }
                });
                continue;
            }
            next_id += 1;
            let id = next_id;
            let f = f.clone();
            tokio::spawn(async move {
                let Some((method, path, body)) = read_request(&mut sock).await else { return };
                let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                f.log.lock().unwrap().push((method.clone(), path.clone(), body));
                let reply = match (method.as_str(), path.as_str()) {
                    ("GET", "/api/v4/users/me") => json!({ "id": "bot1", "username": "punibot" }),
                    ("GET", p) if p.starts_with("/api/v4/users/") => {
                        let uid = p.trim_start_matches("/api/v4/users/");
                        let name = uid.trim_start_matches("u_");
                        json!({ "id": uid, "username": name, "email": format!("{name}@example.com") })
                    }
                    ("POST", "/api/v4/posts") => json!({ "id": format!("out{id}") }),
                    ("PUT", _) | ("POST", "/api/v4/reactions") | ("DELETE", _) => json!({ "status": "OK" }),
                    _ => return respond(&mut sock, 404, "{\"message\":\"not found\"}").await,
                };
                respond(&mut sock, 200, &reply.to_string()).await;
            });
        }
    });
    fake
}

/// Who is approved stands in one file of the data folder: tests that change it
/// take turns.
static PAIRING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn start(section: Value) -> (Arc<AppState>, FakeMm) {
    init_home();
    let fake = fake_mattermost().await;
    let api = fake_openai().await;
    let root = std::env::temp_dir().join(format!("punibot-mm-{}", uuid::Uuid::new_v4().simple()));
    let ws = root.join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let mut cfg = Config::default();
    cfg.agents.defaults.workspace = ws.to_string_lossy().to_string();
    cfg.agents.defaults.model = "fake-model".into();
    cfg.agents.defaults.provider = "custom".into();
    cfg.providers.insert("custom".into(), ProviderConfig { api_base: Some(api), api_key: Some("test".into()), ..Default::default() });
    let mut section = section;
    section["enabled"] = json!(true);
    section["serverUrl"] = json!(fake.base);
    section["token"] = json!("secret-token");
    cfg.channels.insert("mattermost".into(), section);
    let db = DbStore::open(&root.join("sessions.sqlite3")).unwrap();
    let state = AppState::new(cfg.clone(), db);
    state.channels.sync_channel(&state, &cfg, "mattermost").await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let st = state.channels.status("mattermost").await;
        if st.state == ChannelState::Running {
            assert_eq!(st.detail.as_deref(), Some("bot @punibot"));
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "channel did not connect: {st:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    (state, fake)
}

/// Wait until `pred` holds for the fake's log.
async fn wait_for<T>(what: &str, mut pred: impl FnMut() -> Option<T>) -> T {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(v) = pred() {
            return v;
        }
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn allowed_dm_gets_a_reply_and_reactions() {
    let (_state, fake) = start(json!({ "allowFrom": ["u_ok"], "streaming": false })).await;
    fake.post("D", "dm1", "u_ok", "p1", "hello");
    let reply = wait_for("reply", || fake.posts().into_iter().find(|p| p["channel_id"] == "dm1")).await;
    assert_eq!(reply["message"], "pong");
    assert!(reply.get("root_id").is_none(), "DM replies are not threaded: {reply}");
    wait_for("eyes reaction", || fake.requests("POST", "/api/v4/reactions").into_iter().find(|(_, b)| b["emoji_name"] == "eyes" && b["post_id"] == "p1")).await;
    wait_for("done reaction", || fake.requests("POST", "/api/v4/reactions").into_iter().find(|(_, b)| b["emoji_name"] == "white_check_mark")).await;
    wait_for("eyes removed", || fake.requests("DELETE", "/api/v4/users/bot1/posts/p1/reactions/eyes").into_iter().next()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_dm_sender_gets_a_pairing_code() {
    let _turn = PAIRING.lock().await;
    let (_state, fake) = start(json!({ "allowFrom": ["u_ok"] })).await;
    fake.post("D", "dm2", "u_stranger", "p2", "hi there");
    let reply = wait_for("pairing reply", || fake.posts().into_iter().find(|p| p["channel_id"] == "dm2")).await;
    assert!(reply["message"].as_str().unwrap().contains("pairing code"), "{reply}");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(fake.posts().iter().filter(|p| p["channel_id"] == "dm2").count(), 1, "no agent answer for a stranger");
}

/// A channel on the allowlist is let in as a whole, a person by his username.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_person_the_owner_named_approves_codes() {
    let _turn = PAIRING.lock().await;
    punibot_core::island::set_lang("en");
    init_home();
    let code = punibot_core::pairing::generate_or_get_code("mattermost", "u_mate");
    let approve = format!("/pairing approve {code}");
    let (_state, fake) = start(json!({ "allowFrom": ["*", "@Boss"], "allowFromMatchMode": "username", "groupPolicy": "allowlist", "groupAllowFrom": ["team"] })).await;
    let answer = |channel: &'static str| {
        let fake = fake.clone();
        move || fake.posts().into_iter().find(|p| p["channel_id"] == channel).map(|p| p["message"].as_str().unwrap_or("").to_string())
    };

    fake.post("O", "team", "u_mate", "p10", &approve);
    let refused = wait_for("the answer in the channel", answer("team")).await;
    assert!(refused.contains("PUNI app") && !refused.contains(&code), "{refused}");
    // In private `*` lets him in, but that is no reason to trust him.
    fake.post("D", "dm10", "u_mate", "p11", &approve);
    assert_eq!(wait_for("the answer in private", answer("dm10")).await, refused);
    assert!(!punibot_core::pairing::is_approved("mattermost", "u_mate"));

    fake.post("D", "dm11", "u_boss", "p12", &approve);
    assert!(wait_for("the approval", answer("dm11")).await.contains("approved"));
    assert!(punibot_core::pairing::is_approved("mattermost", "u_mate"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn channel_post_needs_a_mention_and_reply_goes_to_the_thread() {
    let (_state, fake) = start(json!({ "allowFrom": ["u_ok"], "streaming": false })).await;
    fake.post("O", "town", "u_ok", "p3", "hello everyone");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(fake.posts().is_empty(), "answered without a mention: {:?}", fake.posts());
    fake.post("O", "town", "u_ok", "p4", "@punibot ping");
    let reply = wait_for("threaded reply", || fake.posts().into_iter().find(|p| p["channel_id"] == "town")).await;
    assert_eq!(reply["message"], "pong");
    assert_eq!(reply["root_id"], "p4");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn username_match_mode_and_streaming_by_edit() {
    let (_state, fake) = start(json!({ "allowFrom": ["alice"], "allowFromMatchMode": "username", "streaming": true })).await;
    fake.post("D", "dm3", "u_alice", "p5", "hello");
    // The streamed post ends up as "pong" (created, maybe edited).
    wait_for("streamed post", || {
        let log = fake.log.lock().unwrap().clone();
        let mut current: Option<String> = None;
        let created: Vec<String> = log.iter().filter(|(m, p, b)| m == "POST" && p == "/api/v4/posts" && b["channel_id"] == "dm3").map(|(_, _, b)| b["message"].as_str().unwrap_or("").to_string()).collect();
        if let Some(first) = created.first() {
            current = Some(first.clone());
        }
        for (m, p, b) in &log {
            if m == "PUT" && p.ends_with("/patch") {
                current = b["message"].as_str().map(str::to_string);
            }
        }
        current.filter(|c| c == "pong")
    })
    .await;
    // The user lookup for the match went to /users/u_alice.
    assert!(!fake.requests("GET", "/api/v4/users/u_alice").is_empty());
}
