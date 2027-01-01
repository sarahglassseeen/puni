//! The Matrix driver against a fake homeserver (`/sync`, send, typing,
//! join, login) and a fake OpenAI server.

use punibot_core::channels::{register_driver, ChannelContext, ChannelFactory, ChannelState};
use punibot_core::config::{Config, ProviderConfig};
use punibot_core::db::DbStore;
use punibot_core::state::AppState;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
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
    /// Somebody has signed the bot out: /sync is refused until it has signed in
    /// again, and its next tries get these answers.
    signed_out: Arc<Mutex<Option<VecDeque<u16>>>>,
    /// As long as this is set nobody gets the file `mxc://x/slow`.
    holds: Arc<AtomicBool>,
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

/// The rooms the bot is in, with who is there.
fn joined(bot: &str) -> serde_json::Map<String, Value> {
    let room = |others: &[&str]| {
        let members: Vec<Value> = std::iter::once(bot).chain(others.iter().copied()).map(|u| member(u, "join")).collect();
        json!({ "state": { "events": members }, "timeline": { "events": [] } })
    };
    [("!dm:x", room(&["@alice:x"])), ("!dm2:x", room(&["@mallory:x"])), ("!grp:x", room(&["@alice:x", "@bob:x"]))].map(|(id, r)| (id.to_string(), r)).into_iter().collect()
}

async fn fake_homeserver(bot: &str) -> FakeHs {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let fake = FakeHs { base: format!("http://{addr}"), bot: bot.to_string(), log: Default::default(), pending: Default::default(), signed_out: Default::default(), holds: Default::default() };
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
                // What ends so is taken only when it comes again under the same number.
                let unsure = body["body"].as_str().is_some_and(|b| b.ends_with("THE END")) && !f.log.lock().unwrap().iter().any(|(_, p, _)| *p == path);
                f.log.lock().unwrap().push((method.clone(), path.clone(), body));
                if unsure {
                    return respond(&mut sock, 502, "{}").await;
                }
                let refused = {
                    let mut out = f.signed_out.lock().unwrap();
                    let answer = match path.as_str() {
                        "/_matrix/client/v3/sync" => out.as_ref().map(|_| 401),
                        "/_matrix/client/v3/login" => out.as_mut().and_then(|next| next.pop_front()),
                        _ => None,
                    };
                    if path == "/_matrix/client/v3/login" && answer.is_none() {
                        *out = None;
                    }
                    answer
                };
                if let Some(status) = refused {
                    return respond(&mut sock, status, "{}").await;
                }
                let bot = f.bot.clone();
                let reply = match (method.as_str(), path.as_str()) {
                    ("GET", "/_matrix/client/v3/sync") if !query.contains("since=") => {
                        let mut join = joined(&bot);
                        join["!dm:x"]["timeline"]["events"] = json!([{ "type": "m.room.message", "sender": "@alice:x", "event_id": "$old", "origin_server_ts": 1, "content": { "msgtype": "m.text", "body": "old history" } }]);
                        json!({
                            "next_batch": "s0",
                            "rooms": {
                                "join": join,
                                "invite": {
                                    "!inv:x": { "invite_state": { "events": [{ "type": "m.room.member", "state_key": bot, "sender": "@alice:x", "content": { "membership": "invite" } }] } },
                                    "!inv2:x": { "invite_state": { "events": [{ "type": "m.room.member", "state_key": bot, "sender": "@eve:x", "content": { "membership": "invite" } }] } },
                                },
                            },
                        })
                    }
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
                        let mut join = if query.contains("full_state=true") { joined(&bot) } else { serde_json::Map::new() };
                        for (room, ev) in events {
                            join.entry(room).or_insert_with(|| json!({ "timeline": { "events": [] } }))["timeline"]["events"].as_array_mut().unwrap().push(ev);
                        }
                        json!({ "next_batch": format!("s{id}"), "rooms": { "join": join } })
                    }
                    ("PUT", p) if p.contains("/send/") => json!({ "event_id": format!("$out{id}") }),
                    ("PUT", _) | ("POST", _) if path.starts_with("/_matrix/client/v3/join/") => json!({ "room_id": path.trim_start_matches("/_matrix/client/v3/join/") }),
                    ("PUT", _) => json!({}),
                    ("POST", "/_matrix/media/v3/upload") if query.contains("refused") => return respond(&mut sock, 403, "{\"errcode\":\"M_FORBIDDEN\",\"error\":\"not here\"}").await,
                    ("POST", "/_matrix/media/v3/upload") => json!({ "content_uri": "mxc://x/1" }),
                    ("POST", "/_matrix/client/v3/login") => json!({ "access_token": "tok-login", "device_id": "DEVLOGIN", "user_id": bot }),
                    ("GET", "/_matrix/client/v3/account/whoami") => json!({ "user_id": bot, "device_id": "DEVLOGIN" }),
                    ("GET", p) if p.starts_with("/_matrix/client/v3/profile/") => json!({ "displayname": "Puni" }),
                    ("GET", "/_matrix/client/v1/media/config") => json!({ "m.upload.size": 1_000_000 }),
                    ("GET", "/_matrix/client/v1/media/download/x/slow") => {
                        while f.holds.load(Ordering::SeqCst) {
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                        json!({ "a": "file" })
                    }
                    ("GET", p) if p.contains("/event/") => json!({ "sender": "@alice:x", "content": { "msgtype": "m.text", "body": "an old message" } }),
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

/// Waits until the channel has given up, and says why it did.
async fn until_failed(state: &AppState) -> String {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let st = state.channels.status("matrix").await;
        if st.state == ChannelState::Failed {
            return st.error.unwrap_or_default();
        }
        assert!(tokio::time::Instant::now() < deadline, "{st:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// What the people of this room have said, as PUNI has it.
fn said(state: &AppState, room: &str) -> String {
    let chat = state.db.lock().unwrap().get_messages(&format!("matrix:{room}")).unwrap();
    chat.into_iter().filter(|m| m.role == "user").map(|m| m.content).collect::<Vec<_>>().join("\n")
}

/// PUNI is closed while a file still loads. That message, and the one behind it, go on
/// to it at the next start, once each; what came in between is left alone as ever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_was_still_loading_is_not_lost() {
    let (state, fake) = start("@bot8:x", json!({ "allowFrom": ["@alice:x"] })).await;
    let file = punibot_core::config::data_dir().join("matrix").join("_bot8_x.json");
    let saved = || serde_json::from_str::<Value>(&std::fs::read_to_string(&file).unwrap_or_default()).unwrap_or(Value::Null);
    fake.holds.store(true, Ordering::SeqCst);
    fake.message("!dm:x", "@alice:x", "$f1", json!({ "msgtype": "m.file", "body": "look at this", "filename": "big.zip", "url": "mxc://x/slow" }));
    fake.message("!dm:x", "@alice:x", "$f2", json!({ "msgtype": "m.text", "body": "what is in it?" }));
    let loads = || fake.requests("GET", "/_matrix/client/v1/media/download/x/slow").len();
    wait_for("the download", || (loads() == 1 && saved()["waiting"].as_array().is_some_and(|w| w.len() == 2)).then_some(())).await;
    state.channels.stop_all().await;
    fake.message("!dm:x", "@alice:x", "$f3", json!({ "msgtype": "m.text", "body": "is nobody there?" }));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(said(&state, "!dm:x").is_empty() && fake.sent("!dm:x").is_empty());

    fake.holds.store(false, Ordering::SeqCst);
    let cfg = state.config.read().await.clone();
    state.channels.sync_channel(&state, &cfg, "matrix").await;
    wait_for("both of them", || said(&state, "!dm:x").contains("what is in it?").then_some(())).await;
    wait_for("nothing to wait", || saved()["waiting"].is_null().then_some(())).await;
    wait_for("an answer", || fake.sent("!dm:x").into_iter().next()).await;
    let words = said(&state, "!dm:x");
    assert!(["look at this", "what is in it?"].iter().all(|w| words.matches(w).count() == 1) && !words.contains("is nobody there?"), "{words}");
    assert_eq!(loads(), 2);
}

/// `/stop` written as an answer to a message is a command all the same. Other words
/// say what they are about.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_may_answer_a_message() {
    let (state, fake) = start("@bot9:x", json!({ "allowFrom": ["@alice:x"] })).await;
    let answers = |words: &str| json!({ "msgtype": "m.text", "body": words, "m.relates_to": { "m.in_reply_to": { "event_id": "$old" } } });
    fake.message("!dm:x", "@alice:x", "$c1", answers("/stop"));
    let reply = wait_for("the reply to /stop", || fake.sent("!dm:x").into_iter().next()).await;
    assert_ne!(reply["body"], "**pong**", "{reply}");
    fake.message("!dm:x", "@alice:x", "$c2", answers("do it again"));
    wait_for("an answer", || fake.sent("!dm:x").into_iter().find(|m| m["body"] == "**pong**")).await;
    let words = said(&state, "!dm:x");
    assert!(words.contains("[Reply to @alice:x: an old message]\ndo it again") && !words.contains("/stop"), "{words}");
}

/// Nobody has signed in here yet, and there is nothing at this address: the owner
/// has mistyped it, and hears so. A server that is only slow is asked again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wrong_address_is_told() {
    init_home();
    let fake = fake_homeserver("@bot10:x").await;
    *fake.signed_out.lock().unwrap() = Some(VecDeque::from([408, 404]));
    let mut cfg = base_config("http://127.0.0.1:9/v1");
    cfg.channels.insert("matrix".into(), json!({ "enabled": true, "homeserver": fake.base, "userId": "@bot10:x", "password": "pw" }));
    let state = AppState::new(cfg.clone(), DbStore::open(&std::env::temp_dir().join(format!("punibot-mx-{}.sqlite3", uuid::Uuid::new_v4().simple()))).unwrap());
    state.channels.sync_channel(&state, &cfg, "matrix").await;
    let why = until_failed(&state).await;
    assert!(why.contains("Matrix login failed: HTTP 404"), "{why}");
    assert_eq!(fake.requests("POST", "/_matrix/client/v3/login").len(), 2);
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

/// A later part that fails is sent again by itself, under the same number: what
/// is there already does not come a second time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_has_arrived_is_not_sent_again() {
    let (state, fake) = start("@bot6:x", json!({ "allowFrom": ["@alice:x"] })).await;
    let dir = std::env::temp_dir().join(format!("punibot-mx-files-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let files = [dir.join("good.txt"), dir.join("refused.txt")];
    for file in &files {
        std::fs::write(file, "one file").unwrap();
    }
    let text = format!("{}THE END", "word ".repeat(1700));
    let e = punibot_core::channels::send_outbound(&state, "matrix", "!dm:x", &text, &files, &[]).await.unwrap_err();
    assert!(e.starts_with("The message went out, but without refused.txt (") && e.contains("not here") && !e.contains("good.txt"), "{e}");
    let sent = fake.requests("PUT", "/_matrix/client/v3/rooms/!dm:x/send/");
    let kinds: Vec<&str> = sent.iter().filter_map(|(_, b)| b["msgtype"].as_str()).collect();
    assert_eq!(kinds, ["m.file", "m.text", "m.text", "m.text"]);
    assert!(sent[2] == sent[3] && sent[1].0 != sent[2].0, "{:?}", sent.iter().map(|(p, _)| p).collect::<Vec<_>>());
    let _ = std::fs::remove_dir_all(dir);
}

/// The owner has ended all sessions, and the server (or a proxy in front of it) is in
/// trouble just when the bot signs in again: it tries once more. Only a refused
/// password ends the channel.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signed_out_it_signs_in_again() {
    let (state, fake) = start("@bot7:x", json!({ "allowFrom": ["@alice:x"], "password": "pw" })).await;
    let logins = || fake.requests("POST", "/_matrix/client/v3/login").len();
    assert_eq!(logins(), 1);
    *fake.signed_out.lock().unwrap() = Some(VecDeque::from([502, 404]));
    wait_for("another sign-in", || (logins() == 4).then_some(())).await;
    fake.message("!dm:x", "@alice:x", "$b1", json!({ "msgtype": "m.text", "body": "hello" }));
    wait_for("reply", || fake.sent("!dm:x").into_iter().next()).await;
    assert_eq!(state.channels.status("matrix").await.state, ChannelState::Running);

    // The password was changed.
    *fake.signed_out.lock().unwrap() = Some(VecDeque::from([403]));
    assert!(until_failed(&state).await.contains("Matrix login failed") && logins() == 5);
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
