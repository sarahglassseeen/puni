//! The Matrix driver against a fake homeserver (`/sync`, send, typing,
//! join, login) and a fake OpenAI server.

use punibot_core::channels::{register_driver, ChannelContext, ChannelFactory, ChannelState};
use punibot_core::config::{Config, ProviderConfig};
use punibot_core::db::DbStore;
use punibot_core::state::AppState;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

static HOME: Once = Once::new();

fn init_home() {
    HOME.call_once(|| {
        let dir = std::env::temp_dir().join(format!("punibot-mx-home-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("PUNIBOT_HOME", &dir);
        register_driver(Arc::new(punibot_channels::matrix::Factory));
    });
}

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
                    json!({"choices": [{"delta": {"content": "**pong**"}}]}),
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

fn member(user: &str, membership: &str) -> Value {
    json!({ "type": "m.room.member", "state_key": user, "sender": user, "content": { "membership": membership, "displayname": user.trim_start_matches('@').split(':').next() } })
}

#[derive(Clone)]
struct FakeHs {
    base: String,
    bot: String,
    /// (method, decoded path, JSON body)
    log: Arc<Mutex<Vec<(String, String, Value)>>>,
    /// (room, event) delivered by the next /sync
    pending: Arc<Mutex<VecDeque<(String, Value)>>>,
}

impl FakeHs {
    fn requests(&self, method: &str, prefix: &str) -> Vec<(String, Value)> {
        self.log.lock().unwrap().iter().filter(|(m, p, _)| m == method && p.starts_with(prefix)).map(|(_, p, b)| (p.clone(), b.clone())).collect()
    }
    /// Messages the bot sent to `room`.
    fn sent(&self, room: &str) -> Vec<Value> {
        self.requests("PUT", &format!("/_matrix/client/v3/rooms/{room}/send/")).into_iter().map(|(_, b)| b).collect()
    }
    fn message(&self, room: &str, sender: &str, event_id: &str, content: Value) {
        let ev = json!({
            "type": "m.room.message", "sender": sender, "event_id": event_id,
            "origin_server_ts": chrono::Utc::now().timestamp_millis(), "content": content,
        });
        self.pending.lock().unwrap().push_back((room.to_string(), ev));
    }
}

async fn fake_homeserver(bot: &str) -> FakeHs {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let fake = FakeHs { base: format!("http://{addr}"), bot: bot.to_string(), log: Default::default(), pending: Default::default() };
    let f = fake.clone();
    tokio::spawn(async move {
        let mut n = 0;
        while let Ok((mut sock, _)) = listener.accept().await {
            n += 1;
            let id = n;
            let f = f.clone();
            tokio::spawn(async move {
                let Some((method, full, body)) = read_request(&mut sock).await else { return };
                let (raw_path, query) = full.split_once('?').unwrap_or((&full, ""));
                let path = urlencoding::decode(raw_path).map(|p| p.to_string()).unwrap_or_default();
                let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                f.log.lock().unwrap().push((method.clone(), path.clone(), body));
                let bot = f.bot.clone();
                let reply = match (method.as_str(), path.as_str()) {
                    ("GET", "/_matrix/client/v3/sync") if !query.contains("since=") => json!({
                        "next_batch": "s0",
                        "rooms": {
                            "join": {
                                "!dm:x": { "state": { "events": [member(&bot, "join"), member("@alice:x", "join")] },
                                           "timeline": { "events": [{ "type": "m.room.message", "sender": "@alice:x", "event_id": "$old", "origin_server_ts": 1, "content": { "msgtype": "m.text", "body": "old history" } }] } },
                                "!dm2:x": { "state": { "events": [member(&bot, "join"), member("@mallory:x", "join")] } },
                                "!grp:x": { "state": { "events": [member(&bot, "join"), member("@alice:x", "join"), member("@bob:x", "join")] } },
                            },
                            "invite": {
                                "!inv:x": { "invite_state": { "events": [{ "type": "m.room.member", "state_key": bot, "sender": "@alice:x", "content": { "membership": "invite" } }] } },
                                "!inv2:x": { "invite_state": { "events": [{ "type": "m.room.member", "state_key": bot, "sender": "@eve:x", "content": { "membership": "invite" } }] } },
                            },
                        },
                    }),
                    ("GET", "/_matrix/client/v3/sync") => {
                        // Long poll: wait a little for queued events.
                        let mut events = Vec::new();
                        for _ in 0..10 {
                            events.extend(f.pending.lock().unwrap().drain(..));
                            if !events.is_empty() {
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(30)).await;
                        }
                        let mut join = serde_json::Map::new();
                        for (room, ev) in events {
                            join.entry(room).or_insert_with(|| json!({ "timeline": { "events": [] } }))["timeline"]["events"].as_array_mut().unwrap().push(ev);
                        }
                        json!({ "next_batch": format!("s{id}"), "rooms": { "join": join } })
                    }
                    ("PUT", p) if p.contains("/send/") => json!({ "event_id": format!("$out{id}") }),
                    ("PUT", _) | ("POST", _) if path.starts_with("/_matrix/client/v3/join/") => json!({ "room_id": path.trim_start_matches("/_matrix/client/v3/join/") }),
                    ("PUT", _) => json!({}),
                    ("POST", "/_matrix/client/v3/login") => json!({ "access_token": "tok-login", "device_id": "DEVLOGIN", "user_id": bot }),
                    ("GET", "/_matrix/client/v3/account/whoami") => json!({ "user_id": bot, "device_id": "DEVLOGIN" }),
                    ("GET", p) if p.starts_with("/_matrix/client/v3/profile/") => json!({ "displayname": "Puni" }),
                    ("GET", "/_matrix/client/v1/media/config") => json!({ "m.upload.size": 1_000_000 }),
                    _ => return respond(&mut sock, 404, "{\"errcode\":\"M_UNRECOGNIZED\",\"error\":\"nope\"}").await,
                };
                respond(&mut sock, 200, &reply.to_string()).await;
            });
        }
    });
    fake
}

fn base_config(api: &str) -> Config {
    let root = std::env::temp_dir().join(format!("punibot-mx-{}", uuid::Uuid::new_v4().simple()));
    let ws = root.join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let mut cfg = Config::default();
    cfg.agents.defaults.workspace = ws.to_string_lossy().to_string();
    cfg.agents.defaults.model = "fake-model".into();
    cfg.agents.defaults.provider = "custom".into();
    cfg.providers.insert("custom".into(), ProviderConfig { api_base: Some(api.to_string()), api_key: Some("test".into()), ..Default::default() });
    cfg
}

async fn start(bot: &str, section: Value) -> (Arc<AppState>, FakeHs) {
    init_home();
    let fake = fake_homeserver(bot).await;
    let mut cfg = base_config(&fake_openai().await);
    let mut section = section;
    section["enabled"] = json!(true);
    section["homeserver"] = json!(fake.base);
    section["userId"] = json!(bot);
    section["accessToken"] = json!("tok");
    section["deviceId"] = json!("DEV");
    cfg.channels.insert("matrix".into(), section);
    let root = std::env::temp_dir().join(format!("punibot-mx-db-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&root).unwrap();
    let state = AppState::new(cfg.clone(), DbStore::open(&root.join("sessions.sqlite3")).unwrap());
    state.channels.sync_channel(&state, &cfg, "matrix").await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let st = state.channels.status("matrix").await;
        if st.state == ChannelState::Running {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "channel did not connect: {st:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    (state, fake)
}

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
async fn allowed_dm_gets_a_formatted_reply() {
    let (_state, fake) = start("@bot1:x", json!({ "allowFrom": ["@alice:x"] })).await;
    // Invites: joined for an allowed inviter only.
    wait_for("join", || fake.requests("POST", "/_matrix/client/v3/join/!inv:x").into_iter().next()).await;
    assert!(fake.requests("POST", "/_matrix/client/v3/join/!inv2:x").is_empty());

    fake.message("!dm:x", "@alice:x", "$in1", json!({ "msgtype": "m.text", "body": "hello" }));
    let reply = wait_for("reply", || fake.sent("!dm:x").into_iter().next()).await;
    assert_eq!(reply["msgtype"], "m.text");
    assert_eq!(reply["body"], "**pong**");
    assert_eq!(reply["format"], "org.matrix.custom.html");
    assert_eq!(reply["formatted_body"], "<p><strong>pong</strong></p>");
    assert_eq!(reply["m.relates_to"]["m.in_reply_to"]["event_id"], "$in1");
    // Typing on, then off; the old history from the first sync was not answered.
    wait_for("typing off", || fake.requests("PUT", "/_matrix/client/v3/rooms/!dm:x/typing/").into_iter().find(|(_, b)| b["typing"] == false)).await;
    assert!(fake.requests("PUT", "/_matrix/client/v3/rooms/!dm:x/typing/").iter().any(|(_, b)| b["typing"] == true));
    assert_eq!(fake.sent("!dm:x").len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_dm_sender_gets_a_pairing_code() {
    let (_state, fake) = start("@bot2:x", json!({ "allowFrom": ["@alice:x"] })).await;
    fake.message("!dm2:x", "@mallory:x", "$m1", json!({ "msgtype": "m.text", "body": "let me in" }));
    let reply = wait_for("pairing reply", || fake.sent("!dm2:x").into_iter().next()).await;
    assert!(reply["body"].as_str().unwrap().contains("pairing code"), "{reply}");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(fake.sent("!dm2:x").len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn room_message_without_mention_is_ignored_under_mention_policy() {
    let (_state, fake) = start("@bot3:x", json!({ "allowFrom": ["@alice:x"], "groupPolicy": "mention" })).await;
    fake.message("!grp:x", "@alice:x", "$g1", json!({ "msgtype": "m.text", "body": "hello all" }));
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(fake.sent("!grp:x").is_empty(), "answered without a mention");
    fake.message("!grp:x", "@alice:x", "$g2", json!({ "msgtype": "m.text", "body": "Puni: ping", "m.mentions": { "user_ids": ["@bot3:x"] } }));
    let reply = wait_for("reply to mention", || fake.sent("!grp:x").into_iter().next()).await;
    assert_eq!(reply["m.relates_to"]["m.in_reply_to"]["event_id"], "$g2");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streaming_sends_then_edits() {
    let (_state, fake) = start("@bot4:x", json!({ "allowFrom": ["@alice:x"], "streaming": true })).await;
    fake.message("!dm:x", "@alice:x", "$s1", json!({ "msgtype": "m.text", "body": "hello" }));
    let first = wait_for("streamed message", || fake.sent("!dm:x").into_iter().next()).await;
    // Either shown complete at once, or later edits replace it.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let last = fake.sent("!dm:x").into_iter().last().unwrap();
    let text = last.get("m.new_content").map(|n| n["body"].clone()).unwrap_or(last["body"].clone());
    assert_eq!(text, "**pong**", "{first} / {last}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn password_login_is_saved_and_reused() {
    init_home();
    let fake = fake_homeserver("@bot5:x").await;
    let cfg = base_config("http://127.0.0.1:9/v1");
    let state = AppState::new(cfg.clone(), DbStore::open(&std::env::temp_dir().join(format!("punibot-mx-{}.sqlite3", uuid::Uuid::new_v4().simple()))).unwrap());
    let section = json!({ "enabled": true, "homeserver": fake.base, "userId": "@bot5:x", "password": "pw" });
    let ctx = ChannelContext::new(state, "matrix", section.as_object().unwrap().clone(), &cfg);
    let f = punibot_channels::matrix::Factory;
    assert_eq!(f.verify(&ctx).await.unwrap(), "user @bot5:x (device DEVLOGIN)");
    assert_eq!(f.verify(&ctx).await.unwrap(), "user @bot5:x (device DEVLOGIN)");
    assert_eq!(fake.requests("POST", "/_matrix/client/v3/login").len(), 1, "the saved session was not reused");
    let saved = std::fs::read_to_string(punibot_core::config::data_dir().join("matrix").join("_bot5_x.json")).unwrap();
    assert!(saved.contains("tok-login") && saved.contains("DEVLOGIN"), "{saved}");
    // Missing credentials are a config error.
    let bad = json!({ "homeserver": fake.base, "userId": "@bot5:x", "accessToken": "t" });
    let ctx = ChannelContext::new(ctx.state.clone(), "matrix", bad.as_object().unwrap().clone(), &cfg);
    assert_eq!(f.create(ctx).err().unwrap(), "A device ID is required with an access token.");
}
