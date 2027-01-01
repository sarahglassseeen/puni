//! The Mattermost driver against a fake Mattermost server (REST + WebSocket
//! on one port) and a fake OpenAI server.

use futures_util::{SinkExt, StreamExt};
use punibot_core::channels::{register_driver, ChannelState};
use punibot_core::config::{Config, ProviderConfig};
use punibot_core::db::DbStore;
use punibot_core::state::AppState;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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

/// Set once a request that says "wait for me" may be answered.
static GO: AtomicBool = AtomicBool::new(false);
/// Set once such a request has come.
static ASKED: AtomicBool = AtomicBool::new(false);

/// The fake OpenAI server: every request gets the answer "pong".
async fn fake_openai() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let Some((_, _, asked)) = read_request(&mut sock).await else { return };
                let waits = String::from_utf8_lossy(&asked).contains("wait for me");
                ASKED.fetch_or(waits, Ordering::SeqCst);
                while waits && !GO.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                if String::from_utf8_lossy(&asked).contains("take your time") {
                    tokio::time::sleep(Duration::from_secs(60)).await;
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
    /// Sent to every websocket; "drop" cuts them off.
    events: broadcast::Sender<String>,
    /// Websockets opened so far, and whether each new one is closed at once.
    opened: Arc<AtomicUsize>,
    shut: Arc<AtomicBool>,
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
        self.post_below("", channel_type, channel_id, user_id, post_id, message);
    }
    /// The same in the thread of another post.
    fn post_below(&self, root_id: &str, channel_type: &str, channel_id: &str, user_id: &str, post_id: &str, message: &str) {
        let post = json!({ "id": post_id, "user_id": user_id, "channel_id": channel_id, "message": message, "root_id": root_id });
        let ev = json!({ "event": "posted", "seq": 5, "data": { "channel_type": channel_type, "post": post.to_string() }, "broadcast": { "team_id": "" } });
        let _ = self.events.send(ev.to_string());
    }
}

async fn fake_mattermost() -> FakeMm {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (events, _) = broadcast::channel(64);
    let fake = FakeMm { base: format!("http://{addr}"), log: Default::default(), events, opened: Default::default(), shut: Default::default() };
    let f = fake.clone();
    tokio::spawn(async move {
        let mut next_id = 0;
        while let Ok((mut sock, _)) = listener.accept().await {
            // Websocket upgrade or plain REST call?
            let mut peek = [0u8; 64];
            let n = sock.peek(&mut peek).await.unwrap_or(0);
            let head = String::from_utf8_lossy(&peek[..n]).to_string();
            if head.contains("/api/v4/websocket") {
                let mut rx = f.events.subscribe();
                let shut = f.shut.load(Ordering::SeqCst);
                f.opened.fetch_add(1, Ordering::SeqCst);
                // A session that is taken up again gets no `hello`, and no answer
                // to the challenge: its token came with the request.
                let goes_on = head.contains("connection_id=conn1");
                tokio::spawn(async move {
                    let Ok(ws) = tokio_tungstenite::accept_async(sock).await else { return };
                    if shut {
                        return;
                    }
                    let (mut tx, mut inc) = ws.split();
                    let hello = json!({ "event": "hello", "seq": 0, "data": { "connection_id": "conn1", "server_version": "9" } });
                    if !goes_on {
                        let _ = tx.send(Message::text(hello.to_string())).await;
                    }
                    loop {
                        tokio::select! {
                            ev = rx.recv() => match ev {
                                Ok(ev) if ev == "drop" => break,
                                Ok(ev) => { if tx.send(Message::text(ev)).await.is_err() { break } }
                                Err(_) => break,
                            },
                            m = inc.next() => match m {
                                Some(Ok(Message::Text(t))) if !goes_on && t.as_str().contains("authentication_challenge") => {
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
                let raw = String::from_utf8_lossy(&body).to_string();
                let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                f.log.lock().unwrap().push((method.clone(), path.clone(), body));
                let reply = match (method.as_str(), path.as_str()) {
                    ("GET", "/api/v4/users/me") => json!({ "id": "bot1", "username": "punibot" }),
                    ("GET", p) if p.starts_with("/api/v4/users/") => {
                        let uid = p.trim_start_matches("/api/v4/users/");
                        let name = uid.trim_start_matches("u_");
                        json!({ "id": uid, "username": name, "email": format!("{name}@example.com") })
                    }
                    ("GET", p) if p.starts_with("/api/v4/channels/") => {
                        let cid = p.trim_start_matches("/api/v4/channels/");
                        json!({ "id": cid, "type": if cid.starts_with("dm") { "D" } else { "O" }, "team_id": "" })
                    }
                    ("GET", p) if p.starts_with("/api/v4/posts/") && p.contains("/thread?") => {
                        json!({ "posts": { "p1": { "id": "p1", "user_id": "u_an", "message": "an earlier word", "create_at": 1 } } })
                    }
                    ("POST", "/api/v4/posts") => json!({ "id": format!("out{id}") }),
                    ("POST", "/api/v4/files") if raw.contains("refused.pdf") => return respond(&mut sock, 413, "{\"message\":\"too large\"}").await,
                    ("POST", "/api/v4/files") => json!({ "file_infos": [{ "id": "file1" }] }),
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

/// The network is away for a moment and the server goes on with the session it
/// knows, without a `hello`: jobs for Mattermost must not fail from then on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_that_goes_on_is_connected() {
    let (state, fake) = start(json!({ "allowFrom": ["u_ok"], "streaming": false })).await;
    let reaches = |want: ChannelState| {
        let state = state.clone();
        async move {
            for _ in 0..400 {
                let st = state.channels.status("mattermost").await;
                if st.state == want {
                    return st;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            let last = state.channels.status("mattermost").await;
            panic!("never {want:?}: {last:?}");
        }
    };
    fake.shut.store(true, Ordering::SeqCst);
    let _ = fake.events.send("drop".into());
    assert!(reaches(ChannelState::Starting).await.error.is_some());
    // Opened and closed again at once: that is no connection.
    wait_for("the next try", || (fake.opened.load(Ordering::SeqCst) > 1).then_some(())).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let st = state.channels.status("mattermost").await;
    assert!(st.state == ChannelState::Starting && st.error.is_some(), "{st:?}");

    fake.shut.store(false, Ordering::SeqCst);
    let st = reaches(ChannelState::Running).await;
    assert_eq!((st.error.as_deref(), st.detail.as_deref()), (None, Some("bot @punibot")));
    fake.post("D", "dm30", "u_ok", "p30", "still there?");
    let reply = wait_for("reply", || fake.posts().into_iter().find(|p| p["channel_id"] == "dm30")).await;
    assert_eq!(reply["message"], "pong");
}

/// The words are there, with the files that could go: whoever sent them hears
/// which one is missing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_that_cannot_go_does_not_stop_the_words() {
    use punibot_core::channels::send_outbound;
    let (state, fake) = start(json!({ "allowFrom": ["u_ok"] })).await;
    let dir = std::env::temp_dir().join(format!("punibot-mm-files-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let files = ["refused.pdf", "small.txt", "gone.txt"].map(|n| dir.join(n));
    std::fs::write(&files[0], "x").unwrap();
    std::fs::write(&files[1], "x").unwrap();
    let e = send_outbound(&state, "mattermost", "c9", "Here is the report", &files, &[]).await.unwrap_err();
    assert!(e.starts_with("The message went out, but without refused.pdf (") && e.contains("too large") && e.contains("gone.txt (cannot be read"), "{e}");
    assert!(!e.contains("small.txt"), "{e}");
    let posts = fake.posts();
    assert_eq!((posts.len(), &posts[0]["message"], &posts[0]["file_ids"]), (1, &json!("Here is the report"), &json!(["file1"])));
    let e = send_outbound(&state, "mattermost", "c9", "", &files[..1], &[]).await.unwrap_err();
    assert!(e.starts_with("Nothing was sent: refused.pdf (") && fake.posts().len() == 1, "{e}");
    // As before: a message with its file, and the file alone.
    for text in ["With it", ""] {
        send_outbound(&state, "mattermost", "c9", text, &files[1..2], &[]).await.unwrap();
        assert_eq!(fake.posts().last().unwrap()["file_ids"], json!(["file1"]));
    }
}

/// An answer in a channel stands in a thread, which is a chat of its own: the list
/// gets none for the channel itself, where nothing would ever come. A direct chat
/// keeps what was said there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_to_a_channel_leads_to_the_chat_of_the_answer() {
    for (in_thread, chat, session) in [(true, None, "mattermost:c9:p40"), (false, Some("c9"), "mattermost:c9")] {
        let (state, fake) = start(json!({ "allowFrom": ["u_ok"], "streaming": false, "replyInThread": in_thread })).await;
        let (mm, _) = state.channels.get("mattermost").await.unwrap();
        for buttons in [false, true] {
            assert_eq!(mm.chat_of("c9", buttons).await.as_deref(), chat, "{in_thread}");
            assert_eq!(mm.chat_of("dm40", buttons).await.as_deref(), Some("dm40"), "{in_thread}");
        }
        // Where the answer really comes.
        punibot_core::channels::send_outbound(&state, "mattermost", "c9", "Mai 9h?", &[], &[]).await.unwrap();
        fake.post("O", "c9", "u_ok", "p40", "@punibot 10h nhé");
        wait_for("reply", || fake.posts().into_iter().find(|p| p["channel_id"] == "c9" && p["message"] == "pong")).await;
        let all = state.db.lock().unwrap().list_sessions(None).unwrap();
        let chats: Vec<String> = all.into_iter().map(|r| r.key).filter(|k| k.starts_with("mattermost:")).collect();
        assert_eq!(chats, [session]);
        state.channels.stop_all().await;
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

/// The post that began the work is marked at both ends, also when another one comes
/// before it is done. What a job says there later marks nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_first_post_loses_its_eyes_again() {
    use punibot_core::agent::{deliver_background, InputOrigin, TurnInput};
    let (state, fake) = start(json!({ "allowFrom": ["u_ok"], "streaming": false })).await;
    let marked = |post: &str, emoji: &str| fake.requests("POST", "/api/v4/reactions").iter().filter(|(_, b)| b["post_id"] == post && b["emoji_name"] == emoji).count();
    let cleared = |post: &str| fake.requests("DELETE", &format!("/api/v4/users/bot1/posts/{post}/reactions/eyes")).len();
    fake.post("D", "dm50", "u_ok", "p50", "wait for me: a price");
    wait_for("eyes", || (marked("p50", "eyes") == 1).then_some(())).await;
    // (Before that the turn would read both at once.)
    wait_for("the model to be asked", || ASKED.load(Ordering::SeqCst).then_some(())).await;
    fake.post("D", "dm50", "u_ok", "p51", "and the warranty");
    wait_for("the second message in the queue", || state.pending.lock().unwrap().get("mattermost:dm50").filter(|q| q.len() == 1).map(|_| ())).await;
    GO.store(true, Ordering::SeqCst);
    let marks = || (marked("p50", "eyes"), cleared("p50"), marked("p50", "white_check_mark"), marked("p51", "eyes"), cleared("p51"), marked("p51", "white_check_mark"));
    wait_for("the check mark", || (marked("p50", "white_check_mark") == 1).then_some(())).await;
    assert_eq!(marks(), (1, 1, 1, 0, 0, 0));
    assert_eq!(fake.posts().len(), 2, "both are answered");

    // The next one alone, then a job.
    fake.post("D", "dm50", "u_ok", "p52", "thanks");
    wait_for("its check mark", || (marked("p52", "white_check_mark") == 1).then_some(())).await;
    assert_eq!((marked("p52", "eyes"), cleared("p52")), (1, 1));
    let job = TurnInput::background(InputOrigin::Cron, "Remind".into(), "Remind me of the pills.".into());
    assert_eq!(deliver_background(&state, "mattermost:dm50", job).await.unwrap().outcome, "completed");
    wait_for("what the job says", || (fake.posts().len() == 4).then_some(())).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!((marked("p52", "eyes"), cleared("p52"), marked("p52", "white_check_mark")), (1, 1, 1));
    assert_eq!(marks(), (1, 1, 1, 0, 0, 0));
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

/// Every post at the top of a channel begins a thread of its own. A command there is
/// about the work that runs beside it, one in a thread about that thread.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_at_the_top_of_a_channel() {
    use punibot_core::goals;
    punibot_core::island::set_lang("en");
    let (state, fake) = start(json!({ "allowFrom": ["*"], "streaming": false })).await;
    let has_ended = async |post: &str| {
        for _ in 0..500 {
            if !punibot_core::sessions::is_running(&state, &format!("mattermost:c60:{post}")).await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{post} goes on");
    };
    let heard = async |root: &str, part: &str| {
        let here = |p: &Value| p["root_id"] == root && p["message"].as_str().is_some_and(|t| t.contains(part));
        wait_for(part, || fake.posts().into_iter().find(here)).await["message"].as_str().unwrap().to_string()
    };
    fake.post("O", "c60", "u_an", "p60", "@punibot tidy the reports, take your time");
    fake.post("O", "c60", "u_binh", "p61", "@punibot write the letter, take your time");
    wait_for("both orders", || {
        let rows = state.db.lock().unwrap().list_sessions(None).unwrap();
        (rows.iter().filter(|r| r.key.starts_with("mattermost:c60:p6") && r.preview.contains("take your time")).count() == 2).then_some(())
    })
    .await;
    // Somebody else has to say which of the two he means.
    fake.post("O", "c60", "u_new", "p62", "@punibot /stop");
    let list = heard("p62", "PUNI is working on 2 things here").await;
    for part in ["an: tidy the reports", "binh: write the letter", "write in its thread: @punibot /stop"] {
        assert!(list.contains(part), "{part}: {list}");
    }
    fake.post("O", "c60", "u_an", "p63", "@punibot /stop");
    heard("p63", "Stopped.").await;
    has_ended("p60").await;
    assert!(punibot_core::sessions::is_running(&state, "mattermost:c60:p61").await);
    // Only one is left: no doubt what is meant.
    fake.post("O", "c60", "u_new", "p64", "@punibot /stop");
    heard("p64", "Stopped.").await;
    has_ended("p61").await;
    fake.post("O", "c60", "u_an", "p65", "@punibot hello");
    heard("p65", "pong").await;
    has_ended("p65").await;

    // In the thread of an order it is about that one, though others have written there.
    // (The posts of a channel are taken one after the other: both orders have begun.)
    let below = |root: &str, who: &str, post: &str, words: &str| fake.post_below(root, "O", "c60", who, post, words);
    let at_work = async |post: &str| punibot_core::sessions::is_running(&state, &format!("mattermost:c60:{post}")).await;
    fake.post("O", "c60", "u_an", "p66", "@punibot sort the photos, take your time");
    fake.post("O", "c60", "u_binh", "p67", "@punibot count the boxes, take your time");
    below("p67", "u_new", "p68", "@punibot /stop");
    heard("p67", "Stopped.").await;
    has_ended("p67").await;
    assert!(at_work("p66").await);
    below("p65", "u_an", "p69", "@punibot /stop");
    heard("p65", "Nothing is running.").await;
    assert!(at_work("p66").await);
    // A path is no command: it comes with what was said before it.
    below("p65", "u_an", "p70", "@punibot /var/log/app.log is full");
    wait_for("the path", || {
        let kept = state.db.lock().unwrap().get_messages("mattermost:c60:p65").unwrap();
        kept.iter().any(|m| m.content.contains("- @an: an earlier word") && m.content.contains("/var/log/app.log is full")).then_some(())
    })
    .await;

    // Below PUNI's reply to a command nobody has talked yet. There it is about the work
    // beside it as well, but `/new` empties nothing.
    let goal = goals::Goal { objective: "tidy the reports".into(), status: "blocked".into(), ..Default::default() };
    goals::write_goal(&state, "mattermost:c60:p60", Some(&goal));
    fake.post("O", "c60", "u_an", "p71", "@punibot /goal");
    assert!(heard("p71", "Goal (blocked): tidy the reports").await.contains("/cancel_goal"));
    below("p71", "u_an", "p72", "@punibot /cancel_goal");
    heard("p71", "Goal cancelled.").await;
    assert!(goals::read_goal(&state, "mattermost:c60:p60").is_none());
    below("p71", "u_an", "p73", "@punibot /new");
    heard("p71", "New conversation started.").await;
    assert!(at_work("p66").await);
    below("p71", "u_an", "p74", "@punibot /stop");
    heard("p71", "Stopped.").await;
    has_ended("p66").await;

    // `/new` in the thread of an order: what was said there does not come back with the next words.
    below("p66", "u_an", "p75", "@punibot /new");
    heard("p66", "New conversation started.").await;
    below("p66", "u_an", "p76", "@punibot once more");
    let first = wait_for("the next words", || state.db.lock().unwrap().get_messages("mattermost:c60:p66").unwrap().into_iter().find(|m| m.role == "user")).await;
    assert!(first.content.contains("once more") && !first.content.contains("an earlier word"), "{}", first.content);
}

/// U+0130 grows in lower case and U+1E9E shrinks: a mention between them was
/// cut out at the wrong place, in the middle of a letter, and the panic ended
/// the app. A stranger's message comes as far as that too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn letters_that_change_their_length_are_read_like_others() {
    let _turn = PAIRING.lock().await;
    let (_state, fake) = start(json!({ "allowFrom": ["u_ok"], "streaming": false })).await;
    fake.post("D", "dm20", "u_odd", "p20", "\u{130} @punibot\u{ff0c}\u{1e9e}");
    let reply = wait_for("pairing reply", || fake.posts().into_iter().find(|p| p["channel_id"] == "dm20")).await;
    assert!(reply["message"].as_str().unwrap().contains("pairing code"), "{reply}");
    fake.post("O", "town20", "u_ok", "p21", "\u{1e9e}\u{2014}@PuniBot \u{130}");
    let reply = wait_for("threaded reply", || fake.posts().into_iter().find(|p| p["channel_id"] == "town20")).await;
    assert_eq!(reply["message"], "pong");
    assert_eq!(reply["root_id"], "p21");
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
